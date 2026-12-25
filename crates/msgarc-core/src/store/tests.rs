use super::*;

pub(super) fn item(id: &str, ts_ms: i64, text: &str) -> NewItem {
    NewItem {
        container_aliases: Vec::new(),
        reference: None,
        src_item_id: id.to_string(),
        container_id: "room-1".to_string(),
        container_name: Some("가족방".to_string()),
        sender_id: Some("u1".to_string()),
        sender_name: "홍길동".to_string(),
        ts_ms,
        seq: None,
        title: None,
        text: text.to_string(),
        reply_to: None,
        attachments: vec![],
        extra: None,
        recipients: vec![],
        folder: None,
        restriction_mask: 0,
        category: None,
        edited_ms: None,
        reactions: None,
    }
}

pub(super) fn store_with_source() -> (Store, i64) {
    let store = Store::open_in_memory().unwrap();
    let source = store
        .create_source("chat-main", "chat", "jsonl", 1)
        .unwrap();
    (store, source.id)
}

pub(super) fn one<T: rusqlite::types::FromSql>(store: &Store, sql: &str) -> T {
    store.conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

#[test]
fn a_new_archive_has_the_schema_and_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    {
        let store = Store::open(&path).unwrap();
        assert_eq!(one::<i64>(&store, "PRAGMA user_version"), 11);
        assert_eq!(one::<String>(&store, "PRAGMA journal_mode"), "wal");
        assert_eq!(one::<i64>(&store, "PRAGMA foreign_keys"), 1);
        let tables: i64 = one(
            &store,
            "SELECT count(*) FROM sqlite_master WHERE name IN ('meta','restrictions','sources','containers','items',
             'items_fts','chunks','chunk_items','vecs','job_runs','schedule_state','v_items')",
        );
        assert_eq!(tables, 12);
        store.create_source("s", "chat", "p", 1).unwrap();
    }
    let store = Store::open(&path).unwrap();
    assert_eq!(store.source("s").unwrap().unwrap().kind, "chat");
    assert_eq!(store.source("missing").unwrap(), None);
}

#[test]
fn an_archive_from_a_newer_build_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    Store::open(&path)
        .unwrap()
        .conn
        .pragma_update(None, "user_version", 99)
        .unwrap();
    assert!(matches!(Store::open(&path), Err(Error::Config(_))));
}

#[test]
fn an_index_file_from_a_newer_build_is_refused_with_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("1.db");
    Store::open_cold(&path, 1)
        .unwrap()
        .conn
        .pragma_update(None, "user_version", 99)
        .unwrap();
    let refused = Store::open_cold(&path, 1).err().unwrap().to_string();
    assert!(
        refused.contains(&path.display().to_string()) && refused.contains("newer"),
        "{refused}"
    );
}

#[test]
fn exclusive_mode_uses_no_shared_memory_file_and_locks_others_out() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let store = Store::open_with(&path, true, "the archive").unwrap();
    store.create_source("s", "chat", "p", 1).unwrap();
    assert!(dir.path().join("archive.db-wal").exists());
    assert!(!dir.path().join("archive.db-shm").exists());
    let second = Connection::open(&path).unwrap();
    second.busy_timeout(std::time::Duration::ZERO).unwrap();
    assert!(
        second
            .query_row("SELECT count(*) FROM sources", [], |row| row
                .get::<_, i64>(0))
            .is_err()
    );
}

pub(super) fn attachment(name: &str) -> msgarc_protocol::Attachment {
    msgarc_protocol::Attachment {
        name: name.to_string(),
        ..Default::default()
    }
}

pub(super) fn owned(name: &str, bytes: &[u8]) -> msgarc_protocol::Attachment {
    let hash = blake3::hash(bytes).to_hex().to_string();
    msgarc_protocol::Attachment {
        size: Some(bytes.len() as u64),
        stored: Some(msgarc_protocol::Stored::Owned),
        reference: Some(hash.clone()),
        hash: Some(hash),
        ..attachment(name)
    }
}

pub(super) fn mail(id: &str, ts_ms: i64, attachments: Vec<msgarc_protocol::Attachment>) -> NewItem {
    let mut mail = item(id, ts_ms, "광고 본문입니다");
    mail.title = Some("특가 안내".to_string());
    mail.folder = Some("Promotions".to_string());
    mail.recipients = vec![msgarc_protocol::Recipient {
        role: msgarc_protocol::Role::To,
        name: Some("Kim".to_string()),
        address: None,
    }];
    mail.extra = Some(r#"{"headers":"x"}"#.to_string());
    mail.attachments = attachments;
    mail
}

#[test]
fn a_dropped_transaction_changes_nothing() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &item("m1", 1, "kept"), 1, false)
        .unwrap();
    tx.commit().unwrap();
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &item("m2", 2, "lost"), 2, false)
        .unwrap();
    tx.set_cursor(source, "9").unwrap();
    drop(tx);
    assert_eq!(one::<i64>(&store, "SELECT count(*) FROM items"), 1);
    assert_eq!(store.source("chat-main").unwrap().unwrap().cursor, None);
}

#[test]
fn a_second_transaction_cannot_start_while_one_is_open() {
    let (store, _) = store_with_source();
    let _open = store.begin().unwrap();
    assert!(store.begin().is_err());
}
