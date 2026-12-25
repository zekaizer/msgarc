use super::*;

fn item(id: &str, ts_ms: i64, text: &str) -> NewItem {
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

fn store_with_source() -> (Store, i64) {
    let store = Store::open_in_memory().unwrap();
    let source = store
        .create_source("chat-main", "chat", "jsonl", 1)
        .unwrap();
    (store, source.id)
}

fn one<T: rusqlite::types::FromSql>(store: &Store, sql: &str) -> T {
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
fn exclusive_mode_uses_no_shared_memory_file_and_locks_others_out() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let store = Store::open_with(&path, true).unwrap();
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

#[test]
fn an_item_is_stored_once_with_its_fields() {
    let (store, source) = store_with_source();
    let mut new = item("m1", 1_000, "주간회의 자료 공유합니다");
    new.seq = Some(3);
    new.reply_to = Some("m0".to_string());
    new.attachments = vec![msgarc_protocol::Attachment {
        name: "a.pdf".to_string(),
        ..Default::default()
    }];
    new.extra = Some(r#"{"k":1}"#.to_string());

    let tx = store.begin().unwrap();
    assert_eq!(
        tx.upsert_item(source, &new, 50, false).unwrap(),
        Upsert::Inserted
    );
    assert_eq!(
        tx.upsert_item(source, &new, 60, false).unwrap(),
        Upsert::Unchanged
    );
    tx.commit().unwrap();

    assert_eq!(one::<i64>(&store, "SELECT count(*) FROM items"), 1);
    let row = store
        .conn
        .query_row(
            "SELECT s.kind, c.src_container_id, c.name, i.sender_id, i.sender_name, i.ts_ms, i.seq, i.text,
                    i.reply_to, (SELECT group_concat(name) FROM item_attachments WHERE item_id = i.id), i.extra,
                    i.ingested_at, i.fts_version, c.last_ts_ms, c.dirty_from_ms,
                    i.content_hash
             FROM items i JOIN containers c ON c.id = i.container_id JOIN sources s ON s.id = i.source_id",
            [],
            |r| {
                Ok((
                    (r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?),
                    (r.get::<_, String>(4)?, r.get::<_, i64>(5)?, r.get::<_, i64>(6)?, r.get::<_, String>(7)?),
                    (r.get::<_, String>(8)?, r.get::<_, String>(9)?, r.get::<_, String>(10)?, r.get::<_, i64>(11)?),
                    (r.get::<_, Option<i64>>(12)?, r.get::<_, i64>(13)?, r.get::<_, i64>(14)?, r.get::<_, Vec<u8>>(15)?),
                ))
            },
        )
        .unwrap();
    assert_eq!(
        row.0,
        ("chat".into(), "room-1".into(), "가족방".into(), "u1".into())
    );
    assert_eq!(
        row.1,
        ("홍길동".into(), 1_000, 3, "주간회의 자료 공유합니다".into())
    );
    assert_eq!(
        row.2,
        ("m0".into(), "a.pdf".into(), r#"{"k":1}"#.into(), 50)
    );
    assert_eq!(
        row.3,
        (
            None,
            1_000,
            1_000,
            content_hash(None, "주간회의 자료 공유합니다", &[], None).to_vec()
        )
    );
    assert_eq!(
        one::<String>(&store, "SELECT text FROM v_items"),
        "주간회의 자료 공유합니다"
    );
}

#[test]
fn the_same_id_in_two_sources_is_two_items() {
    let (store, first) = store_with_source();
    let second = store
        .create_source("chat-other", "chat", "jsonl", 1)
        .unwrap()
        .id;
    let tx = store.begin().unwrap();
    assert_eq!(
        tx.upsert_item(first, &item("m1", 1, "a"), 1, false)
            .unwrap(),
        Upsert::Inserted
    );
    assert_eq!(
        tx.upsert_item(second, &item("m1", 1, "a"), 1, false)
            .unwrap(),
        Upsert::Inserted
    );
    tx.commit().unwrap();
    assert_eq!(one::<i64>(&store, "SELECT count(*) FROM items"), 2);
    assert_eq!(one::<i64>(&store, "SELECT count(*) FROM containers"), 2);
}

#[test]
fn an_edit_overwrites_and_requests_reindexing() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &item("m1", 5_000, "old"), 1, false)
        .unwrap();
    tx.upsert_item(source, &item("m2", 9_000, "later"), 1, false)
        .unwrap();
    tx.write_fts(1, Some(("", "old")), 1).unwrap();
    tx.tx
        .execute("UPDATE containers SET dirty_from_ms = NULL", [])
        .unwrap();
    assert_eq!(
        tx.upsert_item(source, &item("m1", 5_000, "new"), 2, false)
            .unwrap(),
        Upsert::Updated
    );
    tx.commit().unwrap();

    assert_eq!(
        one::<String>(&store, "SELECT text FROM items WHERE src_item_id = 'm1'"),
        "new"
    );
    assert_eq!(
        one::<Option<i64>>(
            &store,
            "SELECT fts_version FROM items WHERE src_item_id = 'm1'"
        ),
        None
    );
    assert_eq!(
        one::<i64>(&store, "SELECT dirty_from_ms FROM containers"),
        5_000
    );
    assert_eq!(
        one::<i64>(&store, "SELECT last_ts_ms FROM containers"),
        9_000,
        "last_ts_ms is only raised"
    );
    assert_eq!(one::<i64>(&store, "SELECT count(*) FROM items"), 2);
}

fn reaction(key: &str, id: Option<&str>, name: Option<&str>, ts_ms: Option<i64>) -> NewReaction {
    NewReaction {
        key: key.to_string(),
        sender_id: id.map(str::to_string),
        sender_name: name.map(str::to_string),
        ts_ms,
    }
}

/// `(key, who, sender_name, ts_ms, observed_ms)`.
type ReactionRow = (String, String, Option<String>, Option<i64>, i64);

/// Every reaction, in key order.
fn reactions_of(store: &Store) -> Vec<ReactionRow> {
    let mut statement = store
        .conn
        .prepare("SELECT key, who, sender_name, ts_ms, observed_ms FROM item_reactions ORDER BY key, who")
        .unwrap();
    statement
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
}

/// Marks every item indexed and every container chunked, so that a test sees what an upsert asks for.
fn settled(tx: &Tx<'_>) {
    tx.tx
        .execute_batch(
            "UPDATE items SET fts_version = 1; UPDATE containers SET dirty_from_ms = NULL;",
        )
        .unwrap();
}

fn asks_nothing_again(tx: &Tx<'_>) {
    let (indexed, chunked): (Option<i64>, Option<i64>) = tx
        .tx
        .query_row(
            "SELECT (SELECT min(fts_version) FROM items), (SELECT min(dirty_from_ms) FROM containers)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((indexed, chunked), (Some(1), None));
}

#[test]
fn r52_reactions_are_kept_when_not_stated_and_replaced_when_stated() {
    let (store, source) = store_with_source();
    let mut message = item("m1", 5_000, "내일 10시 괜찮을까요?");
    message.reactions = Some(vec![
        reaction("ok", Some("u7"), Some("김서연"), None),
        reaction("like", None, Some("이도윤"), Some(5_500)),
    ]);
    let tx = store.begin().unwrap();
    assert_eq!(
        tx.upsert_item(source, &message, 10, false).unwrap(),
        Upsert::Inserted
    );
    settled(&tx);
    let first = vec![
        (
            "like".to_string(),
            "n이도윤".to_string(),
            Some("이도윤".to_string()),
            Some(5_500),
            10,
        ),
        (
            "ok".to_string(),
            "iu7".to_string(),
            Some("김서연".to_string()),
            None,
            10,
        ),
    ];
    tx.commit().unwrap();
    assert_eq!(reactions_of(&store), first);

    let tx = store.begin().unwrap();
    message.reactions = None;
    assert_eq!(
        tx.upsert_item(source, &message, 20, false).unwrap(),
        Upsert::Unchanged
    );
    tx.commit().unwrap();
    assert_eq!(
        reactions_of(&store),
        first,
        "not known: the stored ones stay"
    );

    let tx = store.begin().unwrap();
    // The same person renamed keeps the reaction, and its observation, by id.
    message.reactions = Some(vec![
        reaction("ok", Some("u7"), Some("김서연 (영업)"), None),
        reaction("heart", Some("u8"), Some("박지후"), None),
    ]);
    assert_eq!(
        tx.upsert_item(source, &message, 30, false).unwrap(),
        Upsert::Amended
    );
    asks_nothing_again(&tx);
    tx.commit().unwrap();
    assert_eq!(
        reactions_of(&store),
        [
            (
                "heart".to_string(),
                "iu8".to_string(),
                Some("박지후".to_string()),
                None,
                30
            ),
            (
                "ok".to_string(),
                "iu7".to_string(),
                Some("김서연 (영업)".to_string()),
                None,
                10
            ),
        ]
    );

    let tx = store.begin().unwrap();
    assert_eq!(
        tx.upsert_item(source, &message, 40, false).unwrap(),
        Upsert::Unchanged
    );
    message.reactions = Some(vec![]);
    assert_eq!(
        tx.upsert_item(source, &message, 50, false).unwrap(),
        Upsert::Amended
    );
    tx.commit().unwrap();
    assert_eq!(reactions_of(&store), []);
}

#[test]
fn r52_reactions_keep_the_order_the_record_states_them() {
    let (store, source) = store_with_source();
    let order = |store: &Store| -> Vec<(String, i64)> {
        store
            .conn
            .prepare("SELECT who, pos FROM item_reactions ORDER BY pos")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    let mut message = item("m1", 5_000, "회의 끝");
    message.reactions = Some(vec![
        reaction("ok", Some("u7"), None, None),
        reaction("ok", Some("u3"), None, None),
    ]);
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &message, 10, false).unwrap();
    tx.commit().unwrap();
    assert_eq!(
        order(&store),
        [("iu7".to_string(), 0), ("iu3".to_string(), 1)]
    );

    message.reactions.as_mut().unwrap().reverse();
    let tx = store.begin().unwrap();
    assert_eq!(
        tx.upsert_item(source, &message, 20, false).unwrap(),
        Upsert::Amended
    );
    tx.commit().unwrap();
    assert_eq!(
        order(&store),
        [("iu3".to_string(), 0), ("iu7".to_string(), 1)]
    );
}

#[test]
fn r52_the_same_person_with_the_same_key_twice_counts_once() {
    let (store, source) = store_with_source();
    let mut message = item("m1", 5_000, "회의 끝");
    message.reactions = Some(vec![
        reaction("ok", Some("u7"), Some("김서연"), None),
        reaction("ok", Some("u7"), Some("김서연"), Some(5_100)),
        reaction("ok", None, Some("u7"), None),
    ]);
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &message, 10, false).unwrap();
    tx.commit().unwrap();
    assert_eq!(
        reactions_of(&store),
        [
            (
                "ok".to_string(),
                "iu7".to_string(),
                Some("김서연".to_string()),
                Some(5_100),
                10
            ),
            (
                "ok".to_string(),
                "nu7".to_string(),
                Some("u7".to_string()),
                None,
                10
            ),
        ],
        "an id and a name that read alike are two people"
    );
}

#[test]
fn r52_an_edit_time_is_replaced_when_stated_and_kept_otherwise() {
    let (store, source) = store_with_source();
    let edited = |store: &Store| one::<Option<i64>>(store, "SELECT edited_ms FROM items");
    let mut message = item("m1", 5_000, "first");
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &message, 10, false).unwrap();
    settled(&tx);
    message.edited_ms = Some(6_000);
    assert_eq!(
        tx.upsert_item(source, &message, 20, false).unwrap(),
        Upsert::Amended
    );
    asks_nothing_again(&tx);
    tx.commit().unwrap();
    assert_eq!(edited(&store), Some(6_000));

    let tx = store.begin().unwrap();
    message.edited_ms = None;
    assert_eq!(
        tx.upsert_item(source, &message, 30, false).unwrap(),
        Upsert::Unchanged
    );
    tx.commit().unwrap();
    assert_eq!(edited(&store), Some(6_000));

    let tx = store.begin().unwrap();
    message.text = "second".to_string();
    message.edited_ms = Some(7_000);
    assert_eq!(
        tx.upsert_item(source, &message, 40, false).unwrap(),
        Upsert::Updated
    );
    tx.commit().unwrap();
    assert_eq!(edited(&store), Some(7_000));
}

#[test]
fn r52_a_changed_text_alone_is_no_edit_time() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &item("m1", 5_000, "first"), 10, false)
        .unwrap();
    tx.upsert_item(source, &item("m1", 5_000, "rendered otherwise"), 20, false)
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(
        one::<Option<i64>>(&store, "SELECT edited_ms FROM items"),
        None
    );
}

