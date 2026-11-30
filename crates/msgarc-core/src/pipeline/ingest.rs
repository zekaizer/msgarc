//! The ingest stage: one run of one source's plugin into `items` (`docs/design/plugins.md`).

use super::{Job, Progress};
use crate::clock::Clock;
use crate::config::is_label_name;
use crate::plugin::{Describe, Item, Plugin, PluginError, Record, Value};
use crate::store::{JobStatus, NewItem, SourceRow, Stage, Store, Tx, Upsert};
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IngestOptions {
    /// Ignore the stored cursor for this run.
    pub full: bool,
    /// Replace the labels that plugins attached with what this run declares, instead of only adding.
    pub reset_labels: bool,
}

/// How a run ended. A plugin failure is a result, not an error: it is recorded and other sources go on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestReport {
    /// Item records that were committed.
    pub items: i64,
    /// Set when the run failed. Everything received after the last commit was discarded.
    pub error: Option<String>,
}

/// Runs the plugin of the source `name` once and records the run in `job_runs`.
pub fn ingest_source(
    store: &Store,
    clock: &dyn Clock,
    name: &str,
    plugin: &dyn Plugin,
    options: IngestOptions,
    job: &Job<'_>,
) -> Result<IngestReport> {
    let known = store.source(name)?;
    let id = store.start_job(
        Stage::Ingest,
        known.as_ref().map(|source| source.id),
        job.trigger,
        clock.now_ms(),
    )?;
    let mut committed = 0;
    let outcome = run(
        store,
        clock,
        name,
        known,
        plugin,
        options,
        (id, job),
        &mut committed,
    );
    let status = match &outcome {
        Ok(()) => JobStatus::Ok,
        Err(Error::Cancelled) => JobStatus::Cancelled,
        Err(_) => JobStatus::Failed,
    };
    let error = outcome.err().map(|error| error.to_string());
    store.finish_job(id, status, committed, error.as_deref(), clock.now_ms())?;
    Ok(IngestReport {
        items: committed,
        error,
    })
}

fn invalid(reason: String) -> Error {
    Error::Plugin(PluginError::Invalid(reason))
}

