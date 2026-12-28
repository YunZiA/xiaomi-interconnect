use super::*;
use crate::host::lock_policy::CriticalMutex;
use crate::host::storage::ClipboardRecord;

#[test]
fn every_lowercase_substring_survives_candidate_filtering() {
    for content in ["", "/", "ÖİςΣABC", "ΑΒΣ/ΟΣ", "字a😊测_试% *", "a\0b", "a/b/c"] {
        let index = SearchIndex::new(content);
        let filename = Path::new(content).file_name().and_then(|name| name.to_str()).unwrap_or("文件");
        for text in [content.to_lowercase(), filename.to_lowercase()] {
            for (start, _) in text.char_indices() {
                for (end, c) in text[start..].char_indices() {
                    let query = &text[start..start + end + c.len_utf8()];
                    assert!(index.may_match(&SearchProbe::new(query)), "{query:?}");
                }
            }
        }
    }
    assert!(SearchIndex(Vec::new()).may_match(&SearchProbe::new("任意词")));
}

#[test]
fn migration_is_lazy_and_deletion_removes_search_data() {
    let db = Database {
        conn: CriticalMutex::new(Connection::open_in_memory().unwrap(), "SQLite 数据库连接"),
    };
    db.connection().unwrap().execute_batch("PRAGMA foreign_keys=ON").unwrap();
    db.init().unwrap();
    let insert = |content: &str, favorite| db.add_record(&ClipboardRecord {
        id: 0, content: content.into(), mime_type: "text/plain".into(),
        is_across_devices: false, source_device_id: None, source_device_name: None,
        source_device_type: None, created_at_ms: 1, is_favorite: favorite,
    }).unwrap();
    let id = insert("旧数据", true);
    let expired = insert("过期数据", false);
    db.connection().unwrap().execute_batch("DROP TABLE clipboard_search_v1").unwrap();
    db.init().unwrap();
    assert_eq!(db.connection().unwrap()
        .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0)).unwrap(), 1);
    let indexed = || db.connection().unwrap().query_row(
        "SELECT count(*) FROM clipboard_search_v1", [], |row| row.get::<_, i64>(0)
    ).unwrap();
    assert_eq!(indexed(), 0);
    let hits = db.search_candidates(&[id, expired], &SearchProbe::new("旧数")).unwrap();
    assert!(hits.ids.contains(&id));
    assert_eq!(indexed(), 0);
    let records = db.get_history(2).unwrap();
    hits.index_loaded(&db, &records[1..]).unwrap();
    assert_eq!(indexed(), 1);
    hits.index_loaded(&db, &records[..1]).unwrap();
    assert_eq!(indexed(), 2);
    db.clean_expired(1).unwrap();
    assert_eq!(indexed(), 1);
    let remove = insert("新数据", false);
    assert_eq!(indexed(), 2);
    db.delete_record(remove).unwrap();
    assert_eq!(indexed(), 1);
    insert("待清空", false);
    db.clear_history().unwrap();
    assert_eq!(indexed(), 1);
    db.clear_all_history().unwrap();
    hits.index_loaded(&db, &records).unwrap();
    assert_eq!(indexed(), 0);
}