#[test]
fn r52_a_removed_item_loses_its_reactions_and_edit_time() {
    let (store, source) = store_with_source();
    let mut message = item("m1", 5_000, "회의 끝");
    message.edited_ms = Some(6_000);
    message.reactions = Some(vec![reaction("ok", Some("u7"), Some("김서연"), None)]);
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &message, 10, false).unwrap();
    let id = tx.tx.last_insert_rowid();
    tx.remove_items(&[id], 20, "test").unwrap();
    assert_eq!(
        tx.upsert_item(source, &message, 30, false).unwrap(),
        Upsert::Removed
    );
    tx.commit().unwrap();
    assert_eq!(reactions_of(&store), []);
    assert_eq!(
        one::<Option<i64>>(&store, "SELECT edited_ms FROM items"),
        None
    );
}

#[test]
fn a_title_change_is_an_edit() {
    let (store, source) = store_with_source();
    let mut mail = item("m1", 1, "body");
    mail.title = Some("first".to_string());
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &mail, 1, false).unwrap();
    mail.title = Some("second".to_string());
    assert_eq!(
        tx.upsert_item(source, &mail, 2, false).unwrap(),
        Upsert::Updated
    );
    tx.commit().unwrap();
    assert_eq!(one::<String>(&store, "SELECT title FROM items"), "second");
}

#[test]
fn delete_leaves_a_tombstone_and_the_item_can_come_back() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &item("m1", 7_000, "text"), 1, false)
        .unwrap();
    tx.write_fts(1, Some(("", "text")), 1).unwrap();
    tx.tx
        .execute("UPDATE containers SET dirty_from_ms = NULL", [])
        .unwrap();

    assert!(!tx.delete_item(source, "unknown", 10).unwrap());
    assert!(tx.delete_item(source, "m1", 10).unwrap());
    assert!(
        !tx.delete_item(source, "m1", 11).unwrap(),
        "already deleted"
    );
    tx.commit().unwrap();
    assert_eq!(one::<i64>(&store, "SELECT deleted_at FROM items"), 10);
    assert_eq!(
        one::<Option<i64>>(&store, "SELECT fts_version FROM items"),
        None
    );
    assert_eq!(
        one::<i64>(&store, "SELECT dirty_from_ms FROM containers"),
        7_000
    );
    assert_eq!(one::<i64>(&store, "SELECT count(*) FROM v_items"), 0);

    let tx = store.begin().unwrap();
    tx.write_fts(1, None, 1).unwrap();
    assert_eq!(
        tx.upsert_item(source, &item("m1", 7_000, "text"), 20, false)
            .unwrap(),
        Upsert::Updated
    );
    tx.commit().unwrap();
    assert_eq!(
        one::<Option<i64>>(&store, "SELECT deleted_at FROM items"),
        None
    );
    assert_eq!(
        one::<Option<i64>>(&store, "SELECT fts_version FROM items"),
        None
    );
    assert_eq!(one::<i64>(&store, "SELECT count(*) FROM items"), 1);
}

fn kim() -> msgarc_protocol::Recipient {
    msgarc_protocol::Recipient {
        role: msgarc_protocol::Role::To,
        name: Some("Kim".into()),
        address: Some("kim@example.com".into()),
    }
}

fn recipients_of(
    store: &Store,
    src_item_id: &str,
) -> Vec<(String, Option<String>, Option<String>)> {
    store
        .conn()
        .prepare(
            "SELECT r.role, r.name, r.address FROM item_recipients r JOIN items i ON i.id = r.item_id
             WHERE i.src_item_id = ?1 ORDER BY r.pos",
        )
        .unwrap()
        .query_map([src_item_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn an_archive_of_schema_1_gains_recipients_and_folders_and_keeps_its_items() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 1;
             INSERT INTO sources (id, name, kind, plugin, created_at) VALUES (1, 'work-mail', 'email', 'p', 0);
             INSERT INTO containers (id, source_id, src_container_id) VALUES (1, 1, 't1');
             INSERT INTO items (source_id, container_id, src_item_id, ts_ms, text, content_hash, ingested_at)
             VALUES (1, 1, 'm1', 0, '본문', x'00', 0);",
        )
        .unwrap();
    }
    let store = Store::open(&path).unwrap();
    assert_eq!(one::<i64>(&store, "PRAGMA user_version"), 11);
    assert_eq!(
        one::<Option<String>>(&store, "SELECT folder FROM items WHERE src_item_id = 'm1'"),
        None
    );
    assert_eq!(
        one::<i64>(&store, "SELECT count(*) FROM item_recipients"),
        0
    );
}

