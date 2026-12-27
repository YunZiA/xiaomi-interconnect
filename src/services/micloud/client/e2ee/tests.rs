use super::super::{cache::*, CloudSnapshot, KSS_BLOCK_SIZE};
use super::*;
use serde_json::json;

fn authorized() -> MiCloudAccountClient {
    let client = MiCloudAccountClient::new(
        "fixture-user".into(),
        String::new(),
        String::new(),
        Default::default(),
    );
    let keys = Keys {
        micloud: Versions::from([(1, Secret::new(vec![7; 32])), (2, Secret::new(vec![8; 32]))]),
        gallery: Versions::from([(2, Secret::new(vec![9; 32]))]),
    };
    let session = &client.content_access.e2ee;
    let state = session
        .replace(&session.state(), State::Ready(keys))
        .unwrap();
    assert!(client.content_state.set(state).is_ok());
    client
}

fn fixture_info() -> Value {
    // 用 Node.js crypto 独立生成，业务密钥、记录密钥和随机数均为虚构的重复字节。
    json!({
        "appKeyVersion":"1",
        "recordIV":"BAQEBAQEBAQEBAQEBAQEBA",
        "encryptedRecordKey":"mWEE0qFe2BjPLeNK3tCSsK5dWLcBNFPoYEtlkKhWE8H_9b4soYjVxPVdXLsQC-3ClEYLDg"
    })
}

#[test]
fn node_fixture_reads_old_versions_nested_todos_and_unaligned_offsets() -> Result<()> {
    let client = authorized();
    let encoded = "ARESExQVFhcYGRobHB0efoZ63DdiZuSzIN2ACuYQXZ0QZPNe-DPoL3DAxqFEMLfpQTWV";
    let expected = "示例云内容🌤";
    let note = json!({"content":encoded,"snippet":encoded,"subNotes":encoded,"encryptInfo":fixture_info()});
    let opened = client.open_note(&note)?;
    for field in ["content", "snippet", "subNotes"] {
        assert_eq!(opened[field], expected);
    }
    let todo = json!({"contentJson":{"entity":{"content":encoded,"plainText":encoded,"encryptInfo":fixture_info()}}});
    assert_eq!(
        client.open_todo(&todo)?["contentJson"]["entity"]["plainText"],
        expected
    );
    let record = client.open_record(&fixture_info(), Business::Micloud)?;
    let mut bytes = hex::decode("0f415addf9c01b0f7baa929b9cfe31e79457dcaf424742b771016b67cacf87c4c28feedfe365a3fdd0323afb7e2f48f9f48376")?;
    for (i, part) in bytes.chunks_mut(13).enumerate() {
        record.transform((i * 13) as u64, part)?;
    }
    assert_eq!(bytes, "fixture-file-data".repeat(3).as_bytes());
    Ok(())
}

#[tokio::test]
async fn writes_use_latest_version_and_reject_tampering_and_stale_sessions() -> Result<()> {
    let client = authorized();
    let mut todo = json!({"content":"示例任务","plainText":"示例任务","assets":[]});
    client.seal_entry(&mut todo, true).await?;
    assert_eq!(todo["encryptInfo"]["appKeyVersion"], 2);
    assert!(!todo.to_string().contains("示例任务"));
    let flat = json!({"contentJson":todo});
    assert_eq!(
        client.open_todo(&flat)?["contentJson"]["content"],
        "示例任务"
    );
    let mut note = json!({"content":"示例正文","snippet":"示例"});
    client.seal_entry(&mut note, false).await?;
    assert!(!note.to_string().contains("示例"));
    assert_eq!(client.open_note(&note)?["content"], "示例正文");
    let mut forged = note.clone();
    forged["content"] = todo["content"].clone();
    assert!(client.open_note(&forged).is_err());
    assert!(client
        .open_record(&note["encryptInfo"], Business::Gallery)
        .is_err());
    let mut unknown = note.clone();
    unknown["encryptInfo"]["appKeyVersion"] = json!(33);
    assert!(client.open_note(&unknown).is_err());
    assert!(client.open_note(&note).is_err());
    assert!(client.prepare_upload(Business::Micloud).await.is_err());
    Ok(())
}

