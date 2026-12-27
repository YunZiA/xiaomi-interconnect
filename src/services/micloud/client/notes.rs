//! 云笔记、文件夹及详情编辑。

use super::*;

impl MiCloudAccountClient {
    pub async fn list_notes_and_folders(
        &self,
    ) -> anyhow::Result<(Vec<CloudNoteFolderView>, Vec<CloudNoteView>)> {
        let mut folders_map = BTreeMap::<String, CloudNoteFolderView>::new();
        let mut notes_map = BTreeMap::<String, CloudNoteView>::new();
        let mut sync_tag = "0".to_string();
        let mut sync_extra_info = String::new();

        for _page in 0..30 {
            let mut params = BTreeMap::new();
            params.insert("syncTag".to_string(), sync_tag.clone());
            params.insert("limit".to_string(), "50".to_string());
            if !sync_extra_info.is_empty() {
                params.insert("syncExtraInfo".to_string(), sync_extra_info.clone());
            }
            let data = self
                .micloud_request("GET", HOST_NOTE, "/mic/note/pc/v3.1/user/full", &params)
                .await?;
            if let Some(entries) = data.get("entries").and_then(Value::as_array) {
                for entry in entries {
                    let entry_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
                    let status = entry
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("normal");
                    let id = json_val_to_string(entry.get("id"));
                    let tag = json_val_to_string(entry.get("tag"));
                    if id.is_empty() {
                        continue;
                    }
                    if entry_type == "folder" {
                        if status == "deleted" || status == "purged" {
                            folders_map.remove(&id);
                        } else {
                            folders_map.insert(
                                id.clone(),
                                CloudNoteFolderView {
                                    sync_id: id,
                                    sync_tag: tag,
                                    name: entry
                                        .get("subject")
                                        .and_then(Value::as_str)
                                        .unwrap_or("未命名文件夹")
                                        .to_string(),
                                    modify_date: entry
                                        .get("modifyDate")
                                        .and_then(Value::as_i64)
                                        .unwrap_or(0),
                                },
                            );
                        }
                    } else if matches!(entry_type, "mdNote" | "note" | "mindMap" | "handNote") {
                        let folder_id = json_val_to_string(entry.get("folderId"));
                        if folder_id == "2" || status == "deleted" || status == "purged" {
                            notes_map.remove(&id);
                            continue;
                        }
                        notes_map.insert(
                            id.clone(),
                            parse_note_entry(&self.open_note(entry)?, &id, &tag),
                        );
                    }
                }
            }
            let last_page = data
                .get("lastPage")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let next_tag = json_val_to_string(data.get("syncTag"));
            sync_extra_info = data
                .get("syncExtraInfo")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if last_page || next_tag.is_empty() || next_tag == sync_tag {
                break;
            }
            sync_tag = next_tag;
        }

        let mut folders: Vec<CloudNoteFolderView> = folders_map.values().cloned().collect();
        folders.sort_by(|a, b| b.modify_date.cmp(&a.modify_date));

        let mut notes: Vec<CloudNoteView> = notes_map
            .into_values()
            .map(|mut n| {
                n.folder_name = if n.folder_id.is_empty() || n.folder_id == "0" {
                    "未分类".to_string()
                } else {
                    folders_map
                        .get(&n.folder_id)
                        .map(|f| f.name.clone())
                        .unwrap_or_else(|| "默认文件夹".to_string())
                };
                n
            })
            .collect();
        notes.sort_by(|a, b| {
            b.sticky_time
                .cmp(&a.sticky_time)
                .then_with(|| b.modify_date.cmp(&a.modify_date))
        });

        Ok((folders, notes))
    }

    pub async fn get_note_detail(&self, sync_id: &str) -> anyhow::Result<CloudNoteView> {
        let path = format!("/mic/note/pc/v3.1/user/full/{sync_id}");
        let data = self
            .micloud_request("GET", HOST_NOTE, &path, &BTreeMap::new())
            .await?;
        let entry = &self.open_note(data.get("entry").unwrap_or(&data))?;
        let id = json_val_to_string(
            entry
                .get("id")
                .or(Some(&Value::String(sync_id.to_string()))),
        );
        let tag = json_val_to_string(entry.get("tag"));
        anyhow::ensure!(id == sync_id && !tag.is_empty(), "云笔记详情标识或版本无效");
        let content = entry
            .get("content")
            .and_then(Value::as_str)
            .context("云笔记详情未返回完整正文")?;
        let mut note = parse_note_entry(entry, &id, &tag);
        note.content = content.to_owned();
        note.full_entry = Some(entry.clone());
        Ok(note)
    }