fn attachment(name: &str) -> msgarc_protocol::Attachment {
    msgarc_protocol::Attachment {
        name: name.to_string(),
        ..Default::default()
    }
}

/// name, mime, size, inline, content_id, stored, ref, hash of every attachment, in order.
#[allow(clippy::type_complexity)]
fn attachment_rows(
    store: &Store,
) -> Vec<(
    String,
    Option<String>,
    Option<i64>,
    bool,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
)> {
    store
        .conn
        .prepare(
            "SELECT name, mime, size, inline, content_id, stored, ref, hash FROM item_attachments
             ORDER BY item_id, pos",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
                row.get(7)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn an_archive_of_schema_2_keeps_its_attachments_as_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.execute_batch(MIGRATIONS[1]).unwrap();
        conn.execute_batch(
            r#"PRAGMA user_version = 2;
             INSERT INTO sources (id, name, kind, plugin, created_at) VALUES (1, 'work-mail', 'email', 'p', 0);
             INSERT INTO containers (id, source_id, src_container_id) VALUES (1, 1, 't1');
             INSERT INTO items (source_id, container_id, src_item_id, ts_ms, text, content_hash, ingested_at, attachments)
             VALUES (1, 1, 'm1', 0, '본문', x'00', 0, '[{"name":"회의록.pdf","mime":"application/pdf","size":1200},{"name":"a.png"}]'),
                    (1, 1, 'm2', 1, '본문', x'00', 0, NULL),
                    (1, 1, 'm3', 2, '본문', x'00', 0, '[{"name":"cut off'),
                    (1, 1, 'm4', 3, '본문', x'00', 0, '{"name":"not a list"}'),
                    (1, 1, 'm5', 4, '본문', x'00', 0, '[{"mime":"no/name"}, 7]');"#,
        )
        .unwrap();
    }
    let store = Store::open(&path).unwrap();
    assert_eq!(one::<i64>(&store, "PRAGMA user_version"), 11);
    assert_eq!(
        attachment_rows(&store),
        [
            (
                "회의록.pdf".to_string(),
                Some("application/pdf".to_string()),
                Some(1200),
                false,
                None,
                None,
                None,
                None
            ),
            (
                "a.png".to_string(),
                None,
                None,
                false,
                None,
                None,
                None,
                None
            ),
            (
                String::new(),
                Some("no/name".to_string()),
                None,
                false,
                None,
                None,
                None,
                None
            )
        ],
        "a list that cannot be read is dropped, and the archive still opens"
    );
    assert_eq!(one::<i64>(&store, "SELECT count(*) FROM items"), 5);
    assert_eq!(
        one::<i64>(
            &store,
            "SELECT count(*) FROM pragma_table_info('items') WHERE name = 'attachments'"
        ),
        0,
        "the JSON column is gone"
    );
}

#[test]
fn attachments_are_rows_that_a_second_ingest_replaces_without_reindexing() {
    let (store, source) = store_with_source();
    let mut mail = item("m1", 5_000, "본문");
    mail.attachments = vec![attachment("plan.pdf"), attachment("logo.png")];
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &mail, 10, false).unwrap();
    tx.commit().unwrap();
    store
        .conn
        .execute("UPDATE items SET fts_version = 1", [])
        .unwrap();
    store
        .conn
        .execute("UPDATE containers SET dirty_from_ms = NULL", [])
        .unwrap();
    assert_eq!(
        attachment_rows(&store)
            .iter()
            .map(|row| row.0.as_str())
            .collect::<Vec<_>>(),
        ["plan.pdf", "logo.png"]
    );

    let hash = "ab".repeat(32);
    mail.attachments = vec![
        msgarc_protocol::Attachment {
            mime: Some("application/pdf".to_string()),
            size: Some(3),
            stored: Some(msgarc_protocol::Stored::Owned),
            reference: Some(hash.clone()),
            hash: Some(hash.clone()),
            ..attachment("plan.pdf")
        },
        msgarc_protocol::Attachment {
            stored: Some(msgarc_protocol::Stored::Referenced),
            reference: Some("files/logo.png".to_string()),
            inline: true,
            content_id: Some("logo@example.com".to_string()),
            ..attachment("logo.png")
        },
    ];
    let tx = store.begin().unwrap();
    assert_eq!(
        tx.upsert_item(source, &mail, 20, false).unwrap(),
        Upsert::Reattached
    );
    assert_eq!(
        tx.upsert_item(source, &mail, 30, false).unwrap(),
        Upsert::Unchanged
    );
    tx.commit().unwrap();
    assert_eq!(
        attachment_rows(&store),
        [
            (
                "plan.pdf".to_string(),
                Some("application/pdf".to_string()),
                Some(3),
                false,
                None,
                Some("owned".to_string()),
                Some(hash.clone()),
                Some(hash)
            ),
            (
                "logo.png".to_string(),
                None,
                None,
                true,
                Some("logo@example.com".to_string()),
                Some("referenced".to_string()),
                Some("files/logo.png".to_string()),
                None
            )
        ]
    );
    assert_eq!(
        one::<Option<i64>>(&store, "SELECT fts_version FROM items"),
        Some(1),
        "the text is as indexed"
    );
    assert_eq!(
        one::<Option<i64>>(&store, "SELECT dirty_from_ms FROM containers"),
        None,
        "no chunk holds an attachment"
    );

    mail.attachments.clear();
    let tx = store.begin().unwrap();
    assert_eq!(
        tx.upsert_item(source, &mail, 40, false).unwrap(),
        Upsert::Reattached
    );
    tx.commit().unwrap();
    assert!(attachment_rows(&store).is_empty());
}

fn owned(name: &str, bytes: &[u8]) -> msgarc_protocol::Attachment {
    let hash = blake3::hash(bytes).to_hex().to_string();
    msgarc_protocol::Attachment {
        size: Some(bytes.len() as u64),
        stored: Some(msgarc_protocol::Stored::Owned),
        reference: Some(hash.clone()),
        hash: Some(hash),
        ..attachment(name)
    }
}

fn referenced(name: &str) -> msgarc_protocol::Attachment {
    msgarc_protocol::Attachment {
        size: Some(500),
        stored: Some(msgarc_protocol::Stored::Referenced),
        reference: Some(format!("files/{name}")),
        ..attachment(name)
    }
}

