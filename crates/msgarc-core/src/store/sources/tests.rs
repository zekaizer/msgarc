use rusqlite::Connection;

use super::*;
use crate::store::tests::{item, one, store_with_source};
use crate::store::{MIGRATIONS, Upsert};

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
