//! 云待办读取与无损编辑。

use super::*;

impl MiCloudAccountClient {
    /// 展示层使用解密后的字段。保留原始密文，单独切换完成状态时原样回传复合待办。
    pub(super) fn todo_view(&self, record: &Value) -> anyhow::Result<Option<CloudTodoView>> {
        let mut view = parse_todo_record(&self.open_todo(record)?);
        if let Some(todo) = &mut view {
            todo.raw_record = Some(record.clone());
        }
        Ok(view)
    }

    pub(super) async fn todo_for_update(
        &self,
        item: &CloudTodoView,
        title: &str,
        done: bool,
        now: i64,
    ) -> anyhow::Result<Value> {
        let protected = self.content_keys().await?.is_some();
        let raw = item.raw_record.as_ref().context("待办缺少原始记录")?;
        let cj = &raw["contentJson"];
        let entity = cj.get("entity").unwrap_or(cj);
        let mut source = item.clone();
        if !entity["encryptInfo"].is_null() {
            let original = self.open_todo(raw)?;
            let view = parse_todo_record(&original).context("待办记录无法解析")?;
            anyhow::ensure!(
                view.title == item.title && view.content == item.content,
                "待办版本已变化"
            );
            if title == item.title {
                return build_todo_update(item, title, done, now);
            }
            source.raw_record = Some(original);
        }
        let mut record = build_todo_update(&source, title, done, now)?;
        if protected {
            self.seal_entry(&mut record["contentJson"], true).await?;
        }
        Ok(record)
    }

    pub async fn list_todos(&self) -> anyhow::Result<Vec<CloudTodoView>> {
        self.list_todos_from_host(HOST_NOTE).await
    }

    pub(super) async fn list_todos_from_host(
        &self,
        host: &str,
    ) -> anyhow::Result<Vec<CloudTodoView>> {
        let mut todos_by_id = BTreeMap::<String, CloudTodoView>::new();
        let mut sync_token: Option<String> = None;
        for _page in 0..20 {
            let mut params = BTreeMap::new();
            params.insert("limit".to_string(), "100".to_string());
            if let Some(ref tok) = sync_token {
                params.insert("syncToken".to_string(), tok.clone());
            }
            let data = self
                .micloud_request("GET", host, "/mic/todo/pc/v1/user/records", &params)
                .await?;
            if let Some(records) = data.get("records").and_then(Value::as_array) {
                for rec in records {
                    let status = rec
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("normal");
                    let id = json_val_to_string(rec.get("id"));
                    if id.is_empty() {
                        continue;
                    }
                    if status == "deleted" || status == "purged" {
                        todos_by_id.remove(&id);
                        continue;
                    }
                    if let Some(todo) = self.todo_view(rec)? {
                        todos_by_id.insert(id, todo);
                    }
                }
            }
            let has_more = data
                .get("hasMore")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let next_tok = extract_todo_sync_token(data.get("syncToken"));
            if !has_more || next_tok.is_none() || next_tok == sync_token {
                break;
            }
            sync_token = next_tok;
        }
        let mut list: Vec<CloudTodoView> = todos_by_id.into_values().collect();
        list.sort_by(|a, b| {
            a.is_finish
                .cmp(&b.is_finish)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
        });
        Ok(list)
    }

    pub async fn create_todo(&self, title: &str) -> anyhow::Result<CloudTodoView> {
        let now = now_ms();
        let entity_id = (now % 1_000_000_000).max(1);
        let sort_order = 2_097_152i64;
        let mut record =
            build_todo_record_json(title, title, false, 0, 0, sort_order, now, now, entity_id);
        self.seal_entry(&mut record["contentJson"], true).await?;
        let mut params = BTreeMap::new();
        params.insert("record".to_string(), record.to_string());
        let data = self
            .micloud_request("POST", HOST_NOTE, "/mic/todo/pc/v1/user/records", &params)
            .await?;
        let srv_rec = checked_write_response(&data, "record", "conflictRecord", "eTag")?;
        let merged = record_with_server_metadata(record, srv_rec);
        self.todo_view(&merged)?
            .context("云待办创建响应缺少有效记录")
    }