fn mail(id: &str, ts_ms: i64, attachments: Vec<msgarc_protocol::Attachment>) -> NewItem {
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

fn queued(store: &Store) -> Vec<String> {
    store
        .discards()
        .unwrap()
        .into_iter()
        .map(|(_, source, hash)| format!("{source}:{}", &hash[..4]))
        .collect()
}

#[test]
#[allow(clippy::type_complexity)]
fn a_removed_original_leaves_its_row_and_goes_to_the_plugin_once_nothing_needs_it() {
    let (store, source) = store_with_source();
    let banner = blake3::hash(b"banner").to_hex().to_string();
    let tx = store.begin().unwrap();
    tx.upsert_item(
        source,
        &mail(
            "m1",
            1_000,
            vec![
                owned("banner.jpg", b"banner"),
                referenced("price.xlsx"),
                attachment("old.txt"),
            ],
        ),
        0,
        false,
    )
    .unwrap();
    tx.upsert_item(
        source,
        &mail("m2", 2_000, vec![owned("banner.jpg", b"banner")]),
        0,
        false,
    )
    .unwrap();
    tx.commit().unwrap();

    let tx = store.begin().unwrap();
    let first = tx
        .remove_attachments(&[(1, 0), (1, 1), (1, 2), (1, 9), (7, 0)], 50, "advertising")
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(
        first,
        Removal {
            items: 0,
            attachments: 2,
            originals: 0,
            bytes: 0,
            shared: 1,
            referenced: 1
        },
        "an attachment without an original and one that does not exist are passed over"
    );
    assert!(queued(&store).is_empty(), "m2 still needs the banner");
    let rows: Vec<(String, Option<String>, Option<String>, Option<String>, Option<i64>, Option<String>)> = store
        .conn
        .prepare("SELECT name, stored, ref, hash, removed_at, removed_reason FROM item_attachments WHERE item_id = 1 ORDER BY pos")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        rows,
        [
            (
                "banner.jpg".to_string(),
                None,
                None,
                Some(banner.clone()),
                Some(50),
                Some("advertising".to_string())
            ),
            (
                "price.xlsx".to_string(),
                None,
                None,
                None,
                Some(50),
                Some("advertising".to_string())
            ),
            ("old.txt".to_string(), None, None, None, None, None)
        ]
    );

    let tx = store.begin().unwrap();
    let second = tx
        .remove_attachments(&[(2, 0), (1, 0)], 60, "advertising")
        .unwrap();
    assert_eq!(
        second,
        Removal {
            attachments: 1,
            originals: 1,
            bytes: 6,
            ..Removal::default()
        }
    );
    assert_eq!(
        tx.remove_attachments(&[(2, 0)], 70, "again").unwrap(),
        Removal::default()
    );
    tx.commit().unwrap();
    assert_eq!(queued(&store), [format!("chat-main:{}", &banner[..4])]);
    assert_eq!(
        one::<i64>(
            &store,
            "SELECT removed_at FROM item_attachments WHERE item_id = 2"
        ),
        60,
        "the first removal stands"
    );

    let tx = store.begin().unwrap();
    tx.forget_discards(source, std::slice::from_ref(&banner))
        .unwrap();
    tx.commit().unwrap();
    assert!(queued(&store).is_empty());

    // The source sends the mail again, and the plugin kept the file once more.
    let tx = store.begin().unwrap();
    assert_eq!(
        tx.upsert_item(
            source,
            &mail("m2", 2_000, vec![owned("banner.jpg", b"banner")]),
            80,
            false
        )
        .unwrap(),
        Upsert::Unchanged
    );
    tx.commit().unwrap();
    assert_eq!(
        one::<Option<String>>(
            &store,
            "SELECT stored FROM item_attachments WHERE item_id = 2"
        ),
        None,
        "the original stays removed"
    );
    assert_eq!(queued(&store), [format!("chat-main:{}", &banner[..4])]);
}

#[test]
#[allow(clippy::type_complexity)]
fn a_removed_item_keeps_only_what_recognizes_it_and_never_comes_back() {
    let (store, source) = store_with_source();
    let other = store.create_source("news", "email", "p", 1).unwrap().id;
    let banner = blake3::hash(b"banner").to_hex().to_string();
    let tx = store.begin().unwrap();
    tx.upsert_item(
        source,
        &mail(
            "m1",
            1_000,
            vec![owned("banner.jpg", b"banner"), referenced("price.xlsx")],
        ),
        0,
        false,
    )
    .unwrap();
    tx.upsert_item(source, &mail("m2", 2_000, vec![]), 0, false)
        .unwrap();
    // The same file in another source is that plugin's own copy.
    tx.upsert_item(
        other,
        &mail("n1", 3_000, vec![owned("banner.jpg", b"banner")]),
        0,
        false,
    )
    .unwrap();
    tx.commit().unwrap();
    store
        .conn
        .execute("UPDATE items SET fts_version = 1", [])
        .unwrap();
    store
        .conn
        .execute("UPDATE containers SET dirty_from_ms = NULL", [])
        .unwrap();

    let tx = store.begin().unwrap();
    let removal = tx.remove_items(&[1, 99], 50, "advertising").unwrap();
    assert_eq!(
        tx.remove_items(&[1], 60, "again").unwrap(),
        Removal::default()
    );
    tx.commit().unwrap();
    assert_eq!(
        removal,
        Removal {
            items: 1,
            attachments: 2,
            originals: 1,
            bytes: 6,
            shared: 0,
            referenced: 1
        }
    );
    assert_eq!(queued(&store), [format!("chat-main:{}", &banner[..4])]);
    let row: (String, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, i64, i64, Option<String>, Option<i64>) = store
        .conn
        .query_row(
            "SELECT text, title, sender_name, sender_id, extra, folder, deleted_at, removed_at, removed_reason, fts_version
             FROM items WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?)),
        )
        .unwrap();
    assert_eq!(
        row,
        (
            String::new(),
            None,
            None,
            None,
            None,
            None,
            50,
            50,
            Some("advertising".to_string()),
            None
        )
    );
    assert_eq!(
        one::<i64>(
            &store,
            "SELECT count(*) FROM item_recipients WHERE item_id = 1"
        ),
        0
    );
    assert_eq!(
        one::<i64>(
            &store,
            "SELECT count(*) FROM item_attachments WHERE item_id = 1"
        ),
        0
    );
    assert_eq!(one::<i64>(&store, "SELECT count(*) FROM v_items"), 2);
    assert_eq!(
        one::<Option<i64>>(&store, "SELECT dirty_from_ms FROM containers WHERE id = 1"),
        Some(1_000),
        "the chunks around it are stale"
    );
    assert_eq!(
        one::<i64>(
            &store,
            "SELECT count(*) FROM item_attachments WHERE item_id = 3 AND stored = 'owned'"
        ),
        1,
        "the other source keeps its copy"
    );

    let tx = store.begin().unwrap();
    tx.forget_discards(source, std::slice::from_ref(&banner))
        .unwrap();
    assert_eq!(
        tx.upsert_item(
            source,
            &mail("m1", 1_000, vec![owned("banner.jpg", b"banner")]),
            70,
            false
        )
        .unwrap(),
        Upsert::Removed
    );
    assert!(!tx.delete_item(source, "m1", 80).unwrap());
    tx.commit().unwrap();
    assert_eq!(
        one::<String>(&store, "SELECT text FROM items WHERE id = 1"),
        ""
    );
    assert_eq!(
        one::<i64>(
            &store,
            "SELECT count(*) FROM item_attachments WHERE item_id = 1"
        ),
        0
    );
    assert_eq!(
        queued(&store),
        [format!("chat-main:{}", &banner[..4])],
        "what the plugin kept again is discarded again"
    );
}

#[test]
fn a_removed_original_stays_removed_when_the_mail_changes() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    let first = mail(
        "m1",
        1_000,
        vec![owned("a.pdf", b"same"), referenced("b.xlsx")],
    );
    tx.upsert_item(source, &first, 0, false).unwrap();
    tx.remove_attachments(&[(1, 0), (1, 1)], 50, "x").unwrap();
    let mut edited = mail(
        "m1",
        1_000,
        vec![
            owned("a.pdf", b"same"),
            referenced("b.xlsx"),
            owned("new.pdf", b"new"),
        ],
    );
    edited.text = "고친 본문".to_string();
    assert_eq!(
        tx.upsert_item(source, &edited, 60, false).unwrap(),
        Upsert::Updated
    );
    tx.commit().unwrap();
    let rows: Vec<(String, Option<String>, Option<i64>)> = store
        .conn
        .prepare("SELECT name, stored, removed_at FROM item_attachments ORDER BY pos")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        rows,
        [
            ("a.pdf".to_string(), None, Some(50)),
            ("b.xlsx".to_string(), None, Some(50)),
            ("new.pdf".to_string(), Some("owned".to_string()), None)
        ]
    );
    assert_eq!(
        queued(&store).len(),
        1,
        "the copy the plugin kept again goes"
    );
}

#[test]
fn an_original_of_an_item_deleted_at_the_source_is_still_needed() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    tx.upsert_item(
        source,
        &mail("m1", 1_000, vec![owned("a.pdf", b"same")]),
        0,
        false,
    )
    .unwrap();
    tx.upsert_item(
        source,
        &mail("m2", 2_000, vec![owned("a.pdf", b"same")]),
        0,
        false,
    )
    .unwrap();
    tx.delete_item(source, "m2", 10).unwrap();
    let removal = tx.remove_items(&[1], 50, "x").unwrap();
    tx.commit().unwrap();
    assert_eq!(
        (removal.originals, removal.shared),
        (0, 1),
        "m2 may come back"
    );
    assert!(queued(&store).is_empty());
}

#[test]
fn a_mail_keeps_its_recipients_and_folder() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    let mut mail = item("m1", 5_000, "본문");
    mail.recipients = vec![
        kim(),
        msgarc_protocol::Recipient {
            role: msgarc_protocol::Role::Cc,
            name: None,
            address: Some("lee@example.com".into()),
        },
    ];
    mail.folder = Some("Sent".into());
    tx.upsert_item(source, &mail, 1, false).unwrap();
    tx.commit().unwrap();
    assert_eq!(
        recipients_of(&store, "m1"),
        [
            (
                "to".into(),
                Some("Kim".into()),
                Some("kim@example.com".into())
            ),
            ("cc".into(), None, Some("lee@example.com".into()))
        ]
    );
    assert_eq!(
        one::<Option<String>>(&store, "SELECT folder FROM items"),
        Some("Sent".into())
    );
}