    pub async fn create_note(
        &self,
        subject: &str,
        content: &str,
        folder_id: &str,
    ) -> anyhow::Result<CloudNoteView> {
        let now = now_ms();
        let uuid = Uuid::new_v4().to_string();
        let folder_num = folder_id.parse::<i64>().unwrap_or(0);
        let snippet = crate::note_document::snippet(content);
        let extra_info = json!({
            "title": subject,
            "clientUuid": uuid,
        })
        .to_string();
        let mut entry = json!({
            "type": "mdNote",
            "subject": subject,
            "content": content,
            "snippet": snippet,
            "folderId": folder_num,
            "createDate": now,
            "modifyDate": now,
            "alertDate": 0,
            "relationType": "",
            "colorId": 0,
            "setting": {
                "stickyTime": 0,
                "totalSize": 0
            },
            "extraInfo": extra_info,
        });
        self.seal_entry(&mut entry, false).await?;
        let mut params = BTreeMap::new();
        params.insert("entry".to_string(), entry.to_string());
        params.insert("ckey".to_string(), Uuid::new_v4().to_string());
        let data = self
            .micloud_request("POST", HOST_NOTE, "/mic/note/pc/v3.1/user/note", &params)
            .await?;
        let srv_entry = checked_write_response(&data, "entry", "conflictEntry", "tag")?;
        let sync_id = json_val_to_string(srv_entry.get("id"));
        let sync_tag = json_val_to_string(srv_entry.get("tag"));
        anyhow::ensure!(!sync_id.is_empty(), "云端未返回新笔记 ID");
        let merged = self.open_note(&record_with_server_metadata(entry, srv_entry))?;
        let mut created = parse_note_entry(&merged, &sync_id, &sync_tag);
        created.content = merged
            .get("content")
            .and_then(Value::as_str)
            .context("新云笔记正文无效")?
            .to_owned();
        created.full_entry = Some(merged);
        Ok(created)
    }

    pub async fn update_note(
        &self,
        note: &CloudNoteView,
        subject: &str,
        content: &str,
        folder_id: &str,
    ) -> anyhow::Result<CloudNoteView> {
        let now = now_ms();
        let mut entry = build_note_update(note, subject, content, folder_id, now)?;
        self.seal_entry(&mut entry, false).await?;
        let mut params = BTreeMap::new();
        params.insert("entry".to_string(), entry.to_string());
        params.insert("ckey".to_string(), Uuid::new_v4().to_string());
        let path = format!("/mic/note/pc/v3.1/user/note/{}", note.sync_id);
        let data = self
            .micloud_request("POST", HOST_NOTE, &path, &params)
            .await?;
        let srv_entry = checked_write_response(&data, "entry", "conflictEntry", "tag")?;
        let new_tag = json_val_to_string(srv_entry.get("tag"));
        let merged = self.open_note(&record_with_server_metadata(entry, srv_entry))?;
        anyhow::ensure!(
            json_val_to_string(merged.get("id")) == note.sync_id,
            "云笔记保存响应 ID 不匹配"
        );
        let mut updated = parse_note_entry(&merged, &note.sync_id, &new_tag);
        updated.content = merged
            .get("content")
            .and_then(Value::as_str)
            .context("云笔记更新响应正文无效")?
            .to_owned();
        updated.folder_name = note.folder_name.clone();
        updated.full_entry = Some(merged);
        Ok(updated)
    }

    pub async fn delete_note_or_folder(&self, sync_id: &str, sync_tag: &str) -> anyhow::Result<()> {
        let mut params = BTreeMap::new();
        params.insert("tag".to_string(), sync_tag.to_string());
        params.insert("ckey".to_string(), Uuid::new_v4().to_string());
        let path = format!("/mic/note/pc/v3.1/user/full/{sync_id}/delete");
        let _ = self
            .micloud_request("POST", HOST_NOTE, &path, &params)
            .await?;
        Ok(())
    }

    pub async fn restore_note(&self, sync_id: &str) -> anyhow::Result<()> {
        let mut params = BTreeMap::new();
        params.insert("ckey".to_string(), Uuid::new_v4().to_string());
        let path = format!("/mic/note/pc/v3.1/user/note/{sync_id}/restore");
        let _ = self
            .micloud_request("POST", HOST_NOTE, &path, &params)
            .await?;
        Ok(())
    }

    pub async fn purge_note_or_folder(&self, sync_id: &str, sync_tag: &str) -> anyhow::Result<()> {
        let mut params = BTreeMap::new();
        params.insert("tag".to_string(), sync_tag.to_string());
        params.insert("ckey".to_string(), Uuid::new_v4().to_string());
        let path = format!("/mic/note/pc/v3.1/user/full/{sync_id}/purge");
        let _ = self
            .micloud_request("POST", HOST_NOTE, &path, &params)
            .await?;
        Ok(())
    }