#[test]
fn kss_crosses_block_boundary_and_preserves_plain_digests() -> Result<()> {
    let client = authorized();
    for business in [Business::Gallery, Business::Micloud] {
        let mut bytes = vec![55; KSS_BLOCK_SIZE + 31];
        let mut blocks = [json!({"sha1":"original"}), json!({})];
        let info = client
            .protect_file(business, &mut bytes, &mut blocks)?
            .unwrap();
        assert_eq!(blocks[0]["sha1"], "original");
        assert_eq!(blocks[0]["encryptedSha1"], info["encryptedSha1"]);
        assert_ne!(&bytes[..31], &bytes[KSS_BLOCK_SIZE..]);
        let record = client.open_record(&info, business)?;
        record.transform(0, &mut bytes)?;
        assert!(bytes.iter().all(|b| *b == 55));
    }
    Ok(())
}

#[tokio::test]
async fn todo_status_only_update_preserves_ciphertext_and_nested_assets() -> Result<()> {
    let client = authorized();
    let mut entity = json!({"id":42,"content":"示例任务","plainText":"示例任务"});
    client.seal_entry(&mut entity, true).await?;
    let raw = json!({"id":"fixture-task","eTag":"fixture-tag","contentJson":{
        "entity":entity, "assets":[{"id":"fixture-attachment"}]
    }});
    let item = client.todo_view(&raw)?.unwrap();
    assert_eq!(item.title, "示例任务");
    let update = client.todo_for_update(&item, &item.title, true, 77).await?;
    let body = &update["contentJson"];
    assert_eq!(body["isFinish"], 1);
    assert_eq!(body["content"], entity["content"]);
    assert_eq!(body["assets"], raw["contentJson"]["assets"]);
    assert!(!update.to_string().contains("示例任务"));
    let rename = client.todo_for_update(&item, "示例改名", false, 88).await?;
    assert_ne!(rename["contentJson"]["encryptInfo"], entity["encryptInfo"]);
    assert_eq!(client.todo_view(&rename)?.unwrap().title, "示例改名");
    Ok(())
}

#[tokio::test]
async fn unsupported_composite_writes_do_not_publish_partial_changes() {
    let client = authorized();
    for (todo, mut entry) in [
        (
            true,
            json!({"content":"复合待办正文","plainText":"待办摘要"}),
        ),
        (
            false,
            json!({"content":"正文","snippet":"摘要","subNotes":"子笔记"}),
        ),
    ] {
        let original = entry.clone();
        assert!(client.seal_entry(&mut entry, todo).await.is_err());
        assert_eq!(entry, original);
    }
}

#[test]
fn superseded_authorization_cannot_restore_or_write_a_newer_session() {
    let client = authorized();
    let session = &client.content_access.e2ee;
    let old = session.state();
    let State::Ready(keys) = old.as_ref() else {
        panic!()
    };
    assert!(keys.current(2));
    assert!(!keys.current(1));
    assert!(!keys.current(3));
    client.lock_content();
    assert!(session.replace(&old, State::Plain).is_err());
    assert!(client.checked_keys().is_err());
    assert!(session.protected());
}

#[test]
fn protected_snapshots_never_persist_even_when_plain_cache_already_exists() {
    let dir = tempfile::tempdir().unwrap();
    let mut snap = CloudSnapshot {
        user_id: "fixture-user".into(),
        ..Default::default()
    };
    save_cached_cloud_snapshot(dir.path(), &snap);
    assert!(load_cached_cloud_snapshot(dir.path(), &snap.user_id).is_some());
    snap.e2ee_enabled = true;
    snap.notes.push(Default::default());
    snap.notes[0].content = "示例正文".into();
    save_cached_cloud_snapshot(dir.path(), &snap);
    assert_eq!(
        std::fs::read_dir(dir.path().join("xiaomi"))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn invalid_codes_fail_before_accessing_the_network() {
    let client = authorized();
    for invalid in ["", "1234", "12345a", "1234567"] {
        assert!(client
            .verify_cloud_code(Zeroizing::new(invalid.into()))
            .await
            .is_err());
    }
}

#[tokio::test]
async fn outbound_check_rejects_plaintext_with_a_stale_envelope() -> Result<()> {
    let client = authorized();
    let mut note = json!({"type":"mdNote","content":"示例正文","snippet":"示例"});
    client.seal_entry(&mut note, false).await?;
    let check = |value: &Value| {
        client.validate_content_write(
            "/mic/note/pc/v3.1/user/note",
            &BTreeMap::from([("entry".into(), value.to_string())]),
        )
    };
    check(&note)?;
    assert!(check(&client.open_note(&note)?).is_err());
    note["snippet"] = json!("示例摘要");
    assert!(check(&note).is_err());
    assert!(client
        .validate_content_write("/mic/file/v3/user/commit", &Default::default())
        .is_err());
    Ok(())
}