#[test]
fn recipients_and_a_folder_that_arrive_later_replace_the_stored_ones() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    let mut mail = item("m1", 5_000, "본문");
    tx.upsert_item(source, &mail, 1, false).unwrap();
    mail.recipients = vec![kim()];
    mail.folder = Some("INBOX".into());
    assert_eq!(
        tx.upsert_item(source, &mail, 2, false).unwrap(),
        Upsert::Updated,
        "an ingest with --full fills mail stored before recipients were fields"
    );
    assert_eq!(
        tx.upsert_item(source, &mail, 3, false).unwrap(),
        Upsert::Unchanged
    );
    mail.recipients.clear();
    assert_eq!(
        tx.upsert_item(source, &mail, 4, false).unwrap(),
        Upsert::Updated
    );
    tx.commit().unwrap();
    assert!(recipients_of(&store, "m1").is_empty());
    assert_eq!(
        one::<Option<String>>(&store, "SELECT folder FROM items"),
        Some("INBOX".into())
    );
}

#[test]
fn an_item_without_recipients_or_folder_keeps_the_hash_it_had() {
    assert_eq!(
        content_hash(None, "주간회의", &[], None),
        *blake3::hash("\0주간회의".as_bytes()).as_bytes(),
        "a stored chat item is not rewritten by the next ingest"
    );
    assert_ne!(
        content_hash(None, "주간회의", &[kim()], None),
        content_hash(None, "주간회의", &[], None)
    );
    assert_ne!(
        content_hash(None, "주간회의", &[], Some("Sent")),
        content_hash(None, "주간회의", &[], None)
    );
}

fn category_of(store: &Store, id: &str) -> (Option<String>, Option<String>) {
    store
        .conn
        .query_row(
            "SELECT category, category_name FROM items WHERE src_item_id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
}

fn pair(class: &str, name: &str) -> (Option<String>, Option<String>) {
    (Some(class.to_string()), Some(name.to_string()))
}

#[test]
fn an_item_keeps_its_category_and_the_one_it_arrives_with_next_replaces_it() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    let mut review = item("m1", 5_000, "patch set 2 uploaded");
    review.category = Some("auto/gerrit".to_string());
    assert_eq!(
        tx.upsert_item(source, &review, 1, false).unwrap(),
        Upsert::Inserted
    );
    tx.tx
        .execute("UPDATE containers SET dirty_from_ms = NULL", [])
        .unwrap();
    tx.tx
        .execute("UPDATE items SET fts_version = 1", [])
        .unwrap();
    assert_eq!(
        tx.upsert_item(source, &review, 2, false).unwrap(),
        Upsert::Unchanged
    );
    tx.commit().unwrap();
    assert_eq!(category_of(&store, "m1"), pair("auto", "gerrit"));
    assert_eq!(
        one::<Option<String>>(&store, "SELECT category FROM v_items"),
        Some("auto/gerrit".to_string())
    );

    // The same content with another category, then with none.
    let tx = store.begin().unwrap();
    review.category = Some("noise/ci".to_string());
    assert_eq!(
        tx.upsert_item(source, &review, 3, false).unwrap(),
        Upsert::Recategorized
    );
    tx.commit().unwrap();
    assert_eq!(category_of(&store, "m1"), pair("noise", "ci"));
    assert_eq!(
        one::<Option<i64>>(&store, "SELECT dirty_from_ms FROM containers"),
        Some(5_000),
        "a chunk has one category, and noise is in none"
    );
    assert_eq!(
        one::<Option<i64>>(&store, "SELECT fts_version FROM items"),
        Some(1),
        "the index holds no category"
    );
    let tx = store.begin().unwrap();
    review.category = None;
    assert_eq!(
        tx.upsert_item(source, &review, 4, false).unwrap(),
        Upsert::Recategorized
    );
    // Changed content brings its category along.
    review.text = "patch set 3 uploaded".to_string();
    review.category = Some("auto/gerrit".to_string());
    assert_eq!(
        tx.upsert_item(source, &review, 5, false).unwrap(),
        Upsert::Updated
    );
    tx.commit().unwrap();
    assert_eq!(category_of(&store, "m1"), pair("auto", "gerrit"));
}

#[test]
fn a_removed_or_deleted_item_has_no_category_and_takes_none() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    for id in ["removed", "deleted"] {
        let mut ad = item(id, 5_000, "광고");
        ad.category = Some("noise/bulk".to_string());
        tx.upsert_item(source, &ad, 1, false).unwrap();
    }
    let removed: i64 = tx
        .tx
        .query_row(
            "SELECT id FROM items WHERE src_item_id = 'removed'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    tx.remove_items(&[removed], 2, "test").unwrap();
    tx.delete_item(source, "deleted", 2).unwrap();
    assert!(
        !tx.set_category(source, "removed", Some("auto/bot"))
            .unwrap()
    );
    assert!(
        !tx.set_category(source, "deleted", Some("auto/bot"))
            .unwrap()
    );
    tx.commit().unwrap();
    assert_eq!(
        category_of(&store, "removed"),
        (None, None),
        "what is left of a removed item says nothing about it"
    );
    assert_eq!(
        category_of(&store, "deleted"),
        pair("noise", "bulk"),
        "an item deleted at the source may come back as it was"
    );
}

#[test]
fn set_category_changes_what_differs_and_marks_the_container() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &item("m1", 5_000, "one"), 1, false)
        .unwrap();
    tx.upsert_item(source, &item("m2", 9_000, "two"), 1, false)
        .unwrap();
    tx.tx
        .execute("UPDATE containers SET dirty_from_ms = NULL", [])
        .unwrap();
    assert!(!tx.set_category(source, "m1", None).unwrap(), "it had none");
    assert!(!tx.set_category(source, "gone", Some("noise/spam")).unwrap());
    assert!(tx.set_category(source, "m2", Some("noise/spam")).unwrap());
    assert!(!tx.set_category(source, "m2", Some("noise/spam")).unwrap());
    assert!(tx.set_category(source, "m2", Some("noise/bulk")).unwrap());
    tx.commit().unwrap();
    assert_eq!(category_of(&store, "m1"), (None, None));
    assert_eq!(category_of(&store, "m2"), pair("noise", "bulk"));
    assert_eq!(
        one::<Option<i64>>(&store, "SELECT dirty_from_ms FROM containers"),
        Some(9_000)
    );
    // An item of another source with the same id is not touched.
    let other = store.create_source("other", "chat", "jsonl", 1).unwrap();
    let tx = store.begin().unwrap();
    tx.upsert_item(other.id, &item("m1", 1, "theirs"), 1, false)
        .unwrap();
    assert!(tx.set_category(source, "m1", Some("auto/bot")).unwrap());
    tx.commit().unwrap();
    assert_eq!(
        one::<i64>(&store, "SELECT count(*) FROM items WHERE category = 'auto'"),
        1
    );
}