    pub async fn list_deleted_notes(&self) -> anyhow::Result<Vec<CloudNoteView>> {
        let mut params = BTreeMap::new();
        params.insert("limit".to_string(), "100".to_string());
        let data = self
            .micloud_request(
                "GET",
                HOST_NOTE,
                "/mic/note/pc/v3.1/user/full/deleted",
                &params,
            )
            .await?;
        let mut out = Vec::new();
        if let Some(entries) = data.get("entries").and_then(Value::as_array) {
            for entry in entries {
                let entry_type = entry
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("mdNote");
                if entry_type == "folder" {
                    continue;
                }
                let id = json_val_to_string(entry.get("id"));
                let tag = json_val_to_string(entry.get("tag"));
                if id.is_empty() {
                    continue;
                }
                let mut note = parse_note_entry(&self.open_note(entry)?, &id, &tag);
                note.deleted_at = entry
                    .get("deleteTime")
                    .or_else(|| entry.get("modifyDate"))
                    .and_then(Value::as_i64)
                    .unwrap_or_else(now_ms);
                note.folder_name = "最近删除".to_string();
                out.push(note);
            }
        }
        out.sort_by(|a, b| b.deleted_at.cmp(&a.deleted_at));
        Ok(out)
    }

    pub async fn create_note_folder(&self, name: &str) -> anyhow::Result<CloudNoteFolderView> {
        let now = now_ms();
        let entry = json!({
            "type": "folder",
            "status": 0,
            "subject": name,
            "createDate": now,
            "modifyDate": now,
        });
        let mut params = BTreeMap::new();
        params.insert("entry".to_string(), entry.to_string());
        params.insert("ckey".to_string(), Uuid::new_v4().to_string());
        let data = self
            .micloud_request("POST", HOST_NOTE, "/mic/note/pc/v3.1/user/folder", &params)
            .await?;
        let srv = data.get("entry").unwrap_or(&data);
        Ok(CloudNoteFolderView {
            sync_id: json_val_to_string(srv.get("id")),
            sync_tag: json_val_to_string(srv.get("tag")),
            name: name.to_string(),
            modify_date: now,
        })
    }

    pub async fn rename_note_folder(
        &self,
        sync_id: &str,
        sync_tag: &str,
        new_name: &str,
    ) -> anyhow::Result<()> {
        let now = now_ms();
        let id_num = sync_id.parse::<i64>().context("无效的文件夹 ID")?;
        let tag_num = sync_tag.parse::<i64>().unwrap_or(0);
        let entry = json!({
            "id": id_num,
            "tag": tag_num,
            "type": "folder",
            "status": 0,
            "subject": new_name,
            "modifyDate": now,
        });
        let mut params = BTreeMap::new();
        params.insert("entry".to_string(), entry.to_string());
        params.insert("ckey".to_string(), Uuid::new_v4().to_string());
        let path = format!("/mic/note/pc/v3.1/user/folder/{sync_id}");
        let _ = self
            .micloud_request("POST", HOST_NOTE, &path, &params)
            .await?;
        Ok(())
    }
}

pub(super) fn parse_note_entry(entry: &Value, sync_id: &str, sync_tag: &str) -> CloudNoteView {
    let extra_info = entry.get("extraInfo").and_then(Value::as_str).unwrap_or("");
    let mut subject = entry
        .get("subject")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut uuid = String::new();
    if !extra_info.is_empty() {
        if let Ok(extra_json) = serde_json::from_str::<Value>(extra_info) {
            if let Some(t) = extra_json
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                subject = t.to_string();
            }
            if let Some(u) = extra_json
                .get("clientUuid")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                uuid = u.to_string();
            }
        }
    }
    if uuid.is_empty() {
        uuid = format!("note-{sync_id}");
    }
    let content = entry
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let snippet = entry
        .get("snippet")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let display_content = if !content.is_empty() {
        content
    } else {
        snippet.clone()
    };
    let display_snippet = if !snippet.trim().is_empty() {
        snippet
    } else {
        crate::note_document::plain_text(&display_content)
            .lines()
            .find(|l| !l.trim().is_empty())
            .map(|l| l.trim().chars().take(80).collect())
            .unwrap_or_default()
    };
    let modify_date = entry.get("modifyDate").and_then(Value::as_i64).unwrap_or(0);
    let create_date = entry
        .get("createDate")
        .and_then(Value::as_i64)
        .filter(|&d| d > 0)
        .unwrap_or(modify_date);
    let folder_id = json_val_to_string(entry.get("folderId"));
    let sticky_time = entry
        .get("setting")
        .and_then(|s| s.get("stickyTime"))
        .and_then(Value::as_i64)
        .unwrap_or(0);

    CloudNoteView {
        sync_id: sync_id.to_string(),
        sync_tag: sync_tag.to_string(),
        uuid,
        subject,
        content: display_content,
        snippet: display_snippet,
        folder_id: if folder_id.is_empty() {
            "0".to_string()
        } else {
            folder_id
        },
        folder_name: String::new(),
        note_type: entry
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("mdNote")
            .to_string(),
        create_date,
        modify_date,
        color_id: entry.get("colorId").and_then(Value::as_i64).unwrap_or(0) as i32,
        sticky_time,
        deleted_at: 0,
        full_entry: None,
    }
}