#[allow(clippy::too_many_arguments)]
fn run(
    store: &Store,
    clock: &dyn Clock,
    name: &str,
    known: Option<SourceRow>,
    plugin: &dyn Plugin,
    options: IngestOptions,
    (id, job): (i64, &Job<'_>),
    committed: &mut i64,
) -> Result<()> {
    job.check()?;
    let describe = plugin.describe()?;
    check_describe(&describe)?;
    let source = match known {
        Some(source) if source.plugin == describe.name && source.kind == describe.kind => source,
        Some(source) => {
            return Err(invalid(format!(
                "the source was created with plugin {:?} of kind {:?}, and now answers as {:?} of kind {:?}",
                source.plugin, source.kind, describe.name, describe.kind
            )));
        }
        None => {
            let source =
                store.create_source(name, &describe.kind, &describe.name, clock.now_ms())?;
            store.set_job_source(id, source.id)?;
            source
        }
    };

    let tx = store.begin()?;
    tx.set_source_labels(
        source.id,
        tx.label_mask(&describe.labels)?,
        options.reset_labels,
    )?;
    tx.commit()?;

    let cursor: Option<Value> = match &source.cursor {
        Some(stored) if !options.full => Some(
            serde_json::from_str(stored)
                .map_err(|e| invalid(format!("the stored cursor is not JSON: {e}")))?,
        ),
        _ => None,
    };

    // One transaction spans the records between two commit points; dropping it discards them.
    let mut tx = Some(store.begin()?);
    let mut pending = 0;
    let mut received = 0;
    plugin.fetch(cursor.as_ref(), &mut |record| {
        job.check()?;
        let open = tx.as_ref().expect("a transaction is open between records");
        match record {
            Record::Item(item) => {
                let item = new_item(open, *item)?;
                let stored =
                    open.upsert_item(source.id, &item, clock.now_ms(), options.reset_labels)?;
                // An item the user removed is not stored again, so it is not counted (ADR 0009).
                if stored != Upsert::Removed {
                    pending += 1;
                    received += 1;
                    (job.progress)(Progress::Ingest {
                        source: name.to_string(),
                        items: received,
                    });
                }
            }
            Record::Delete { id } => {
                open.delete_item(source.id, &id, clock.now_ms())?;
            }
            Record::Cursor { value } => {
                open.set_cursor(source.id, &value.to_string())?;
                tx.take().expect("checked above").commit()?;
                *committed += pending;
                pending = 0;
                tx = Some(store.begin()?);
            }
            // The plugin runner consumes these.
            Record::Log { .. } | Record::Done => {}
        }
        Ok(())
    })?;
    tx.take()
        .expect("a transaction is open after the last record")
        .commit()?;
    *committed += pending;
    Ok(())
}

/// The longest `ref` of an attachment (`PROTOCOL.md`).
const MAX_REF_CHARS: usize = 2_000;

fn check_describe(describe: &Describe) -> Result<()> {
    if describe.name.is_empty() || describe.kind.is_empty() {
        return Err(Error::Plugin(PluginError::Describe(
            "name and kind must not be empty".to_string(),
        )));
    }
    match describe.labels.iter().find(|label| !is_label_name(label)) {
        Some(label) => Err(Error::Plugin(PluginError::Describe(format!(
            "{label:?} is not a label name (at most 32 lowercase letters, digits, - and _)"
        )))),
        None => Ok(()),
    }
}

/// Checks an item record and converts it to what the store takes. Error texts name the item, not its content.
fn new_item(tx: &Tx<'_>, item: Item) -> Result<NewItem> {
    if item.id.is_empty() {
        return Err(invalid("an item has an empty id".to_string()));
    }
    if item.container.id.is_empty() {
        return Err(invalid(format!(
            "item {:?}: container.id is empty",
            item.id
        )));
    }
    let ts: jiff::Timestamp = item.ts.parse().map_err(|_| {
        invalid(format!(
            "item {:?}: ts is not an RFC 3339 time with an offset",
            item.id
        ))
    })?;
    // The queries sort an item without `seq` as this value; a real one would tie with it.
    if item.seq == Some(i64::MIN) {
        return Err(invalid(format!(
            "item {:?}: seq must be greater than {}",
            item.id,
            i64::MIN
        )));
    }
    if let Some(label) = item.labels.iter().find(|label| !is_label_name(label)) {
        return Err(invalid(format!(
            "item {:?}: {label:?} is not a label name (at most 32 lowercase letters, digits, - and _)",
            item.id
        )));
    }
    if item
        .recipients
        .iter()
        .any(|recipient| recipient.name.is_none() && recipient.address.is_none())
    {
        return Err(invalid(format!(
            "item {:?}: a recipient needs a name or an address",
            item.id
        )));
    }
    let mut attachments = item.attachments;
    for attachment in &mut attachments {
        let Some(stored) = attachment.stored else {
            // Without an original there is nothing to read back or to compare.
            attachment.reference = None;
            attachment.hash = None;
            continue;
        };
        if !attachment.reference.as_deref().is_some_and(|reference| {
            !reference.is_empty() && reference.chars().count() <= MAX_REF_CHARS
        }) {
            return Err(invalid(format!(
                "item {:?}: a stored attachment needs a ref of 1 to {MAX_REF_CHARS} characters",
                item.id
            )));
        }
        let hash_needed = stored == msgarc_protocol::Stored::Owned;
        if attachment.hash.is_none() && hash_needed
            || attachment
                .hash
                .as_deref()
                .is_some_and(|hash| !msgarc_protocol::is_hash(hash))
        {
            return Err(invalid(format!(
                "item {:?}: the hash of an attachment is 64 lowercase hex digits, and an owned one needs it",
                item.id
            )));
        }
    }
    Ok(NewItem {
        label_mask: tx.label_mask(&item.labels)?,
        attachments,
        extra: item.extra.as_ref().map(|extra| extra.to_string()),
        recipients: item.recipients,
        folder: item.folder,
        src_item_id: item.id,
        container_id: item.container.id,
        container_name: item.container.name,
        sender_id: item.sender.id,
        sender_name: item.sender.name,
        ts_ms: ts.as_millisecond(),
        seq: item.seq,
        title: item.title,
        text: item.text,
        reply_to: item.reply_to,
    })
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use serde_json::json;

    use super::*;
    use crate::Error;
    use crate::pipeline::Job;
    use crate::plugin::{Describe, PluginError, Record, Value};

    struct FixedClock(i64);

    impl Clock for FixedClock {
        fn now_ms(&self) -> i64 {
            self.0
        }
    }

    /// A plugin that replays records. `fail` makes it end like a process that exits with code 3.
    struct Fake {
        describe: Describe,
        records: Vec<Value>,
        fail: bool,
        cursors_seen: RefCell<Vec<Option<Value>>>,
    }

    impl Fake {
        fn new(records: Vec<Value>) -> Fake {
            Fake {
                describe: serde_json::from_value(
                    json!({"protocol": 1, "name": "fake", "kind": "chat"}),
                )
                .unwrap(),
                records,
                fail: false,
                cursors_seen: RefCell::new(Vec::new()),
            }
        }

        fn failing(records: Vec<Value>) -> Fake {
            Fake {
                fail: true,
                ..Fake::new(records)
            }
        }

        fn labels(mut self, labels: &[&str]) -> Fake {
            self.describe.labels = labels.iter().map(|l| l.to_string()).collect();
            self
        }
    }

    impl Plugin for Fake {
        fn describe(&self) -> Result<Describe> {
            Ok(self.describe.clone())
        }

        fn fetch(
            &self,
            cursor: Option<&Value>,
            sink: &mut dyn FnMut(Record) -> Result<()>,
        ) -> Result<()> {
            self.cursors_seen.borrow_mut().push(cursor.cloned());
            for record in &self.records {
                sink(
                    serde_json::from_value(record.clone()).expect("test records are well-formed"),
                )?;
            }
            if self.fail {
                Err(Error::Plugin(PluginError::Exit(Some(3))))
            } else {
                Ok(())
            }
        }

        fn attachment(
            &self,
            _reference: &str,
            _sink: &mut dyn FnMut(&[u8]) -> Result<()>,
        ) -> Result<Option<(crate::plugin::Missing, String)>> {
            unreachable!("ingest asks for no original")
        }

        fn discard(&self, _hashes: &[String]) -> Result<u64> {
            unreachable!("ingest discards through the queue")
        }
    }

    fn item(id: &str, text: &str) -> Value {
        json!({"type": "item", "id": id, "container": {"id": "r1", "name": "가족방"},
               "sender": {"id": "u1", "name": "홍길동"}, "ts": "2026-11-27T19:35:00+09:00", "text": text})
    }

    fn cursor(value: i64) -> Value {
        json!({"type": "cursor", "value": {"line": value}})
    }

    fn ingest(store: &Store, plugin: &Fake) -> IngestReport {
        ingest_source(
            store,
            &FixedClock(1_000),
            "chat-main",
            plugin,
            IngestOptions::default(),
            &Job::cli(),
        )
        .unwrap()
    }

    fn count(store: &Store, sql: &str) -> i64 {
        store.conn().query_row(sql, [], |row| row.get(0)).unwrap()
    }

    fn texts(store: &Store) -> Vec<String> {
        let mut statement = store
            .conn()
            .prepare("SELECT text FROM items WHERE deleted_at IS NULL ORDER BY id")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    fn last_job(store: &Store) -> (String, Option<i64>, Option<i64>, Option<String>) {
        store
            .conn()
            .query_row(
                "SELECT status, source_id, items_in, error FROM job_runs ORDER BY id DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap()
    }

    #[test]
    fn r1_new_items_are_added_and_r2_known_items_are_not_stored_twice() {
        let store = Store::open_in_memory().unwrap();
        let first = Fake::new(vec![
            item("1", "하나"),
            item("2", "둘"),
            item("3", "셋"),
            cursor(3),
        ]);
        assert_eq!(
            ingest(&store, &first),
            IngestReport {
                items: 3,
                error: None
            }
        );
        assert_eq!(count(&store, "SELECT count(*) FROM items"), 3);

        let second = Fake::new(vec![item("4", "넷"), item("5", "다섯"), cursor(5)]);
        ingest(&store, &second);
        assert_eq!(
            count(&store, "SELECT count(*) FROM items"),
            5,
            "exactly the two new items are added"
        );
        assert_eq!(
            second.cursors_seen.borrow()[0],
            Some(json!({"line": 3})),
            "the stored cursor is handed back"
        );

        let everything = Fake::new(vec![
            item("1", "하나"),
            item("2", "둘"),
            item("3", "셋"),
            item("4", "넷"),
            item("5", "다섯"),
        ]);
        ingest(&store, &everything);
        ingest(&store, &everything);
        assert_eq!(
            count(&store, "SELECT count(*) FROM items"),
            5,
            "re-ingesting the same input changes nothing"
        );
        assert_eq!(texts(&store), ["하나", "둘", "셋", "넷", "다섯"]);
    }

    #[test]
    fn r3_kind_container_sender_time_and_body_are_preserved() {
        let store = Store::open_in_memory().unwrap();
        ingest(
            &store,
            &Fake::new(vec![item("r1:8812", "주간회의 자료 공유합니다")]),
        );
        let row: (String, String, String, String, i64, String) = store
            .conn()
            .query_row(
                "SELECT s.kind, c.src_container_id, c.name, i.sender_name, i.ts_ms, i.text
                 FROM items i JOIN sources s ON s.id = i.source_id JOIN containers c ON c.id = i.container_id",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .unwrap();
        assert_eq!(
            row,
            (
                "chat".into(),
                "r1".into(),
                "가족방".into(),
                "홍길동".into(),
                1_795_775_700_000,
                "주간회의 자료 공유합니다".into()
            )
        );
        assert_eq!(count(&store, "SELECT ingested_at FROM items"), 1_000);
    }

    #[test]
    fn an_attachment_with_an_original_needs_its_ref_and_hash() {
        let hash = "0f".repeat(32);
        let with = |attachment: Value| {
            let mut mail = item("m1", "본문");
            mail["attachments"] = json!([attachment]);
            mail
        };
        for (attachment, problem) in [
            (json!({"name": "a", "stored": "owned", "hash": hash}), "ref"),
            (
                json!({"name": "a", "stored": "referenced", "ref": ""}),
                "ref",
            ),
            (
                json!({"name": "a", "stored": "referenced", "ref": "x".repeat(2001)}),
                "ref",
            ),
            (json!({"name": "a", "stored": "owned", "ref": "r"}), "hash"),
            (
                json!({"name": "a", "stored": "owned", "ref": "r", "hash": "0F".repeat(32)}),
                "hash",
            ),
            (
                json!({"name": "a", "stored": "referenced", "ref": "r", "hash": "abc"}),
                "hash",
            ),
        ] {
            let store = Store::open_in_memory().unwrap();
            let report = ingest(&store, &Fake::new(vec![with(attachment.clone())]));
            let error = report.error.unwrap_or_default();
            assert!(
                error.contains("\"m1\"") && error.contains(problem),
                "{attachment}: {error}"
            );
            assert_eq!(count(&store, "SELECT count(*) FROM items"), 0);
        }

        let store = Store::open_in_memory().unwrap();
        let report = ingest(
            &store,
            &Fake::new(vec![with(
                json!({"name": "a", "stored": "referenced", "ref": "r", "hash": hash}),
            )]),
        );
        assert_eq!(report.error, None);
        assert_eq!(
            count(
                &store,
                "SELECT count(*) FROM item_attachments WHERE stored = 'referenced' AND ref = 'r' AND hash IS NOT NULL"
            ),
            1
        );
    }

    #[test]
    fn an_attachment_without_an_original_keeps_no_ref() {
        let store = Store::open_in_memory().unwrap();
        let mut mail = item("m1", "본문");
        mail["attachments"] = json!([{"name": "a", "ref": "r", "hash": "not a hash"}]);
        assert_eq!(ingest(&store, &Fake::new(vec![mail])).error, None);
        assert_eq!(
            count(
                &store,
                "SELECT count(*) FROM item_attachments WHERE stored IS NULL AND ref IS NULL AND hash IS NULL"
            ),
            1
        );
    }

    #[test]
    fn optional_item_fields_are_stored() {
        let store = Store::open_in_memory().unwrap();
        let mail = json!({"type": "item", "id": "m1", "container": {"id": "t1"}, "sender": {"name": "kim"},
            "ts": "2026-01-02T03:04:05.678Z", "seq": 7, "title": "주간 보고", "text": "본문", "reply_to": "m0",
            "attachments": [{"name": "a.pdf", "mime": "application/pdf", "size": 10}], "extra": {"to": ["lee"]},
            "recipients": [{"role": "to", "name": "Lee", "address": "lee@example.com"}], "folder": "INBOX"});
        ingest(&store, &Fake::new(vec![mail]));
        let row: (i64, i64, String, String, String, String, Option<String>) = store
            .conn()
            .query_row(
                "SELECT ts_ms, seq, title, reply_to,
                        (SELECT json_group_array(json_object('name', name, 'mime', mime, 'size', size)) FROM item_attachments),
                        extra, (SELECT name FROM containers) FROM items",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
            )
            .unwrap();
        assert_eq!(row.0, 1_767_323_045_678);
        assert_eq!(
            (row.1, row.2.as_str(), row.3.as_str()),
            (7, "주간 보고", "m0")
        );
        assert_eq!(
            serde_json::from_str::<Value>(&row.4).unwrap(),
            json!([{"name": "a.pdf", "mime": "application/pdf", "size": 10}])
        );
        assert_eq!(
            serde_json::from_str::<Value>(&row.5).unwrap(),
            json!({"to": ["lee"]})
        );
        assert_eq!(row.6, None);
        let (folder, recipient): (String, String) = store
            .conn()
            .query_row(
                "SELECT folder, (SELECT role || ' ' || name || ' ' || address FROM item_recipients) FROM items",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (folder.as_str(), recipient.as_str()),
            ("INBOX", "to Lee lee@example.com")
        );
    }

    #[test]
    fn r22_a_failure_discards_only_what_came_after_the_last_cursor() {
        let store = Store::open_in_memory().unwrap();
        let broken = Fake::failing(vec![item("1", "하나"), cursor(1), item("2", "둘")]);
        let report = ingest(&store, &broken);
        assert_eq!(report.items, 1);
        assert!(
            report.error.as_deref().unwrap().contains("code 3"),
            "{report:?}"
        );
        assert_eq!(texts(&store), ["하나"]);
        assert_eq!(
            store
                .source("chat-main")
                .unwrap()
                .unwrap()
                .cursor
                .as_deref(),
            Some(r#"{"line":1}"#)
        );
        let (status, source, items_in, error) = last_job(&store);
        assert_eq!(
            (status.as_str(), source, items_in),
            ("failed", Some(1), Some(1))
        );
        assert!(error.unwrap().contains("code 3"));

        let resumed = Fake::new(vec![item("2", "둘"), cursor(2)]);
        assert_eq!(
            ingest(&store, &resumed),
            IngestReport {
                items: 1,
                error: None
            }
        );
        assert_eq!(resumed.cursors_seen.borrow()[0], Some(json!({"line": 1})));
        assert_eq!(texts(&store), ["하나", "둘"]);
        assert_eq!(last_job(&store).0, "ok");
    }

    #[test]
    fn r22_a_failure_without_a_cursor_leaves_count_and_content_unchanged() {
        let store = Store::open_in_memory().unwrap();
        ingest(&store, &Fake::new(vec![item("1", "원래")]));
        let broken = Fake::failing(vec![
            item("1", "바뀜"),
            item("2", "새것"),
            json!({"type": "delete", "id": "1"}),
        ]);
        let report = ingest(&store, &broken);
        assert_eq!(report.items, 0);
        assert!(report.error.is_some());
        assert_eq!(texts(&store), ["원래"]);
        assert_eq!(count(&store, "SELECT count(*) FROM items"), 1);
        assert_eq!(
            count(
                &store,
                "SELECT count(*) FROM job_runs WHERE status = 'failed'"
            ),
            1
        );
    }

    #[test]
    fn items_after_the_last_cursor_are_committed_at_the_end_without_moving_the_cursor() {
        let store = Store::open_in_memory().unwrap();
        ingest(
            &store,
            &Fake::new(vec![item("1", "하나"), cursor(1), item("2", "꼬리")]),
        );
        assert_eq!(texts(&store), ["하나", "꼬리"]);
        assert_eq!(
            store
                .source("chat-main")
                .unwrap()
                .unwrap()
                .cursor
                .as_deref(),
            Some(r#"{"line":1}"#)
        );
        ingest(&store, &Fake::new(vec![item("2", "꼬리"), cursor(2)]));
        assert_eq!(
            count(&store, "SELECT count(*) FROM items"),
            2,
            "the tail arrives again and is not duplicated"
        );
    }

    #[test]
    fn a_full_run_sends_no_cursor_and_its_first_cursor_replaces_the_stored_one() {
        let store = Store::open_in_memory().unwrap();
        ingest(
            &store,
            &Fake::new(vec![item("1", "하나"), item("2", "둘"), cursor(2)]),
        );
        let again = Fake::new(vec![
            item("1", "하나"),
            cursor(1),
            item("2", "둘 수정"),
            cursor(2),
        ]);
        let full = IngestOptions {
            full: true,
            ..IngestOptions::default()
        };
        ingest_source(
            &store,
            &FixedClock(2_000),
            "chat-main",
            &again,
            full,
            &Job::cli(),
        )
        .unwrap();
        assert_eq!(again.cursors_seen.borrow()[0], None);
        assert_eq!(
            texts(&store),
            ["하나", "둘 수정"],
            "known items are skipped, changed ones updated"
        );
        assert_eq!(count(&store, "SELECT count(*) FROM items"), 2);

        let interrupted = Fake::failing(vec![item("1", "하나"), cursor(1), item("2", "둘 수정")]);
        ingest_source(
            &store,
            &FixedClock(3_000),
            "chat-main",
            &interrupted,
            full,
            &Job::cli(),
        )
        .unwrap();
        assert_eq!(
            store
                .source("chat-main")
                .unwrap()
                .unwrap()
                .cursor
                .as_deref(),
            Some(r#"{"line":1}"#)
        );
    }

    #[test]
    fn a_delete_record_hides_the_item_and_a_later_item_record_brings_it_back() {
        let store = Store::open_in_memory().unwrap();
        ingest(&store, &Fake::new(vec![item("1", "하나"), item("2", "둘")]));
        ingest(
            &store,
            &Fake::new(vec![
                json!({"type": "delete", "id": "1"}),
                json!({"type": "delete", "id": "none"}),
            ]),
        );
        assert_eq!(texts(&store), ["둘"]);
        assert_eq!(
            count(&store, "SELECT count(*) FROM items"),
            2,
            "the row is kept as a tombstone"
        );
        assert_eq!(
            count(
                &store,
                "SELECT deleted_at FROM items WHERE src_item_id = '1'"
            ),
            1_000
        );
        ingest(&store, &Fake::new(vec![item("1", "하나")]));
        assert_eq!(texts(&store), ["하나", "둘"]);
    }

    #[test]
    fn records_the_host_cannot_accept_fail_the_run() {
        let bad_records = [
            json!({"type": "item", "id": "x", "container": {"id": "r"}, "sender": {"name": "n"}, "ts": "yesterday", "text": ""}),
            json!({"type": "item", "id": "x", "container": {"id": "r"}, "sender": {"name": "n"}, "ts": "2026-11-27T19:35:00", "text": ""}),
            json!({"type": "item", "id": "", "container": {"id": "r"}, "sender": {"name": "n"}, "ts": "2026-11-27T19:35:00Z", "text": ""}),
            json!({"type": "item", "id": "x", "container": {"id": ""}, "sender": {"name": "n"}, "ts": "2026-11-27T19:35:00Z", "text": ""}),
            json!({"type": "item", "id": "x", "container": {"id": "r"}, "sender": {"name": "n"}, "ts": "2026-11-27T19:35:00Z", "text": "", "labels": ["Not Valid"]}),
            json!({"type": "item", "id": "x", "container": {"id": "r"}, "sender": {"name": "n"}, "ts": "2026-11-27T19:35:00Z", "text": "", "seq": i64::MIN}),
            json!({"type": "item", "id": "x", "container": {"id": "r"}, "sender": {"name": "n"}, "ts": "2026-11-27T19:35:00Z", "text": "", "recipients": [{"role": "to"}]}),
        ];
        for bad in bad_records {
            let store = Store::open_in_memory().unwrap();
            let report = ingest(
                &store,
                &Fake::new(vec![
                    item("1", "하나"),
                    cursor(1),
                    item("2", "둘"),
                    bad.clone(),
                ]),
            );
            assert!(report.error.is_some(), "{bad}");
            if bad["recipients"][0]["role"] == "to" {
                assert!(
                    report
                        .error
                        .as_ref()
                        .unwrap()
                        .contains("a recipient needs a name or an address"),
                    "{:?}",
                    report.error
                );
            }
            assert_eq!(texts(&store), ["하나"], "{bad}");
            assert_eq!(last_job(&store).0, "failed");
        }
    }

    #[test]
    fn an_empty_text_is_accepted() {
        let store = Store::open_in_memory().unwrap();
        assert_eq!(ingest(&store, &Fake::new(vec![item("1", "")])).error, None);
        assert_eq!(texts(&store), [""]);
    }

    #[test]
    fn a_source_keeps_the_plugin_and_kind_it_was_created_with() {
        let store = Store::open_in_memory().unwrap();
        ingest(&store, &Fake::new(vec![item("1", "하나"), cursor(1)]));
        for (name, kind) in [("other", "chat"), ("fake", "email")] {
            let mut imposter = Fake::new(vec![item("2", "둘"), cursor(9)]);
            imposter.describe.name = name.to_string();
            imposter.describe.kind = kind.to_string();
            let report = ingest(&store, &imposter);
            assert!(report.error.is_some(), "{name} {kind}");
            assert!(
                imposter.cursors_seen.borrow().is_empty(),
                "fetch is not called"
            );
        }
        assert_eq!(texts(&store), ["하나"]);
        assert_eq!(
            store
                .source("chat-main")
                .unwrap()
                .unwrap()
                .cursor
                .as_deref(),
            Some(r#"{"line":1}"#)
        );
    }

    #[test]
    fn labels_of_the_source_and_of_items_are_stored_and_only_added() {
        let store = Store::open_in_memory().unwrap();
        let mut private = item("1", "하나");
        private["labels"] = json!(["hr"]);
        ingest(
            &store,
            &Fake::new(vec![private, item("2", "둘")]).labels(&["corp"]),
        );
        let corp = count(&store, "SELECT 1 << id FROM labels WHERE name = 'corp'");
        let hr = count(&store, "SELECT 1 << id FROM labels WHERE name = 'hr'");
        assert_eq!(store.source("chat-main").unwrap().unwrap().label_mask, corp);
        assert_eq!(
            count(
                &store,
                "SELECT label_mask FROM items WHERE src_item_id = '1'"
            ),
            hr
        );
        assert_eq!(
            count(
                &store,
                "SELECT label_mask FROM items WHERE src_item_id = '2'"
            ),
            0
        );

        let dropped = Fake::new(vec![item("1", "하나"), item("2", "둘")]);
        ingest(&store, &dropped);
        assert_eq!(
            store.source("chat-main").unwrap().unwrap().label_mask,
            corp,
            "a dropped declaration keeps the label"
        );
        assert_eq!(
            count(
                &store,
                "SELECT label_mask FROM items WHERE src_item_id = '1'"
            ),
            hr
        );

        let reset = IngestOptions {
            reset_labels: true,
            ..IngestOptions::default()
        };
        ingest_source(
            &store,
            &FixedClock(1),
            "chat-main",
            &dropped,
            reset,
            &Job::cli(),
        )
        .unwrap();
        assert_eq!(store.source("chat-main").unwrap().unwrap().label_mask, 0);
        assert_eq!(
            count(
                &store,
                "SELECT label_mask FROM items WHERE src_item_id = '1'"
            ),
            0
        );
    }

    #[test]
    fn a_bad_describe_is_recorded_as_a_failed_run() {
        let store = Store::open_in_memory().unwrap();
        for (field, value) in [
            ("name", json!("")),
            ("kind", json!("")),
            ("labels", json!(["BAD"])),
            ("labels", json!(["a".repeat(33)])),
        ] {
            let mut plugin = Fake::new(vec![item("1", "하나")]);
            let mut describe = serde_json::to_value(&plugin.describe).unwrap();
            describe[field] = value;
            plugin.describe = serde_json::from_value(describe).unwrap();
            assert!(ingest(&store, &plugin).error.is_some(), "{field}");
        }
        assert_eq!(count(&store, "SELECT count(*) FROM items"), 0);
        assert_eq!(
            count(&store, "SELECT count(*) FROM sources"),
            0,
            "no source row is created"
        );
        assert_eq!(
            count(
                &store,
                "SELECT count(*) FROM job_runs WHERE status = 'failed' AND source_id IS NULL"
            ),
            4
        );
    }

    #[test]
    fn a_stored_cursor_that_is_not_json_fails_the_run_without_calling_fetch() {
        let store = Store::open_in_memory().unwrap();
        ingest(&store, &Fake::new(vec![item("1", "하나"), cursor(1)]));
        let source = store.source("chat-main").unwrap().unwrap().id;
        let tx = store.begin().unwrap();
        tx.set_cursor(source, "{broken").unwrap();
        tx.commit().unwrap();

        let plugin = Fake::new(vec![item("2", "둘")]);
        let report = ingest(&store, &plugin);
        assert!(
            report.error.as_deref().unwrap().contains("stored cursor"),
            "{report:?}"
        );
        assert!(plugin.cursors_seen.borrow().is_empty());
        assert_eq!(texts(&store), ["하나"]);

        let full = IngestOptions {
            full: true,
            ..IngestOptions::default()
        };
        ingest_source(
            &store,
            &FixedClock(2),
            "chat-main",
            &plugin,
            full,
            &Job::cli(),
        )
        .unwrap();
        assert_eq!(texts(&store), ["하나", "둘"], "--full is the way out");
    }

    #[test]
    fn the_sixty_fourth_label_fails_the_run_and_keeps_what_was_committed() {
        let store = Store::open_in_memory().unwrap();
        let mut records = Vec::new();
        for i in 0..63 {
            let mut labeled = item(&format!("{i}"), "라벨");
            labeled["labels"] = json!([format!("l{i}")]);
            records.push(labeled);
        }
        records.push(cursor(63));
        let mut one_more = item("63", "넘침");
        one_more["labels"] = json!(["l63"]);
        records.push(one_more);
        let report = ingest(&store, &Fake::new(records));
        assert!(
            report.error.as_deref().unwrap().contains("63 labels"),
            "{report:?}"
        );
        assert_eq!(report.items, 63);
        assert_eq!(count(&store, "SELECT count(*) FROM items"), 63);
        assert_eq!(count(&store, "SELECT count(*) FROM labels"), 63);
    }

    #[test]
    fn the_same_id_twice_in_one_run_keeps_the_last_version() {
        let store = Store::open_in_memory().unwrap();
        ingest(
            &store,
            &Fake::new(vec![item("1", "처음"), item("1", "나중")]),
        );
        assert_eq!(texts(&store), ["나중"]);
        assert_eq!(count(&store, "SELECT count(*) FROM items"), 1);
    }

    #[test]
    fn a_cursor_before_any_item_and_a_null_cursor_value_are_accepted() {
        let store = Store::open_in_memory().unwrap();
        let plugin = Fake::new(vec![
            json!({"type": "cursor", "value": null}),
            item("1", "하나"),
        ]);
        assert_eq!(ingest(&store, &plugin).error, None);
        assert_eq!(
            store
                .source("chat-main")
                .unwrap()
                .unwrap()
                .cursor
                .as_deref(),
            Some("null")
        );
        let again = Fake::new(vec![]);
        ingest(&store, &again);
        assert_eq!(again.cursors_seen.borrow()[0], Some(Value::Null));
    }

    #[test]
    fn a_successful_run_is_recorded() {
        let store = Store::open_in_memory().unwrap();
        ingest(
            &store,
            &Fake::new(vec![item("1", "하나"), cursor(1), item("2", "둘")]),
        );
        let (status, source, items_in, error) = last_job(&store);
        assert_eq!(
            (status.as_str(), source, items_in, error),
            ("ok", Some(1), Some(2), None)
        );
        let (stage, trigger, started, finished): (String, String, i64, i64) = store
            .conn()
            .query_row(
                "SELECT stage, trigger, started_at, finished_at FROM job_runs",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            (stage.as_str(), trigger.as_str(), started, finished),
            ("ingest", "cli", 1_000, 1_000)
        );
    }
}