#[test]
fn stored_items_come_back_as_the_records_their_plugin_wrote() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    let mut full = mail("m1", 1_764_240_000_123, vec![owned("a.pdf", b"pdf")]);
    full.seq = Some(7);
    full.title = Some("주간 보고".to_string());
    full.reply_to = Some("m0".to_string());
    full.extra = Some(r#"{"headers":"X-Test: 1"}"#.to_string());
    full.recipients = vec![kim()];
    full.folder = Some("INBOX".to_string());
    full.restriction_mask = tx
        .restriction_mask(&["corp".to_string(), "hr".to_string()])
        .unwrap();
    full.category = Some("auto/ticket".to_string());
    tx.upsert_item(source, &full, 1, false).unwrap();
    tx.upsert_item(source, &item("m2", 2_000, "second"), 1, false)
        .unwrap();
    tx.upsert_item(
        source,
        &item("m3", 3_000, "deleted at the source"),
        1,
        false,
    )
    .unwrap();
    tx.delete_item(source, "m3", 5).unwrap();
    tx.upsert_item(source, &item("m4", 4_000, "removed by the user"), 1, false)
        .unwrap();
    tx.upsert_item(source, &item("m5", 5_000, "fifth"), 1, false)
        .unwrap();
    let removed: i64 = tx
        .tx
        .query_row("SELECT id FROM items WHERE src_item_id = 'm4'", [], |row| {
            row.get(0)
        })
        .unwrap();
    tx.remove_items(&[removed], 6, "test").unwrap();
    tx.commit().unwrap();
    let other = store.create_source("other", "chat", "jsonl", 1).unwrap();
    let tx = store.begin().unwrap();
    tx.upsert_item(other.id, &item("x1", 1, "of another source"), 1, false)
        .unwrap();
    tx.commit().unwrap();

    let tx = store.begin().unwrap();
    let all = tx.stored_items(source, 0, usize::MAX).unwrap();
    let ids: Vec<&str> = all.iter().map(|(_, item)| item.id.as_str()).collect();
    assert_eq!(ids, ["m1", "m2", "m5"]);
    let (_, first) = &all[0];
    assert_eq!(
        serde_json::to_value(first).unwrap(),
        serde_json::json!({
            "id": "m1",
            "container": {"id": "room-1", "name": "가족방"},
            "sender": {"id": "u1", "name": "홍길동"},
            "ts": "2025-11-27T10:40:00.123Z",
            "seq": 7,
            "text": "광고 본문입니다",
            "title": "주간 보고",
            "reply_to": "m0",
            "attachments": [serde_json::to_value(owned("a.pdf", b"pdf")).unwrap()],
            "recipients": [serde_json::to_value(kim()).unwrap()],
            "folder": "INBOX",
            "extra": {"headers": "X-Test: 1"},
            "restrictions": ["corp", "hr"],
            "category": "auto/ticket",
        })
    );

    // Pages: from the row after the last one, and at least one item however small the limit.
    let page = tx.stored_items(source, 0, 1).unwrap();
    assert_eq!(page.len(), 1);
    let rest = tx.stored_items(source, page[0].0, usize::MAX).unwrap();
    let ids: Vec<&str> = rest.iter().map(|(_, item)| item.id.as_str()).collect();
    assert_eq!(ids, ["m2", "m5"]);
    let one_line = serde_json::to_string(&rest[0].1).unwrap().len();
    let two = tx.stored_items(source, page[0].0, one_line + 1).unwrap();
    assert_eq!(two.len(), 1, "the second item would pass the limit");
    assert!(
        tx.stored_items(source, rest[1].0, usize::MAX)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_page_of_stored_items_reads_the_source_in_row_order_through_an_index_without_sorting() {
    let (store, _) = store_with_source();
    let mut explained = store
        .conn
        .prepare(&format!("EXPLAIN QUERY PLAN {STORED_ITEMS}"))
        .unwrap();
    let plan: Vec<String> = explained
        .query_map(params![1, 0], |row| row.get(3))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(
        plan[0].contains("USING INDEX items_source_id (source_id=? AND id>?)"),
        "{plan:?}"
    );
    assert!(
        plan.iter().all(|detail| !detail.contains("TEMP B-TREE")),
        "{plan:?}"
    );
}

#[test]
fn a_source_remembers_the_annotator_of_its_categories() {
    let (store, source) = store_with_source();
    assert_eq!(store.source("chat-main").unwrap().unwrap().annotator, None);
    let tx = store.begin().unwrap();
    tx.set_annotator(source, Some("rules-2")).unwrap();
    tx.commit().unwrap();
    assert_eq!(
        store
            .source("chat-main")
            .unwrap()
            .unwrap()
            .annotator
            .as_deref(),
        Some("rules-2")
    );
}

#[test]
fn an_archive_of_schema_4_gains_categories_and_keeps_its_items() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    {
        let conn = Connection::open(&path).unwrap();
        for schema in &MIGRATIONS[..4] {
            conn.execute_batch(schema).unwrap();
        }
        conn.execute_batch(
            "PRAGMA user_version = 4;
             INSERT INTO sources (id, name, kind, plugin, created_at) VALUES (1, 's', 'chat', 'jsonl', 1);
             INSERT INTO containers (id, source_id, src_container_id, name) VALUES (1, 1, 'r', 'room');
             INSERT INTO items (source_id, container_id, src_item_id, sender_name, ts_ms, text, content_hash, ingested_at)
             VALUES (1, 1, 'm1', 'kim', 1000, 'kept', x'00', 1);",
        )
        .unwrap();
    }
    let store = Store::open(&path).unwrap();
    assert_eq!(one::<i64>(&store, "PRAGMA user_version"), 11);
    assert_eq!(category_of(&store, "m1"), (None, None));
    assert_eq!(one::<String>(&store, "SELECT text FROM v_items"), "kept");
    assert_eq!(
        one::<Option<String>>(&store, "SELECT category FROM v_items"),
        None
    );
    assert_eq!(store.source("s").unwrap().unwrap().annotator, None);
}

#[test]
fn an_archive_of_schema_5_keeps_its_labels_as_restrictions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    {
        let conn = Connection::open(&path).unwrap();
        for schema in &MIGRATIONS[..5] {
            conn.execute_batch(schema).unwrap();
        }
        conn.execute_batch(
            "PRAGMA user_version = 5;
             INSERT INTO labels (id, name) VALUES (0, 'corp'), (1, 'hr');
             INSERT INTO sources (id, name, kind, plugin, created_at, label_mask) VALUES (1, 's', 'chat', 'jsonl', 1, 1);
             INSERT INTO containers (id, source_id, src_container_id, name) VALUES (1, 1, 'r', 'room');
             INSERT INTO items (source_id, container_id, src_item_id, sender_name, ts_ms, text, content_hash, ingested_at, label_mask)
             VALUES (1, 1, 'm1', 'kim', 1000, 'kept', x'00', 1, 2);",
        )
        .unwrap();
    }
    let store = Store::open(&path).unwrap();
    assert_eq!(one::<i64>(&store, "PRAGMA user_version"), 11);
    assert_eq!(store.source("s").unwrap().unwrap().restriction_mask, 1);
    assert_eq!(one::<i64>(&store, "SELECT restriction_mask FROM items"), 2);
    let tx = store.begin().unwrap();
    assert_eq!(
        tx.restriction_mask(&["hr".to_string(), "corp".to_string()])
            .unwrap(),
        3,
        "the names keep their bits"
    );
    assert_eq!(one::<String>(&store, "SELECT text FROM v_items"), "kept");
}

#[test]
fn an_archive_of_schema_6_keeps_its_runs_with_no_warnings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    {
        let conn = Connection::open(&path).unwrap();
        for schema in &MIGRATIONS[..6] {
            conn.execute_batch(schema).unwrap();
        }
        conn.execute_batch(
            "PRAGMA user_version = 6;
             INSERT INTO sources (id, name, kind, plugin, created_at) VALUES (1, 's', 'chat', 'jsonl', 1);
             INSERT INTO job_runs (stage, source_id, trigger, started_at, finished_at, status, items_in)
             VALUES ('ingest', 1, 'cli', 10, 11, 'ok', 4);",
        )
        .unwrap();
    }
    let store = Store::open(&path).unwrap();
    assert_eq!(one::<i64>(&store, "PRAGMA user_version"), 11);
    let last = store.last_runs().unwrap();
    assert_eq!(
        (last[0].source.as_deref(), last[0].items, last[0].warnings),
        (Some("s"), Some(4), 0)
    );
    let run = store.start_job(Stage::Index, None, "cli", 20).unwrap();
    assert_eq!(
        one::<i64>(
            &store,
            &format!("SELECT warnings FROM job_runs WHERE id = {run}")
        ),
        0,
        "a run that has not finished has none"
    );
}

#[test]
fn a_restricted_item_marks_its_container_for_chunking() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    let mut restricted = item("m1", 5_000, "text");
    tx.upsert_item(source, &restricted, 1, false).unwrap();
    tx.tx
        .execute("UPDATE containers SET dirty_from_ms = NULL", [])
        .unwrap();
    restricted.restriction_mask = tx.restriction_mask(&["corp".to_string()]).unwrap();
    assert_eq!(
        tx.upsert_item(source, &restricted, 2, false).unwrap(),
        Upsert::Restricted
    );
    tx.commit().unwrap();
    assert_eq!(
        one::<Option<i64>>(&store, "SELECT dirty_from_ms FROM containers"),
        Some(5_000),
        "chunks end where restrictions change"
    );
}

