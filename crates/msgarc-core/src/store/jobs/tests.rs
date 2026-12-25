use rusqlite::Connection;

use super::*;
use crate::store::MIGRATIONS;
use crate::store::tests::{one, store_with_source};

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
