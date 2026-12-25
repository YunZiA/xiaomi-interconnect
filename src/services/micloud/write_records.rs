//! 云笔记与待办的无损写入：仅修改用户实际编辑的字段，保留原始记录中的其他数据。

use super::{json_val_to_string, CloudNoteView, CloudTodoView};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

pub(super) fn checked_write_response<'a>(
    data: &'a Value,
    record_key: &str,
    conflict_key: &str,
    version_key: &str,
) -> Result<&'a Value> {
    ensure!(
        data.get(conflict_key).is_none_or(Value::is_null),
        "云端记录已发生同步冲突，保存未成功，请保留修改并重新同步"
    );
    let record = data.get(record_key).unwrap_or(data);
    ensure!(
        !json_val_to_string(record.get(version_key)).is_empty(),
        "云端未返回新的记录版本，无法确认保存成功"
    );
    Ok(record)
}

/// 响应可能只包含版本和标识；保留已提交的完整记录，以供下一次更新使用。
pub(super) fn record_with_server_metadata(mut record: Value, response: &Value) -> Value {
    if let (Some(target), Some(source)) = (record.as_object_mut(), response.as_object()) {
        for (key, value) in source {
            // 版本以云端响应为准；其他字段若返回完整记录，也需采用云端规范化后的值。
            if matches!(key.as_str(), "id" | "tag" | "eTag" | "modifyDate")
                || target.contains_key(key)
            {
                if let Some(existing) = target.get_mut(key) {
                    merge_returned_fields(existing, value);
                } else {
                    target.insert(key.clone(), value.clone());
                }
            }
        }
    }
    record
}

fn merge_returned_fields(target: &mut Value, response: &Value) {
    if let (Some(target), Some(response)) = (target.as_object_mut(), response.as_object()) {
        for (key, value) in response {
            if let Some(existing) = target.get_mut(key) {
                merge_returned_fields(existing, value);
            } else {
                target.insert(key.clone(), value.clone());
            }
        }
    } else {
        *target = response.clone();
    }
}

pub(super) fn build_note_update(
    note: &CloudNoteView,
    subject: &str,
    content: &str,
    folder_id: &str,
    now: i64,
) -> Result<Value> {
    let mut entry = note.full_entry.clone().context("云笔记尚未加载完整正文，不能保存摘要")?;
    ensure!(
        json_val_to_string(entry.get("id")) == note.sync_id
            && json_val_to_string(entry.get("tag")) == note.sync_tag
            && !note.sync_tag.is_empty()
            && entry.get("content").and_then(Value::as_str) == Some(note.content.as_str()),
        "云笔记正文或版本已变化，请重新打开笔记"
    );
    let mut extra = match entry.get("extraInfo") {
        None | Some(Value::Null) => json!({}),
        Some(Value::String(s)) if s.is_empty() => json!({}),
        Some(Value::String(s)) => serde_json::from_str(s).context("无法解析云笔记扩展信息")?,
        _ => anyhow::bail!("云笔记扩展信息格式未知，无法安全保存"),
    };
    let extra_fields = extra.as_object_mut().context("云笔记扩展信息不是对象")?;
    extra_fields.insert("title".into(), json!(subject));
    let fields = entry.as_object_mut().context("云笔记详情不是对象")?;
    fields.insert("subject".into(), json!(subject));
    fields.insert("content".into(), json!(content));
    fields.insert("snippet".into(), json!(crate::note_document::snippet(content)));
    fields.insert("folderId".into(), json!(folder_id.parse::<i64>().context("无效的云笔记文件夹")?));
    fields.insert("modifyDate".into(), json!(now));
    fields.insert("extraInfo".into(), json!(extra.to_string()));
    Ok(entry)
}