#[test]
fn restrictions_get_bits_and_are_only_added_unless_reset() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    let corp = tx.restriction_mask(&["corp".to_string()]).unwrap();
    let both = tx
        .restriction_mask(&["hr".to_string(), "corp".to_string()])
        .unwrap();
    assert_eq!(corp, 1);
    assert_eq!(both, 3);
    assert_eq!(tx.restriction_mask(&[]).unwrap(), 0);

    let mut restricted = item("m1", 1, "text");
    restricted.restriction_mask = corp;
    tx.upsert_item(source, &restricted, 1, false).unwrap();
    restricted.restriction_mask = both;
    assert_eq!(
        tx.upsert_item(source, &restricted, 2, false).unwrap(),
        Upsert::Restricted
    );
    restricted.restriction_mask = 0;
    assert_eq!(
        tx.upsert_item(source, &restricted, 3, false).unwrap(),
        Upsert::Unchanged,
        "restrictions are not removed"
    );
    tx.commit().unwrap();
    assert_eq!(one::<i64>(&store, "SELECT restriction_mask FROM items"), 3);

    let tx = store.begin().unwrap();
    assert_eq!(
        tx.upsert_item(source, &restricted, 4, true).unwrap(),
        Upsert::Restricted
    );
    tx.set_source_restrictions(source, corp, false).unwrap();
    tx.set_source_restrictions(source, 2, false).unwrap();
    tx.commit().unwrap();
    assert_eq!(one::<i64>(&store, "SELECT restriction_mask FROM items"), 0);
    assert_eq!(
        store.source("chat-main").unwrap().unwrap().restriction_mask,
        3
    );

    let tx = store.begin().unwrap();
    tx.set_source_restrictions(source, 2, true).unwrap();
    tx.commit().unwrap();
    assert_eq!(
        store.source("chat-main").unwrap().unwrap().restriction_mask,
        2
    );
}

#[test]
fn the_sixty_fourth_restriction_is_refused() {
    let store = Store::open_in_memory().unwrap();
    let tx = store.begin().unwrap();
    let names: Vec<String> = (0..63).map(|i| format!("l{i}")).collect();
    assert_eq!(tx.restriction_mask(&names).unwrap(), i64::MAX);
    assert!(matches!(
        tx.restriction_mask(&["one-more".to_string()]),
        Err(Error::TooManyRestrictions)
    ));
}

