use super::*;
use crate::store::tests::{item, one, store_with_source};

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