pub(super) fn build_todo_update(
    item: &CloudTodoView,
    title: &str,
    is_finish: bool,
    now: i64,
) -> Result<Value> {
    let mut record = item.raw_record.clone().context("待办缺少完整记录，请先同步")?;
    ensure!(
        json_val_to_string(record.get("id")) == item.sync_id
            && json_val_to_string(record.get("eTag")) == item.e_tag
            && !item.e_tag.is_empty(),
        "待办记录版本已变化，请先同步"
    );
    let content_json = record.get_mut("contentJson").context("待办缺少 contentJson")?;
    let is_nested = content_json.get("entity").is_some();
    let entity = if is_nested {
        content_json.get_mut("entity").unwrap()
    } else {
        content_json
    };
    let fields = entity.as_object_mut().context("待办内容格式未知")?;
    if title != item.title {
        let original = fields.get("content").and_then(Value::as_str).context("待办缺少正文")?;
        let updated_content = match serde_json::from_str::<Value>(original) {
            Ok(Value::Object(mut obj)) => {
                ensure!(obj.get("title").is_some_and(Value::is_string), "待办嵌套内容格式未知");
                obj.insert("title".into(), json!(title));
                Value::Object(obj).to_string()
            }
            _ => title.to_owned(),
        };
        fields.insert("content".into(), json!(updated_content));
        if let Some(previous_plain) = fields.get("plainText").and_then(Value::as_str) {
            if let Some(suffix) = previous_plain.strip_prefix(item.title.as_str()) {
                fields.insert("plainText".into(), json!(format!("{title}{suffix}")));
            }
        } else {
            fields.insert("plainText".into(), json!(title));
        }
    }
    if is_finish != item.is_finish {
        fields.insert("isFinish".into(), json!(if is_finish { 1 } else { 0 }));
        fields.insert("markFinishTime".into(), json!(if is_finish { now } else { 0 }));
    }
    fields.insert("lastModifiedTime".into(), json!(now));

    // 待办接口收发非对称：同步返回为 `contentJson.entity` 嵌套形态，
    // 提交 update 时必须将 `entity` 与同级 `assets` 扁平展开在 `contentJson` 下，否则触发 code=10008。
    if is_nested {
        if let Some(outer) = record.get_mut("contentJson").and_then(Value::as_object_mut) {
            if let Some(Value::Object(mut flat)) = outer.remove("entity") {
                for (k, v) in std::mem::take(outer) {
                    flat.entry(k).or_insert(v);
                }
                flat.entry("assets".to_string()).or_insert_with(|| json!([]));
                *outer = flat;
            }
        }
    }
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{parse_note_entry, parse_todo_record};

    #[test]
    fn note_summary_cannot_be_saved_and_full_entry_preserves_metadata() {
        let text = "长笔记".repeat(150);
        let original = json!({
            "id": 123, "tag": 456, "subject": "旧标题", "content": text,
            "snippet": "长笔记", "folderId": 0, "alertDate": 1234,
            "setting": {"totalSize": 700, "attachment": ["mock-attachment"]},
            "extraInfo": "{\"title\":\"旧标题\",\"custom\":true}"
        });
        let mut note = parse_note_entry(&original, "123", "456");
        assert!(build_note_update(&note, "新标题", "摘要", "0", 100).is_err());
        note.full_entry = Some(original.clone());
        let updated = build_note_update(&note, "新标题", &text, "0", 100).unwrap();
        assert_eq!(updated["content"], original["content"]);
        assert_eq!(updated["setting"], original["setting"]);
        assert_eq!(updated["alertDate"], original["alertDate"]);
        let extra: Value = serde_json::from_str(updated["extraInfo"].as_str().unwrap()).unwrap();
        assert_eq!(extra["custom"], true);
        assert_eq!(extra["title"], "新标题");
        let rich = r#"<text indent="1"><b>新正文</b> &amp; 备注</text>"#;
        let updated = build_note_update(&note, "新标题", rich, "0", 101).unwrap();
        assert_eq!(updated["content"], rich);
        assert_eq!(updated["snippet"], "新正文 & 备注");
        assert_eq!(updated["setting"], original["setting"]);
        assert_eq!(note.full_entry.as_ref(), Some(&original));
    }

    #[test]
    fn conflict_is_not_success_and_nested_version_is_used() {
        let conflict = json!({"entry":{"tag": 2}, "conflictEntry":{"tag": 3}});
        assert!(checked_write_response(&conflict, "entry", "conflictEntry", "tag").is_err());
        let success = json!({"entry":{"tag": 2}});
        let response = checked_write_response(&success, "entry", "conflictEntry", "tag").unwrap();
        assert_eq!(response["tag"], 2);
    }

    #[test]
    fn todo_updates_only_edited_fields() {
        let original = json!({
            "id": 123, "eTag": "mock-etag", "type": "entity",
            "contentJson": {
                "entity": {
                    "content": "{\"title\":\"旧标题\",\"subTodoEntities\":[{\"title\":\"子任务\"}]}",
                    "plainText": "旧标题", "remindRepeatType": 2, "folderId": 5,
                    "colorLabel": 3, "isFinish": 0
                },
                "assets": ["mock-asset"]
            }
        });
        let item = parse_todo_record(&original).unwrap();
        let finished = build_todo_update(&item, &item.title, true, 100).unwrap();
        let content_json = &finished["contentJson"];
        assert!(content_json.get("entity").is_none());
        assert_eq!(content_json["content"], original["contentJson"]["entity"]["content"]);
        assert_eq!(content_json["remindRepeatType"], 2);
        assert_eq!(content_json["markFinishTime"], 100);
        assert_eq!(content_json["assets"], json!(["mock-asset"]));
        let merged_finish = record_with_server_metadata(finished, &json!({"eTag": "mock-etag-2"}));
        let parsed_finish = parse_todo_record(&merged_finish).unwrap();
        assert!(parsed_finish.is_finish);
        assert_eq!(parsed_finish.e_tag, "mock-etag-2");

        let renamed = build_todo_update(&item, "新标题", false, 100).unwrap();
        let content_json = &renamed["contentJson"];
        assert!(content_json.get("entity").is_none());
        assert_eq!(content_json["folderId"], 5);
        assert_eq!(content_json["colorLabel"], 3);
        assert_eq!(content_json["assets"], json!(["mock-asset"]));
        let content: Value = serde_json::from_str(content_json["content"].as_str().unwrap()).unwrap();
        assert_eq!(content["title"], "新标题");
        assert_eq!(content["subTodoEntities"], json!([{"title":"子任务"}]));
        let parsed_rename = parse_todo_record(&renamed).unwrap();
        assert_eq!(parsed_rename.title, "新标题");
    }
}