#[test]
fn cursor_meta_and_job_runs() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    tx.set_cursor(source, r#"{"line":3}"#).unwrap();
    tx.set_meta("tokenizer_version", "1").unwrap();
    tx.set_meta("tokenizer_version", "2").unwrap();
    tx.commit().unwrap();
    assert_eq!(
        store
            .source("chat-main")
            .unwrap()
            .unwrap()
            .cursor
            .as_deref(),
        Some(r#"{"line":3}"#)
    );
    assert_eq!(
        store.meta("tokenizer_version").unwrap().as_deref(),
        Some("2")
    );
    assert_eq!(store.meta("missing").unwrap(), None);

    let done = store
        .start_job(Stage::Ingest, Some(source), "cli", 100)
        .unwrap();
    let killed = store.start_job(Stage::Index, None, "cli", 110).unwrap();
    store
        .finish_job(done, JobStatus::Failed, 7, 0, Some("broken line"), 120)
        .unwrap();
    assert_eq!(store.fail_running_jobs(130, "interrupted").unwrap(), 1);
    let status = |id: i64| -> (String, Option<i64>, Option<String>) {
        store
            .conn
            .query_row(
                "SELECT status, items_in, error FROM job_runs WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
    };
    assert_eq!(
        status(done),
        ("failed".into(), Some(7), Some("broken line".into()))
    );
    assert_eq!(
        status(killed),
        ("failed".into(), None, Some("interrupted".into()))
    );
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
fn fts_rows_follow_write_and_reset() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &item("m1", 1, "주간회의"), 1, false)
        .unwrap();
    tx.upsert_item(source, &item("m2", 2, "회의록"), 1, false)
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(store.pending_fts(10, usize::MAX).unwrap().len(), 2);
    assert_eq!(store.pending_fts(1, usize::MAX).unwrap()[0].id, 1);

    let tx = store.begin().unwrap();
    tx.write_fts(1, Some(("", "주간 간회 회의")), 1).unwrap();
    tx.write_fts(2, Some(("", "회의 의록")), 1).unwrap();
    tx.commit().unwrap();
    assert!(store.pending_fts(10, usize::MAX).unwrap().is_empty());
    fn ids(store: &Store, expr: &str) -> Vec<i64> {
        let mut statement = store
            .conn
            .prepare("SELECT rowid FROM items_fts WHERE items_fts MATCH ?1 ORDER BY rowid")
            .unwrap();
        statement
            .query_map([expr], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }
    assert_eq!(ids(&store, r#""회의""#), [1, 2]);
    assert_eq!(ids(&store, r#""주간 간회 회의""#), [1]);
    assert_eq!(ids(&store, r#""의록""#), [2]);

    let tx = store.begin().unwrap();
    tx.write_fts(1, Some(("", "바뀐 내용")), 1).unwrap();
    tx.write_fts(2, None, 1).unwrap();
    tx.commit().unwrap();
    assert!(
        ids(&store, r#""회의""#).is_empty(),
        "rewriting replaces the row, None removes it"
    );
    assert_eq!(ids(&store, r#""바뀐""#), [1]);

    let tx = store.begin().unwrap();
    tx.reset_fts().unwrap();
    tx.commit().unwrap();
    assert!(ids(&store, r#""바뀐""#).is_empty());
    assert_eq!(store.pending_fts(10, usize::MAX).unwrap().len(), 2);
}

#[test]
fn an_item_that_moves_marks_both_containers() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &item("m1", 4_000, "text"), 1, false)
        .unwrap();
    tx.tx
        .execute("UPDATE containers SET dirty_from_ms = NULL", [])
        .unwrap();
    let mut moved = item("m1", 6_000, "text edited");
    moved.container_id = "room-2".to_string();
    moved.container_name = None;
    assert_eq!(
        tx.upsert_item(source, &moved, 2, false).unwrap(),
        Upsert::Updated
    );
    tx.commit().unwrap();
    let dirty: Vec<(String, Option<String>, i64, i64)> = store
        .conn
        .prepare(
            "SELECT src_container_id, name, dirty_from_ms, last_ts_ms FROM containers ORDER BY id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(
        dirty,
        [
            (
                "room-1".to_string(),
                Some("가족방".to_string()),
                4_000,
                4_000
            ),
            ("room-2".to_string(), None, 6_000, 6_000),
        ]
    );
    assert_eq!(
        one::<String>(
            &store,
            "SELECT c.src_container_id FROM items i JOIN containers c ON c.id = i.container_id"
        ),
        "room-2"
    );
}

#[test]
fn a_container_keeps_its_name_when_an_item_omits_it() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &item("m1", 1, "a"), 1, false)
        .unwrap();
    let mut unnamed = item("m2", 2, "b");
    unnamed.container_name = None;
    tx.upsert_item(source, &unnamed, 1, false).unwrap();
    let mut renamed = item("m3", 3, "c");
    renamed.container_name = Some("새 이름".to_string());
    tx.upsert_item(source, &renamed, 1, false).unwrap();
    tx.commit().unwrap();
    assert_eq!(
        one::<String>(&store, "SELECT name FROM containers"),
        "새 이름"
    );
    assert_eq!(one::<i64>(&store, "SELECT count(*) FROM containers"), 1);
}

#[test]
fn an_item_deleted_before_it_was_ever_indexed_loses_a_row_it_never_had() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &item("m1", 1, "회의"), 1, false)
        .unwrap();
    tx.delete_item(source, "m1", 2).unwrap();
    tx.write_fts(1, None, 1).unwrap();
    tx.commit().unwrap();
    assert!(store.pending_fts(10, usize::MAX).unwrap().is_empty());
    assert_eq!(
        one::<i64>(&store, "SELECT count(*) FROM items_fts_docsize"),
        0
    );
}

#[test]
fn a_second_transaction_cannot_start_while_one_is_open() {
    let (store, _) = store_with_source();
    let _open = store.begin().unwrap();
    assert!(store.begin().is_err());
}

#[test]
fn schedule_state_and_last_runs() {
    let (store, source) = store_with_source();
    assert_eq!(store.schedule_state("nightly").unwrap(), None);
    let state = ScheduleState {
        done_due_at: Some(5),
        last_attempt_at: None,
    };
    store.save_schedule_state("nightly", state).unwrap();
    let later = ScheduleState {
        done_due_at: Some(5),
        last_attempt_at: Some(9),
    };
    store.save_schedule_state("nightly", later).unwrap();
    assert_eq!(store.schedule_state("nightly").unwrap(), Some(later));

    let first = store
        .start_job(Stage::Ingest, Some(source), "schedule", 10)
        .unwrap();
    store
        .finish_job(first, JobStatus::Failed, 1, 3, Some("broken"), 11)
        .unwrap();
    let second = store
        .start_job(Stage::Ingest, Some(source), "cli", 20)
        .unwrap();
    store
        .finish_job(second, JobStatus::Ok, 4, 2, None, 21)
        .unwrap();
    let index = store.start_job(Stage::Index, None, "cli", 30).unwrap();
    store
        .finish_job(index, JobStatus::Cancelled, 0, 0, None, 31)
        .unwrap();
    store.start_job(Stage::Index, None, "cli", 40).unwrap();
    let last = store.last_runs().unwrap();
    assert_eq!(last.len(), 2, "{last:?}");
    assert_eq!(
        (
            last[1].stage.as_str(),
            last[1].source.as_deref(),
            last[1].status.as_str(),
            last[1].items,
            last[1].warnings
        ),
        ("ingest", Some("chat-main"), "ok", Some(4), 2)
    );
    assert_eq!(
        (
            last[0].stage.as_str(),
            last[0].status.as_str(),
            last[0].finished_at,
            last[0].warnings
        ),
        ("index", "cancelled", 31, 0)
    );
}

fn in_thread(id: &str, ts_ms: i64, container: &str, aliases: &[&str]) -> NewItem {
    NewItem {
        container_id: container.to_string(),
        container_aliases: aliases.iter().map(|alias| alias.to_string()).collect(),
        container_name: None,
        ..item(id, ts_ms, id)
    }
}

/// The containers in the order they were stored, each with the ids of its items.
fn threads(store: &Store) -> Vec<(String, Vec<String>)> {
    let mut containers = store
        .conn
        .prepare("SELECT id, source_id || ':' || src_container_id FROM containers ORDER BY id")
        .unwrap();
    let mut items = store
        .conn
        .prepare("SELECT src_item_id FROM items WHERE container_id = ?1 ORDER BY src_item_id")
        .unwrap();
    let found: Vec<(i64, String)> = containers
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    found
        .into_iter()
        .map(|(id, name)| {
            let held = items
                .query_map([id], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            (name, held)
        })
        .collect()
}

fn thread(name: &str, items: &[&str]) -> (String, Vec<String>) {
    (
        name.to_string(),
        items.iter().map(|id| id.to_string()).collect(),
    )
}

#[test]
fn containers_that_share_an_alias_become_the_one_stored_first() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &in_thread("a", 1_000, "a", &[]), 1, false)
        .unwrap();
    tx.upsert_item(source, &in_thread("c", 3_000, "b", &["c"]), 1, false)
        .unwrap();
    tx.tx
        .execute_batch(
            "UPDATE containers SET dirty_from_ms = NULL;
             INSERT INTO chunks (container_id, ts_start, ts_end, text_hash, chunker_version)
             SELECT containers.id, ts_ms, ts_ms, x'00', 1 FROM containers JOIN items ON container_id = containers.id;",
        )
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(
        threads(&store),
        [thread("1:a", &["a"]), thread("1:b", &["c"])]
    );

    // The mail between them names both.
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &in_thread("b", 2_000, "a", &["b"]), 1, false)
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(threads(&store), [thread("1:a", &["a", "b", "c"])]);
    assert_eq!(
        one::<Option<i64>>(&store, "SELECT dirty_from_ms FROM containers"),
        Some(i64::MIN),
        "the whole container is chunked again"
    );
    assert_eq!(
        one::<Option<i64>>(&store, "SELECT last_ts_ms FROM containers"),
        Some(3_000)
    );
    assert_eq!(
        one::<i64>(&store, "SELECT ts_start FROM chunks"),
        1_000,
        "the chunks of the container that went are gone"
    );

    // The id of the container that went, and an alias, name the one that stayed.
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &in_thread("d", 4_000, "b", &[]), 1, false)
        .unwrap();
    tx.upsert_item(source, &in_thread("e", 5_000, "c", &["f"]), 1, false)
        .unwrap();
    tx.upsert_item(source, &in_thread("g", 6_000, "f", &[]), 1, false)
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(
        threads(&store),
        [thread("1:a", &["a", "b", "c", "d", "e", "g"])]
    );
}

#[test]
fn a_chain_of_parents_becomes_one_container_in_every_order_of_arrival() {
    // Each mail names its parent alone, as a reply with `In-Reply-To` and no `References` does.
    let chain = [
        ("a", "a", vec![]),
        ("b", "a", vec!["b"]),
        ("c", "b", vec!["c"]),
        ("d", "c", vec!["d"]),
    ];
    let mut orders = vec![vec![]];
    for _ in 0..chain.len() {
        orders = orders
            .into_iter()
            .flat_map(|order: Vec<usize>| {
                (0..chain.len())
                    .filter(|next| !order.contains(next))
                    .map(|next| [order.clone(), vec![next]].concat())
                    .collect::<Vec<_>>()
            })
            .collect();
    }
    assert_eq!(orders.len(), 24);
    for order in orders {
        let (store, source) = store_with_source();
        let tx = store.begin().unwrap();
        for at in &order {
            let (id, container, aliases) = &chain[*at];
            tx.upsert_item(source, &in_thread(id, 1_000, container, aliases), 1, false)
                .unwrap();
        }
        tx.commit().unwrap();
        let found = threads(&store);
        assert_eq!(found.len(), 1, "{order:?}: {found:?}");
        assert_eq!(found[0].1, ["a", "b", "c", "d"], "{order:?}");
    }
}

#[test]
fn an_alias_names_a_container_of_its_source_alone_and_stated_again_changes_nothing() {
    let (store, source) = store_with_source();
    let other = store.create_source("other", "chat", "jsonl", 1).unwrap();
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &in_thread("a", 1_000, "a", &["x"]), 1, false)
        .unwrap();
    tx.upsert_item(other.id, &in_thread("b", 1_000, "b", &["x", "a"]), 1, false)
        .unwrap();
    tx.tx
        .execute("UPDATE containers SET dirty_from_ms = NULL", [])
        .unwrap();
    assert_eq!(
        tx.upsert_item(
            source,
            &in_thread("a", 1_000, "a", &["x", "a", "x"]),
            1,
            false
        )
        .unwrap(),
        Upsert::Unchanged
    );
    tx.commit().unwrap();
    assert_eq!(
        threads(&store),
        [thread("1:a", &["a"]), thread("2:b", &["b"])]
    );
    assert_eq!(
        one::<i64>(
            &store,
            "SELECT count(*) FROM containers WHERE dirty_from_ms IS NOT NULL"
        ),
        0
    );
    assert_eq!(
        one::<String>(
            &store,
            "SELECT group_concat(source_id || ':' || key, ' ') FROM container_keys"
        ),
        "1:x 2:a 2:x"
    );
}

#[test]
fn a_container_keeps_its_name_through_a_merge_until_an_item_states_another() {
    let (store, source) = store_with_source();
    let named = |id: &str, container: &str, aliases: &[&str], name: Option<&str>| NewItem {
        container_name: name.map(str::to_string),
        ..in_thread(id, 1_000, container, aliases)
    };
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &named("a", "a", &[], Some("주간 보고")), 1, false)
        .unwrap();
    tx.upsert_item(source, &named("b", "b", &[], Some("다른 제목")), 1, false)
        .unwrap();
    tx.upsert_item(source, &named("c", "b", &["a"], None), 1, false)
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(
        one::<String>(&store, "SELECT name FROM containers"),
        "주간 보고"
    );
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &named("d", "b", &[], Some("새 제목")), 1, false)
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(
        one::<String>(&store, "SELECT name FROM containers"),
        "새 제목"
    );
}

#[test]
fn add_aliases_merges_the_container_of_a_stored_item() {
    let (store, source) = store_with_source();
    let tx = store.begin().unwrap();
    tx.upsert_item(source, &in_thread("a", 1_000, "a", &[]), 1, false)
        .unwrap();
    tx.upsert_item(source, &in_thread("b", 2_000, "b", &[]), 1, false)
        .unwrap();
    tx.add_aliases(source, "gone", &["a".to_string(), "b".to_string()])
        .unwrap();
    tx.add_aliases(source, "b", &[]).unwrap();
    tx.commit().unwrap();
    assert_eq!(threads(&store).len(), 2);
    let tx = store.begin().unwrap();
    tx.add_aliases(source, "b", &["a".to_string(), "c".to_string()])
        .unwrap();
    tx.upsert_item(source, &in_thread("d", 3_000, "c", &[]), 1, false)
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(threads(&store), [thread("1:a", &["a", "b", "d"])]);
}