    pub async fn update_todo(
        &self,
        item: &CloudTodoView,
        new_title: &str,
        is_finish: bool,
    ) -> anyhow::Result<CloudTodoView> {
        let now = now_ms();
        let record = self
            .todo_for_update(item, new_title, is_finish, now)
            .await?;
        let mut params = BTreeMap::new();
        params.insert("eTag".to_string(), item.e_tag.clone());
        params.insert("record".to_string(), record.to_string());
        let path = format!("/mic/todo/pc/v1/user/records/{}/update", item.sync_id);
        let data = self
            .micloud_request("POST", HOST_NOTE, &path, &params)
            .await?;
        let srv_rec = checked_write_response(&data, "record", "conflictRecord", "eTag")?;
        let merged = record_with_server_metadata(record, srv_rec);
        let updated = self
            .todo_view(&merged)?
            .context("云待办更新响应缺少有效记录")?;
        anyhow::ensure!(updated.sync_id == item.sync_id, "云待办更新响应 ID 不匹配");
        Ok(updated)
    }

    pub async fn delete_todo(&self, sync_id: &str, e_tag: &str) -> anyhow::Result<()> {
        let mut params = BTreeMap::new();
        params.insert("eTag".to_string(), e_tag.to_string());
        let path = format!("/mic/todo/pc/v1/user/records/{sync_id}/delete");
        let _ = self
            .micloud_request("POST", HOST_NOTE, &path, &params)
            .await?;
        Ok(())
    }
}

/// 提取云待办翻页游标 `syncToken`：服务端常返回 `{"obj":"..."}` 对象，
/// 翻页时必须将整个对象序列化为紧凑 JSON 字符串回传，否则会触发 `code=10008`。
pub(super) fn extract_todo_sync_token(val: Option<&Value>) -> Option<String> {
    match val? {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Value::Number(n) => Some(n.to_string()),
        Value::Object(map) if !map.is_empty() => serde_json::to_string(val?).ok(),
        _ => None,
    }
}

pub(super) fn parse_todo_record(rec: &Value) -> Option<CloudTodoView> {
    let sync_id = json_val_to_string(rec.get("id"));
    let e_tag = json_val_to_string(rec.get("eTag"));
    if sync_id.is_empty() {
        return None;
    }
    let cj = rec
        .get("contentJson")
        .and_then(|c| c.get("entity").or(Some(c)))?;
    let raw_content = cj
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let plain_text = cj
        .get("plainText")
        .and_then(Value::as_str)
        .unwrap_or(&raw_content)
        .to_string();
    let title = if let Ok(parsed) = serde_json::from_str::<Value>(&raw_content) {
        parsed
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or(&plain_text)
            .to_string()
    } else if !plain_text.is_empty() {
        plain_text.clone()
    } else {
        raw_content.clone()
    };

    Some(CloudTodoView {
        sync_id,
        e_tag,
        entity_id: cj.get("id").and_then(Value::as_i64).unwrap_or(1),
        title,
        content: raw_content,
        is_finish: cj.get("isFinish").and_then(Value::as_i64).unwrap_or(0) != 0,
        finish_time: cj
            .get("markFinishTime")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        remind_time: cj.get("remindTime").and_then(Value::as_i64).unwrap_or(0),
        created_at: cj.get("createTime").and_then(Value::as_i64).unwrap_or(0),
        updated_at: cj
            .get("lastModifiedTime")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        sort_order: cj
            .get("customSortId")
            .and_then(Value::as_i64)
            .unwrap_or(1_048_576),
        raw_record: Some(rec.clone()),
    })
}

#[allow(clippy::too_many_arguments)]
fn build_todo_record_json(
    content: &str,
    plain_text: &str,
    is_finish: bool,
    finish_time: i64,
    remind_time: i64,
    sort_order: i64,
    created_at: i64,
    updated_at: i64,
    entity_id: i64,
) -> Value {
    json!({
        "type": "entity",
        "contentJson": {
            "listType": 0,
            "content": content,
            "plainText": plain_text,
            "isFinish": if is_finish { 1 } else { 0 },
            "markFinishTime": finish_time,
            "remindType": if remind_time > 0 { 2 } else { 0 },
            "remindRepeatType": 0,
            "remindTime": remind_time,
            "firstRemindTime": remind_time,
            "customSortId": sort_order,
            "createTime": created_at,
            "lastModifiedTime": updated_at,
            "inputType": 0,
            "expireTime": 0,
            "hideType": 0,
            "folderId": 0,
            "colorLabel": 0,
            "source": 0,
            "localStatus": 0,
            "serverStatus": 0,
            "audioFileField": "",
            "audioFileName": "",
            "audioFileSize": 0,
            "id": entity_id,
            "assets": []
        }
    })
}
