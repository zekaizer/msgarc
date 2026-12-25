use rusqlite::Connection;

use super::*;
use crate::store::tests::{attachment, item, mail, one, owned, store_with_source};
use crate::store::{MIGRATIONS, Store, Upsert};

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
    assert_eq!(one::<i64>(&store, "PRAGMA user_version"), 12);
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

fn referenced(name: &str) -> msgarc_protocol::Attachment {
    msgarc_protocol::Attachment {
        size: Some(500),
        stored: Some(msgarc_protocol::Stored::Referenced),
        reference: Some(format!("files/{name}")),
        ..attachment(name)
    }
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
