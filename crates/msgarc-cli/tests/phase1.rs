//! Phase 1 end to end: the `msgarc` binary runs the real `msgarc-plugin-jsonl` process.
//!
//! Test names start with the requirement or the row of `docs/design/testing.md` they cover.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags};

/// A configuration folder, a data folder and an input folder of their own for one test.
struct World {
    dir: tempfile::TempDir,
}

fn literal(path: &Path) -> String {
    let text = path.to_str().expect("temporary paths are Unicode");
    assert!(
        !text.contains('\''),
        "a TOML literal string cannot hold a quote"
    );
    format!("'{text}'")
}

impl World {
    fn new() -> World {
        let world = World {
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(world.dir.path().join("config/msgarc")).unwrap();
        std::fs::create_dir_all(world.input()).unwrap();
        world.configure("", "");
        world
    }

    fn input(&self) -> PathBuf {
        self.dir.path().join("in")
    }

    fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    fn source(&self, name: &str, source_keys: &str, plugin_keys: &str) -> String {
        format!(
            "[[source]]\nname = '{name}'\nplugin = {}\n{source_keys}\n[source.config]\npath = {}\n{plugin_keys}\n",
            literal(Path::new(env!("CARGO_BIN_EXE_msgarc-plugin-jsonl"))),
            literal(&self.input()),
        )
    }

    /// One source named `chat-main` that reads the input folder. The arguments are extra TOML lines
    /// for the source table and for the plugin's own configuration.
    fn configure(&self, source_keys: &str, plugin_keys: &str) {
        self.configure_raw(&self.source("chat-main", source_keys, plugin_keys));
    }

    fn configure_raw(&self, sources: &str) {
        let text = format!(
            "[storage]\ndata_dir = {}\n\n{sources}",
            literal(&self.data())
        );
        std::fs::write(self.dir.path().join("config/msgarc/config.toml"), text).unwrap();
    }

    fn write(&self, file: &str, lines: &[String]) {
        std::fs::write(
            self.input().join(file),
            lines
                .iter()
                .map(|line| format!("{line}\n"))
                .collect::<String>(),
        )
        .unwrap();
    }

    fn append(&self, file: &str, lines: &[String]) {
        use std::io::Write;
        let mut handle = std::fs::OpenOptions::new()
            .append(true)
            .open(self.input().join(file))
            .unwrap();
        for line in lines {
            writeln!(handle, "{line}").unwrap();
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_msgarc"));
        let config_home = self.dir.path().join("config");
        // The configuration folder comes from one of these, depending on the platform.
        command
            .args(args)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("APPDATA", &config_home);
        command
    }

    fn msgarc(&self, args: &[&str]) -> Run {
        let output = self.command(args).output().unwrap();
        Run::from(output)
    }

    fn spawn(&self, args: &[&str]) -> Child {
        self.command(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn db(&self) -> Connection {
        let connection = Connection::open_with_flags(
            self.data().join("archive.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        connection.busy_timeout(Duration::from_secs(5)).unwrap();
        connection
    }

    fn count(&self, sql: &str) -> i64 {
        self.db().query_row(sql, [], |row| row.get(0)).unwrap()
    }

    fn items(&self) -> i64 {
        self.count("SELECT count(*) FROM items")
    }

    /// Every stored item as `id|text`, for comparing two archives.
    fn dump(&self) -> Vec<String> {
        let db = self.db();
        let mut statement = db
            .prepare(
                "SELECT i.src_item_id || '|' || i.text || '|' || i.ts_ms || '|' || i.sender_name || '|' || c.src_container_id
                 FROM items i JOIN containers c ON c.id = i.container_id WHERE i.deleted_at IS NULL ORDER BY i.src_item_id",
            )
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    }

    fn cursor(&self) -> Option<String> {
        self.db()
            .query_row(
                "SELECT cursor FROM sources WHERE name = 'chat-main'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// The status and error text of the most recent ingest run.
    fn last_ingest(&self) -> (String, String) {
        self.db()
            .query_row(
                "SELECT status, coalesce(error, '') FROM job_runs WHERE stage = 'ingest' ORDER BY id DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    }

    /// Waits until `sql` returns a value that `ready` accepts, while another process writes the archive.
    fn wait_for(&self, sql: &str, ready: impl Fn(i64) -> bool) -> i64 {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let path = self.data().join("archive.db");
            let value = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .and_then(|db| db.query_row(sql, [], |row| row.get::<_, i64>(0)));
            match value {
                Ok(value) if ready(value) => return value,
                _ if Instant::now() > deadline => panic!("timed out waiting for {sql}"),
                _ => std::thread::sleep(Duration::from_millis(1)),
            }
        }
    }
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl From<Output> for Run {
    fn from(output: Output) -> Run {
        Run {
            code: output.status.code(),
            stdout: String::from_utf8(output.stdout).expect("msgarc prints UTF-8"),
            stderr: String::from_utf8(output.stderr).expect("msgarc prints UTF-8"),
        }
    }
}

impl Run {
    #[track_caller]
    fn ok(self) -> Run {
        assert_eq!(
            self.code,
            Some(0),
            "stdout: {}\nstderr: {}",
            self.stdout,
            self.stderr
        );
        self
    }

    #[track_caller]
    fn failed(self) -> Run {
        assert_eq!(
            self.code,
            Some(1),
            "stdout: {}\nstderr: {}",
            self.stdout,
            self.stderr
        );
        self
    }
}

fn item(id: &str, text: &str) -> String {
    serde_json::json!({
        "type": "item", "id": id, "container": {"id": "r1", "name": "가족방"},
        "sender": {"id": "u1", "name": "홍길동"}, "ts": "2026-11-27T19:35:00+09:00", "text": text
    })
    .to_string()
}

fn numbered(range: std::ops::Range<usize>) -> Vec<String> {
    range
        .map(|i| item(&format!("m{i:05}"), &format!("메시지 번호{i}")))
        .collect()
}

#[test]
fn r1_r2_new_items_are_added_and_known_items_are_not_stored_twice() {
    let world = World::new();
    world.write("a.jsonl", &numbered(0..5));
    let run = world.msgarc(&["run"]).ok();
    assert!(
        run.stdout.contains("chat-main") && run.stdout.contains('5'),
        "{}",
        run.stdout
    );
    assert_eq!(world.items(), 5);

    world.append("a.jsonl", &numbered(5..8));
    world.write("b.jsonl", &numbered(8..12));
    world.msgarc(&["run"]).ok();
    assert_eq!(world.items(), 12, "exactly the seven new items are added");

    let before = world.dump();
    world.msgarc(&["run"]).ok();
    world.msgarc(&["run", "ingest", "--full"]).ok();
    assert_eq!(
        world.items(),
        12,
        "running again, with or without the cursor, stores nothing twice"
    );
    assert_eq!(world.dump(), before);
    assert_eq!(
        world.count("SELECT count(*) FROM job_runs WHERE status != 'ok'"),
        0
    );
}

#[test]
fn r3_the_five_fields_are_preserved() {
    let world = World::new();
    world.write("a.jsonl", &[item("r1:8812", "주간회의 자료 공유합니다")]);
    world.msgarc(&["run"]).ok();
    let row: (String, String, String, String, i64, String) = world
        .db()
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
}

#[test]
fn r4_a_korean_term_finds_particles_and_compounds() {
    let world = World::new();
    world.write(
        "a.jsonl",
        &[
            item("1", "내일 회의를 3시에 합시다"),
            item("2", "주간회의 자료 공유합니다"),
            item("3", "점심 뭐 먹지"),
        ],
    );
    world.msgarc(&["run"]).ok();
    let found = world.msgarc(&["search", "회의"]).ok().stdout;
    assert!(
        found.contains("내일 회의를 3시에 합시다") && found.contains("주간회의 자료 공유합니다"),
        "{found}"
    );
    assert!(!found.contains("점심"), "{found}");
    assert!(
        found.contains("가족방") && found.contains("홍길동"),
        "a hit shows its container and sender: {found}"
    );
    assert_eq!(found.lines().count(), 2);

    assert_eq!(
        world
            .msgarc(&["search", "주간회의", "--limit", "5"])
            .ok()
            .stdout
            .lines()
            .count(),
        1
    );
    assert_eq!(world.msgarc(&["search", "저녁"]).ok().stdout, "");
    assert_eq!(
        world.msgarc(&["search", "회의\" OR \"점심"]).ok().stdout,
        "",
        "FTS syntax is not interpreted"
    );
}

#[test]
fn index_runs_separately_from_ingest() {
    let world = World::new();
    world.write("a.jsonl", &[item("1", "주간회의")]);
    world.msgarc(&["run", "ingest"]).ok();
    assert_eq!(
        world.msgarc(&["search", "회의"]).ok().stdout,
        "",
        "not indexed yet"
    );
    let run = world.msgarc(&["run", "index"]).ok();
    assert!(run.stdout.contains("index"), "{}", run.stdout);
    assert_eq!(
        world
            .msgarc(&["search", "회의"])
            .ok()
            .stdout
            .lines()
            .count(),
        1
    );
}

/// Runs a broken source twice: once where the breakage follows a cursor, once where no cursor precedes it.
#[track_caller]
fn assert_run_fails(world: &World, expected_error: &str, committed: i64) {
    let run = world.msgarc(&["run"]).failed();
    assert!(run.stdout.contains("failed"), "{}", run.stdout);
    let (status, error) = world.last_ingest();
    assert_eq!(status, "failed");
    assert!(
        error.contains(expected_error),
        "{error:?} does not mention {expected_error:?}"
    );
    assert_eq!(world.items(), committed);
}

#[test]
fn r22_a_broken_line_fails_the_run_and_keeps_what_was_committed() {
    let world = World::new();
    world.configure("", "cursor_every = 2");
    let mut lines = numbered(0..5);
    lines.insert(3, "this is not a record".to_string());
    world.write("a.jsonl", &lines);
    assert_run_fails(&world, "line 5", 2);
    assert_eq!(
        world.dump().len(),
        2,
        "the item between the last cursor and the broken line is discarded"
    );

    let stored = World::new();
    stored.write("a.jsonl", &numbered(0..3));
    stored.msgarc(&["run"]).ok();
    let before = stored.dump();
    stored.configure("", "cursor_every = 100");
    stored.write(
        "b.jsonl",
        &[item("new", "새 항목"), "{\"type\": \"item\"}".to_string()],
    );
    assert_run_fails(&stored, "line 2", 3);
    assert_eq!(
        stored.dump(),
        before,
        "without a cursor, count and content are unchanged"
    );
}

#[test]
fn r22_a_failure_exit_fails_the_run() {
    let world = World::new();
    world.configure("", "cursor_every = 2\nfail_after_records = 4");
    world.write("a.jsonl", &numbered(0..5));
    assert_run_fails(&world, "exited with code 3", 2);
}

#[test]
fn r22_a_missing_done_fails_the_run() {
    let world = World::new();
    // The plugin ends with a cursor, so everything is committed before the missing record is noticed
    // (the R22 interpretation: a span confirmed by a cursor is a valid partial success). The discarding
    // of an unconfirmed tail is covered with a fake plugin in msgarc-core.
    world.configure("", "cursor_every = 2\nomit_done = true");
    world.write("a.jsonl", &numbered(0..5));
    assert_run_fails(&world, "without a done record", 5);
    world.configure("", "cursor_every = 2\nline_after_done = true");
    assert_run_fails(&world, "after the done record", 5);
}

#[test]
fn r22_no_output_for_the_idle_timeout_fails_the_run_and_ends_the_plugin() {
    let world = World::new();
    world.configure(
        "idle_timeout_minutes = 0.01",
        "cursor_every = 2\nstall_after_records = 4\nstall_seconds = 120",
    );
    world.write("a.jsonl", &numbered(0..5));
    let started = Instant::now();
    assert_run_fails(&world, "no output for", 2);
    // The host waits for the plugin's output to close; a plugin left stalling would hold it for two minutes.
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "the stalled plugin was not ended"
    );
}

#[test]
fn plugin_format_violations_fail_the_run_and_unknown_fields_do_not() {
    let world = World::new();
    world.write("a.jsonl", &[item("1", "하나")]);
    world.msgarc(&["run"]).ok();

    let violations: [(&str, Vec<u8>, &str); 3] = [
        (
            "not UTF-8",
            [item("2", "둘").as_bytes(), b"\n\xC1\xD6\xB0\xA3\n"].concat(),
            "UTF-8",
        ),
        (
            "over 8 MB",
            format!("{}\n", item("2", &"가".repeat(3 * 1024 * 1024))).into_bytes(),
            "longer than",
        ),
        (
            "unknown type",
            b"{\"type\": \"watch\"}\n".to_vec(),
            "line 1",
        ),
    ];
    for (what, content, expected) in violations {
        std::fs::write(world.input().join("b.jsonl"), content).unwrap();
        assert_run_fails(&world, expected, 1);
        assert_eq!(world.dump().len(), 1, "{what}");
    }

    world.configure("", "describe_protocol = 2");
    std::fs::remove_file(world.input().join("b.jsonl")).unwrap();
    assert_run_fails(&world, "protocol 2", 1);

    world.configure("", "");
    let mut extended: serde_json::Value = serde_json::from_str(&item("2", "둘")).unwrap();
    extended["introduced_later"] = serde_json::json!({"any": ["thing"]});
    world.write("b.jsonl", &[extended.to_string()]);
    world.msgarc(&["run"]).ok();
    assert_eq!(world.items(), 2, "unknown fields are ignored");
}

#[test]
fn cursor_a_plugin_that_dies_at_any_record_boundary_loses_and_duplicates_nothing() {
    // With a cursor every two items, seven items are written as twelve records, done included.
    let expected = {
        let world = World::new();
        world.configure("", "cursor_every = 2");
        world.write("a.jsonl", &numbered(0..7));
        world.msgarc(&["run"]).ok();
        (world.dump(), world.cursor())
    };
    assert_eq!(expected.0.len(), 7);
    for records in 0..12 {
        let world = World::new();
        world.configure(
            "",
            &format!("cursor_every = 2\nfail_after_records = {records}"),
        );
        world.write("a.jsonl", &numbered(0..7));
        world.msgarc(&["run"]).failed();
        assert!(world.items() <= 7);
        world.configure("", "cursor_every = 2");
        world.msgarc(&["run"]).ok();
        assert_eq!(world.dump(), expected.0, "died after {records} records");
        assert_eq!(world.cursor(), expected.1, "died after {records} records");
    }
}

#[test]
fn r10_ingest_killed_in_the_middle_of_a_batch_completes_on_rerun() {
    let uninterrupted = World::new();
    uninterrupted.configure("", "cursor_every = 10");
    uninterrupted.write("a.jsonl", &numbered(0..40));
    uninterrupted.msgarc(&["run", "ingest"]).ok();

    let world = World::new();
    // The plugin stops after two cursors and five more items; those five sit in an open transaction.
    world.configure(
        "",
        "cursor_every = 10\nstall_after_records = 27\nstall_seconds = 5",
    );
    world.write("a.jsonl", &numbered(0..40));
    let mut host = world.spawn(&["run", "ingest"]);
    world.wait_for("SELECT count(*) FROM items", |items| items == 20);
    host.kill().unwrap();
    host.wait().unwrap();
    assert_eq!(
        world.items(),
        20,
        "the open batch is gone, the committed ones are kept"
    );

    world.configure("", "cursor_every = 10");
    world.msgarc(&["run", "ingest"]).ok();
    assert_eq!(world.dump(), uninterrupted.dump());
    assert_eq!(world.cursor(), uninterrupted.cursor());
    assert_eq!(
        world.count(
            "SELECT count(*) FROM job_runs WHERE status = 'failed' AND error = 'interrupted'"
        ),
        1,
        "the killed run is recorded as failed"
    );
}

#[test]
fn r10_index_killed_in_the_middle_completes_on_rerun() {
    const ITEMS: usize = 30_000;
    let queries = ["메시지", "번호12345", "번호2999*", "없는말"];
    let hits = |world: &World| -> Vec<usize> {
        queries
            .iter()
            .map(|q| {
                world
                    .msgarc(&["search", q, "--limit", "100000"])
                    .ok()
                    .stdout
                    .lines()
                    .count()
            })
            .collect()
    };

    let uninterrupted = World::new();
    uninterrupted.write("a.jsonl", &numbered(0..ITEMS));
    uninterrupted.msgarc(&["run"]).ok();

    let world = World::new();
    world.write("a.jsonl", &numbered(0..ITEMS));
    world.msgarc(&["run", "ingest"]).ok();
    let mut host = world.spawn(&["run", "index"]);
    let seen = world.wait_for(
        "SELECT count(*) FROM items WHERE fts_version IS NOT NULL",
        |indexed| indexed > 0,
    );
    host.kill().unwrap();
    host.wait().unwrap();
    let indexed = world.count("SELECT count(*) FROM items WHERE fts_version IS NOT NULL");
    assert!(
        seen < ITEMS as i64 && indexed < ITEMS as i64,
        "the stage finished before it could be killed"
    );
    assert_eq!(indexed % 1000, 0, "only whole batches are committed");

    world.msgarc(&["run", "index"]).ok();
    assert_eq!(
        world.count("SELECT count(*) FROM items WHERE fts_version IS NULL"),
        0
    );
    assert_eq!(
        world.count("SELECT count(*) FROM items_fts_docsize"),
        ITEMS as i64,
        "one FTS row per item"
    );
    assert_eq!(hits(&world), hits(&uninterrupted));
    assert_eq!(hits(&world), [ITEMS, 1, 11, 0]);
}

#[test]
fn a_failing_source_does_not_stop_the_other_source_or_the_index_stage() {
    let world = World::new();
    world.write("a.jsonl", &[item("1", "주간회의")]);
    let broken = world.source("broken", "", "fail_after_records = 0");
    let fine = world.source("fine", "", "");
    world.configure_raw(&format!("{broken}\n{fine}"));
    let run = world.msgarc(&["run"]).failed();
    assert!(
        run.stdout.contains("broken") && run.stdout.contains("fine"),
        "{}",
        run.stdout
    );
    assert_eq!(world.count("SELECT count(*) FROM items i JOIN sources s ON s.id = i.source_id WHERE s.name = 'fine'"), 1);
    assert_eq!(
        world.count("SELECT count(*) FROM job_runs WHERE stage = 'index' AND status = 'ok'"),
        1
    );
    assert_eq!(
        world
            .msgarc(&["search", "회의"])
            .ok()
            .stdout
            .lines()
            .count(),
        1
    );

    assert_eq!(
        world
            .msgarc(&["run", "ingest", "--source", "fine"])
            .ok()
            .stdout
            .matches("fine")
            .count(),
        1
    );
    assert!(
        world
            .msgarc(&["run", "--source", "nobody"])
            .failed()
            .stderr
            .contains("nobody")
    );
}

#[test]
fn full_reingest_keeps_items_that_are_no_longer_in_the_source() {
    let world = World::new();
    world.write("a.jsonl", &numbered(0..6));
    world.msgarc(&["run"]).ok();
    world.write("a.jsonl", &numbered(3..6));
    world.msgarc(&["run", "ingest", "--full"]).ok();
    assert_eq!(world.items(), 6);
    assert_eq!(
        world.dump().len(),
        6,
        "items that are no longer emitted are not deleted"
    );
}

#[test]
fn deletion_removes_an_item_from_search_and_a_later_item_record_brings_it_back() {
    let world = World::new();
    world.write(
        "a.jsonl",
        &[item("1", "주간회의 자료"), item("2", "점심 메뉴")],
    );
    world.msgarc(&["run"]).ok();
    world.write(
        "b.jsonl",
        &["{\"type\": \"delete\", \"id\": \"1\"}".to_string()],
    );
    world.msgarc(&["run"]).ok();
    assert_eq!(world.msgarc(&["search", "회의"]).ok().stdout, "");
    assert_eq!(world.items(), 2, "the row stays as a tombstone");
    world.write("c.jsonl", &[item("1", "주간회의 자료")]);
    world.msgarc(&["run"]).ok();
    assert_eq!(
        world
            .msgarc(&["search", "회의"])
            .ok()
            .stdout
            .lines()
            .count(),
        1
    );
}

#[test]
fn source_identity_a_source_name_cannot_change_its_kind() {
    let world = World::new();
    world.write("a.jsonl", &numbered(0..2));
    world.msgarc(&["run"]).ok();
    world.configure("", "kind = 'email'");
    world.append("a.jsonl", &numbered(2..4));
    assert_run_fails(&world, "kind", 2);
}

#[test]
fn r17_a_source_of_another_kind_is_stored_and_found_the_same_way() {
    let world = World::new();
    world.write("a.jsonl", &[item("1", "주간회의 자료")]);
    world.msgarc(&["run"]).ok();
    let before = world.dump();

    let mail_input = world.dir.path().join("mail");
    std::fs::create_dir_all(&mail_input).unwrap();
    let mail = serde_json::json!({"type": "item", "id": "t1:1", "container": {"id": "t1", "name": "주간 보고"},
        "sender": {"name": "kim"}, "ts": "2026-11-27T10:00:00Z", "title": "주간 보고", "text": "회의 안건 첨부합니다"});
    std::fs::write(mail_input.join("a.jsonl"), format!("{mail}\n")).unwrap();
    let mail_source = format!(
        "[[source]]\nname = 'mail'\nplugin = {}\n[source.config]\npath = {}\nkind = 'email'\n",
        literal(Path::new(env!("CARGO_BIN_EXE_msgarc-plugin-jsonl"))),
        literal(&mail_input)
    );
    world.configure_raw(&format!(
        "{}\n{mail_source}",
        world.source("chat-main", "", "")
    ));
    world.msgarc(&["run"]).ok();

    assert_eq!(world.count("SELECT count(*) FROM items i JOIN sources s ON s.id = i.source_id WHERE s.kind = 'email'"), 1);
    assert_eq!(world.dump()[..1], before[..], "the chat item is unchanged");
    assert_eq!(
        world
            .msgarc(&["search", "회의"])
            .ok()
            .stdout
            .lines()
            .count(),
        2
    );
    assert_eq!(
        world
            .msgarc(&["search", "보고"])
            .ok()
            .stdout
            .lines()
            .count(),
        1,
        "the title is searched"
    );
}

#[test]
fn synthetic_ids_identical_messages_at_the_same_time_are_all_stored() {
    let without_id = |container: &str, ts: &str, text: &str| {
        serde_json::json!({"type": "item", "container": {"id": container}, "sender": {"name": "홍길동"}, "ts": ts, "text": text})
            .to_string()
    };
    let lines = vec![
        without_id("r1", "2026-11-27T19:35:00+09:00", "ㅋㅋ"),
        without_id("r1", "2026-11-27T19:35:00+09:00", "ㅋㅋ"),
        without_id("r1", "2026-11-27T19:35:00+09:00", "ㅋㅋ"),
        without_id("r1", "2026-11-27T19:36:00+09:00", "ㅋㅋ"),
        without_id("r2", "2026-11-27T19:36:00+09:00", "ㅋㅋ"),
    ];
    let expected = {
        let world = World::new();
        world.configure("", "synthetic_ids = true\ncursor_every = 1");
        world.write("a.jsonl", &lines);
        world.msgarc(&["run"]).ok();
        world.msgarc(&["run", "--full"]).ok();
        world.dump()
    };
    assert_eq!(
        expected.len(),
        5,
        "three identical messages in one minute are three items"
    );

    // The batch of three is never split by a cursor, so dying anywhere and resuming gives the same ids.
    for records in 0..9 {
        let world = World::new();
        world.configure(
            "",
            &format!("synthetic_ids = true\ncursor_every = 1\nfail_after_records = {records}"),
        );
        world.write("a.jsonl", &lines);
        world.msgarc(&["run"]).failed();
        world.configure("", "synthetic_ids = true\ncursor_every = 1");
        world.msgarc(&["run"]).ok();
        assert_eq!(world.dump(), expected, "died after {records} records");
    }
}

#[test]
fn plugin_list_and_check() {
    let world = World::new();
    let listed = world.msgarc(&["plugin", "list"]).ok().stdout;
    assert!(
        listed.contains("chat-main") && listed.contains("msgarc-plugin-jsonl"),
        "{listed}"
    );
    let checked = world.msgarc(&["plugin", "check", "chat-main"]).ok().stdout;
    assert!(
        checked.contains("jsonl") && checked.contains("chat"),
        "{checked}"
    );
    assert!(
        world
            .msgarc(&["plugin", "check", "nobody"])
            .failed()
            .stderr
            .contains("nobody")
    );
    world.configure("", "describe_protocol = 2");
    assert!(
        world
            .msgarc(&["plugin", "check", "chat-main"])
            .failed()
            .stderr
            .contains("protocol 2")
    );
}

#[test]
fn usage_and_configuration_errors_have_their_exit_codes() {
    let world = World::new();
    assert_eq!(world.msgarc(&["run", "--no-such-flag"]).code, Some(2));
    assert_eq!(
        world.msgarc(&["run", "embed"]).code,
        Some(2),
        "a stage that does not exist yet is a usage error"
    );
    assert_eq!(world.msgarc(&[]).code, Some(2));
    world.configure_raw("[[source]]\nname = 'x'\n");
    let run = world.msgarc(&["run"]).failed();
    assert!(run.stderr.contains("plugin"), "{}", run.stderr);
    std::fs::remove_file(world.dir.path().join("config/msgarc/config.toml")).unwrap();
    assert!(
        world
            .msgarc(&["run"])
            .failed()
            .stderr
            .contains("config.toml")
    );
}

fn python() -> Option<&'static str> {
    ["python3", "python"].into_iter().find(|name| {
        Command::new(name)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    })
}

#[test]
fn plugin_isolation_a_plugin_sees_only_the_allowed_environment() {
    let Some(python) = python() else {
        eprintln!("skipped: no Python interpreter in PATH");
        return;
    };
    let world = World::new();
    let script = world.dir.path().join("env.py");
    std::fs::write(
        &script,
        r#"import json, os, sys
request = json.loads(sys.stdin.readline())
if request["op"] == "describe":
    print(json.dumps({"protocol": 1, "name": "env-script", "kind": "chat"}))
else:
    print(json.dumps({"type": "item", "id": "env", "container": {"id": "c"}, "sender": {"name": "n"},
                      "ts": "2026-11-27T19:35:00+09:00", "text": " ".join(sorted(os.environ))}))
    print(json.dumps({"type": "done"}))
"#,
    )
    .unwrap();
    let source = |env: &str| {
        format!(
            "[[source]]\nname = 'scripted'\nplugin = '{python}'\nargs = [{}]\n{env}\n",
            literal(&script)
        )
    };
    let seen = |world: &World| -> Vec<String> {
        let mut command = world.command(&["run", "ingest", "--full"]);
        let run = Run::from(
            command
                .env("MSGARC_TEST_SECRET", "1")
                .env("MSGARC_TEST_EXTRA", "1")
                .output()
                .unwrap(),
        );
        run.ok();
        let text: String = world
            .db()
            .query_row("SELECT text FROM items", [], |row| row.get(0))
            .unwrap();
        text.split(' ').map(str::to_string).collect()
    };

    world.configure_raw(&source(""));
    let names = seen(&world);
    assert!(names.contains(&"PYTHONUTF8".to_string()), "{names:?}");
    assert!(
        names.iter().any(|name| name.eq_ignore_ascii_case("PATH")),
        "{names:?}"
    );
    assert!(
        !names.iter().any(|name| name.starts_with("MSGARC_TEST")),
        "{names:?}"
    );
    assert!(
        !names
            .iter()
            .any(|name| name == "XDG_CONFIG_HOME" || name == "CARGO_MANIFEST_DIR"),
        "{names:?}"
    );

    world.configure_raw(&source("env = ['MSGARC_TEST_EXTRA']"));
    let names = seen(&world);
    assert!(
        names.contains(&"MSGARC_TEST_EXTRA".to_string()),
        "{names:?}"
    );
    assert!(
        !names.contains(&"MSGARC_TEST_SECRET".to_string()),
        "{names:?}"
    );
}

#[test]
fn r21_a_script_becomes_a_source_through_configuration_alone() {
    let Some(python) = python() else {
        eprintln!("skipped: no Python interpreter in PATH");
        return;
    };
    let world = World::new();
    let script = world.dir.path().join("export.py");
    // Written with no care for encodings: the host's PYTHONUTF8=1 is what makes the output UTF-8.
    std::fs::write(
        &script,
        r#"import json, sys
request = json.loads(sys.stdin.readline())
if request["op"] == "describe":
    print(json.dumps({"protocol": 1, "name": "export-script", "kind": "chat"}))
else:
    for i in range(3):
        print(json.dumps({"type": "item", "id": str(i), "container": {"id": request["config"]["room"]},
                          "sender": {"name": "홍길동"}, "ts": "2026-11-27T19:35:00+09:00", "text": f"주간회의 {i}"},
                         ensure_ascii=False))
    print(json.dumps({"type": "done"}))
"#,
    )
    .unwrap();
    world.configure_raw(&format!(
        "[[source]]\nname = 'scripted'\nplugin = '{python}'\nargs = [{}]\n[source.config]\nroom = '회의방'\n",
        literal(&script)
    ));
    world.msgarc(&["run"]).ok();
    assert_eq!(world.items(), 3);
    assert_eq!(
        world.count("SELECT count(*) FROM containers WHERE src_container_id = '회의방'"),
        1
    );
    assert_eq!(
        world
            .msgarc(&["search", "주간회의"])
            .ok()
            .stdout
            .lines()
            .count(),
        3
    );
}

/// A source whose plugin is the Python script `body`, with `request` bound to the parsed request.
/// Returns None when no interpreter is available.
fn python_source(world: &World, name: &str, body: &str, source_keys: &str) -> Option<String> {
    let python = python()?;
    let script = world.dir.path().join(format!("{name}.py"));
    let prelude = "import json, os, sys, time\nrequest = json.loads(sys.stdin.readline())\n";
    std::fs::write(&script, format!("{prelude}{body}")).unwrap();
    Some(format!(
        "[[source]]\nname = '{name}'\nplugin = '{python}'\nargs = [{}]\n{source_keys}\n",
        literal(&script)
    ))
}

const DESCRIBE: &str = r#"if request["op"] == "describe":
    print(json.dumps({"protocol": 1, "name": "script", "kind": "chat"}))
    sys.exit(0)
"#;

fn python_item(id: &str) -> String {
    format!(
        r#"print(json.dumps({{"type": "item", "id": "{id}", "container": {{"id": "c"}}, "sender": {{"name": "n"}}, "ts": "2026-11-27T19:35:00+09:00", "text": "주간회의 {id}"}}, ensure_ascii=False), flush=True)
"#
    )
}

#[test]
fn a_plugin_that_cannot_be_started_fails_only_its_own_source() {
    let world = World::new();
    world.write("a.jsonl", &[item("1", "주간회의")]);
    let missing = world.dir.path().join("no-such-plugin");
    let broken = format!(
        "[[source]]\nname = 'broken'\nplugin = {}\n",
        literal(&missing)
    );
    world.configure_raw(&format!("{broken}\n{}", world.source("chat-main", "", "")));
    let run = world.msgarc(&["run"]).failed();
    assert!(run.stdout.contains("broken: failed"), "{}", run.stdout);
    assert!(
        run.stdout.contains("could not be started"),
        "{}",
        run.stdout
    );
    assert_eq!(world.items(), 1, "the other source is ingested");
    assert_eq!(
        world.count("SELECT count(*) FROM job_runs WHERE status = 'failed' AND source_id IS NULL"),
        1,
        "a source that never answered describe has no row yet"
    );
    assert_eq!(world.count("SELECT count(*) FROM sources"), 1);
}

#[test]
fn a_plugin_that_closes_its_output_but_does_not_exit_is_ended_after_the_idle_timeout() {
    let world = World::new();
    let body = format!(
        "{DESCRIBE}{}{}print(json.dumps({{\"type\": \"cursor\", \"value\": 2}}))\n{}print(json.dumps({{\"type\": \"done\"}}), flush=True)\nos.close(1)\ntime.sleep(120)\n",
        python_item("1"),
        python_item("2"),
        python_item("3"),
    );
    let Some(source) = python_source(&world, "lingers", &body, "idle_timeout_minutes = 0.01")
    else {
        eprintln!("skipped: no Python interpreter in PATH");
        return;
    };
    world.configure_raw(&source);
    let started = Instant::now();
    let run = world.msgarc(&["run"]).failed();
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "the lingering plugin was not ended"
    );
    assert!(run.stdout.contains("no output for"), "{}", run.stdout);
    assert_eq!(
        world.items(),
        2,
        "the items after the last cursor wait for a successful exit and are discarded"
    );
}

#[cfg(unix)]
#[test]
fn a_plugin_ended_by_a_signal_fails_the_run() {
    let world = World::new();
    let body = format!(
        "{DESCRIBE}{}import signal\nos.kill(os.getpid(), signal.SIGKILL)\n",
        python_item("1")
    );
    let Some(source) = python_source(&world, "killed", &body, "") else {
        eprintln!("skipped: no Python interpreter in PATH");
        return;
    };
    world.configure_raw(&source);
    let run = world.msgarc(&["run"]).failed();
    assert!(run.stdout.contains("ended by a signal"), "{}", run.stdout);
    assert_eq!(world.items(), 0);
}

#[test]
fn a_describe_answer_that_breaks_the_contract_fails_the_run() {
    let cases = [
        (
            "silent",
            "if request[\"op\"] == \"describe\":\n    sys.exit(0)\n",
            "no answer",
        ),
        (
            "twice",
            "if request[\"op\"] == \"describe\":\n    print(json.dumps({\"protocol\": 1, \"name\": \"s\", \"kind\": \"chat\"}))\n    print(json.dumps({\"protocol\": 1, \"name\": \"s\", \"kind\": \"chat\"}))\n    sys.exit(0)\n",
            "one line",
        ),
        (
            "garbled",
            "if request[\"op\"] == \"describe\":\n    print(\"hello\")\n    sys.exit(0)\n",
            "line 1",
        ),
        (
            "failing",
            "if request[\"op\"] == \"describe\":\n    sys.exit(5)\n",
            "code 5",
        ),
    ];
    for (name, body, expected) in cases {
        let world = World::new();
        let Some(source) = python_source(&world, name, body, "") else {
            eprintln!("skipped: no Python interpreter in PATH");
            return;
        };
        world.configure_raw(&source);
        let run = world.msgarc(&["run"]).failed();
        assert!(run.stdout.contains(expected), "{name}: {}", run.stdout);
        assert!(
            world
                .msgarc(&["plugin", "check", name])
                .failed()
                .stderr
                .contains(expected),
            "{name}"
        );
    }
}

#[test]
fn stderr_and_log_records_go_to_the_log_file_of_the_source() {
    let world = World::new();
    let body = format!(
        "{DESCRIBE}print(\"진단 메시지\", file=sys.stderr, flush=True)\nprint(json.dumps({{\"type\": \"log\", \"level\": \"warn\", \"msg\": \"건너뜀\"}}, ensure_ascii=False))\n{}print(json.dumps({{\"type\": \"done\"}}))\n",
        python_item("1")
    );
    let Some(source) = python_source(&world, "talks", &body, "") else {
        eprintln!("skipped: no Python interpreter in PATH");
        return;
    };
    world.configure_raw(&source);
    world.msgarc(&["run"]).ok();
    let log = std::fs::read_to_string(world.data().join("logs/plugin-talks.log")).unwrap();
    assert!(log.contains("진단 메시지"), "{log}");
    assert!(log.contains("[warn] 건너뜀"), "{log}");
    assert_eq!(world.items(), 1, "a log record is not an item");
}

#[test]
fn the_state_folder_is_created_and_is_the_working_directory_unless_the_configuration_names_one() {
    let world = World::new();
    let body = r#"if request["op"] == "describe":
    print(json.dumps({"protocol": 1, "name": "script", "kind": "chat"}))
    sys.exit(0)
text = json.dumps({"cwd": os.getcwd(), "state_dir": request["state_dir"], "source": request["source"]})
print(json.dumps({"type": "item", "id": "1", "container": {"id": "c"}, "sender": {"name": "n"}, "ts": "2026-11-27T19:35:00+09:00", "text": text}))
print(json.dumps({"type": "done"}))
"#;
    let seen = |world: &World| -> serde_json::Value {
        world.msgarc(&["run", "ingest", "--full"]).ok();
        let text: String = world
            .db()
            .query_row("SELECT text FROM items", [], |row| row.get(0))
            .unwrap();
        serde_json::from_str(&text).unwrap()
    };
    let Some(source) = python_source(&world, "where", body, "") else {
        eprintln!("skipped: no Python interpreter in PATH");
        return;
    };
    world.configure_raw(&source);
    let default = seen(&world);
    let state = world.data().join("plugin-state").join("where");
    assert!(state.is_dir());
    assert_eq!(default["state_dir"], state.to_str().unwrap());
    assert_eq!(
        std::fs::canonicalize(default["cwd"].as_str().unwrap()).unwrap(),
        std::fs::canonicalize(&state).unwrap()
    );
    assert_eq!(default["source"], "where");

    let remote = world.dir.path().join("elsewhere");
    let explicit = python_source(
        &world,
        "where",
        body,
        &format!("state_dir = {}", literal(&remote)),
    )
    .unwrap();
    world.configure_raw(&explicit);
    let named = seen(&world);
    assert_eq!(
        named["state_dir"],
        remote.to_str().unwrap(),
        "passed on unchanged"
    );
    assert!(
        !remote.exists(),
        "a named folder is not created; it may be on another machine"
    );
    assert_eq!(
        std::fs::canonicalize(named["cwd"].as_str().unwrap()).unwrap(),
        std::fs::canonicalize(world.data()).unwrap()
    );
}

#[test]
fn a_disabled_source_is_not_run_and_cannot_be_selected() {
    let world = World::new();
    world.configure("enabled = false", "");
    world.write("a.jsonl", &[item("1", "하나")]);
    let run = world.msgarc(&["run"]).ok();
    assert!(!run.stdout.contains("chat-main"), "{}", run.stdout);
    assert_eq!(world.items(), 0);
    assert!(
        world
            .msgarc(&["run", "--source", "chat-main"])
            .failed()
            .stderr
            .contains("disabled")
    );
}

#[test]
fn an_archive_that_is_not_a_database_is_refused_and_left_alone() {
    let world = World::new();
    world.write("a.jsonl", &[item("1", "하나")]);
    std::fs::create_dir_all(world.data()).unwrap();
    let garbage = b"this is not an SQLite file, and it must stay as it is".repeat(100);
    std::fs::write(world.data().join("archive.db"), &garbage).unwrap();
    let run = world.msgarc(&["run"]).failed();
    assert!(run.stderr.contains("database"), "{}", run.stderr);
    assert!(
        world
            .msgarc(&["search", "하나"])
            .failed()
            .stderr
            .contains("database")
    );
    assert_eq!(
        std::fs::read(world.data().join("archive.db")).unwrap(),
        garbage
    );
}

#[test]
fn a_second_run_is_refused_while_one_is_working_on_the_archive() {
    let world = World::new();
    world.configure(
        "",
        "cursor_every = 1\nstall_after_records = 2\nstall_seconds = 4",
    );
    world.write("a.jsonl", &numbered(0..4));
    let mut first = world.spawn(&["run"]);
    world.wait_for("SELECT count(*) FROM items", |items| items == 1);

    let second = world.msgarc(&["run"]).failed();
    assert!(
        second.stderr.contains("another msgarc process"),
        "{}",
        second.stderr
    );
    let searching = world.msgarc(&["search", "메시지"]).ok();
    assert_eq!(
        searching.stdout, "",
        "search reads while the run writes; nothing is indexed yet"
    );

    assert!(
        first.wait().unwrap().success(),
        "the first run is not disturbed"
    );
    assert_eq!(world.items(), 4);
    assert_eq!(
        world.count("SELECT count(*) FROM job_runs WHERE status != 'ok'"),
        0,
        "no run was marked as interrupted"
    );
    world.msgarc(&["run"]).ok();
}

#[test]
fn a_closed_output_ends_search_quietly() {
    let world = World::new();
    world.write("a.jsonl", &numbered(0..3000));
    world.msgarc(&["run"]).ok();
    let mut search = world.command(&["search", "메시지", "--limit", "3000"]);
    let mut child = search
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = [0u8; 16];
    std::io::Read::read_exact(child.stdout.as_mut().unwrap(), &mut first).unwrap();
    drop(child.stdout.take());
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert_eq!(
        output.status.code(),
        Some(0),
        "a reader that stops early is not a failure: {stderr}"
    );
}

#[test]
fn jsonl_a_replaced_or_truncated_file_is_read_from_the_beginning() {
    let world = World::new();
    world.write("a.jsonl", &numbered(0..4));
    world.msgarc(&["run"]).ok();

    // Same name, other content: the head no longer matches the cursor.
    world.write("a.jsonl", &numbered(100..106));
    world.msgarc(&["run"]).ok();
    assert_eq!(world.items(), 10, "all six lines of the new file are read");

    // Shorter than at the cursor.
    world.write("a.jsonl", &numbered(200..201));
    world.msgarc(&["run"]).ok();
    assert_eq!(world.items(), 11);

    // The cursor file is gone: the remaining files are read from the start.
    std::fs::remove_file(world.input().join("a.jsonl")).unwrap();
    world.write("b.jsonl", &numbered(300..302));
    world.msgarc(&["run"]).ok();
    assert_eq!(world.items(), 13);
    world.msgarc(&["run"]).ok();
    assert_eq!(world.items(), 13, "and the new cursor holds");
}

#[test]
fn jsonl_an_empty_folder_is_an_empty_run_and_a_missing_one_a_failure() {
    let world = World::new();
    world.msgarc(&["run"]).ok();
    assert_eq!(world.items(), 0);
    std::fs::remove_dir(world.input()).unwrap();
    let run = world.msgarc(&["run"]).failed();
    assert!(run.stdout.contains("exited with code 1"), "{}", run.stdout);
}

#[test]
fn jsonl_a_last_line_that_is_still_being_written_waits_for_the_next_run() {
    let world = World::new();
    let complete = item("2", "둘");
    let half = &complete[..complete.len() / 2];
    std::fs::write(
        world.input().join("a.jsonl"),
        format!("{}\n{half}", item("1", "하나")),
    )
    .unwrap();
    world.msgarc(&["run"]).ok();
    assert_eq!(
        world.dump().len(),
        1,
        "the half line is neither stored nor a failure"
    );

    std::fs::write(
        world.input().join("a.jsonl"),
        format!("{}\n{complete}", item("1", "하나")),
    )
    .unwrap();
    world.msgarc(&["run"]).ok();
    assert_eq!(
        world.items(),
        2,
        "a complete last line without a line ending is read"
    );

    world.append("a.jsonl", &[String::new(), item("3", "셋")]);
    world.msgarc(&["run"]).ok();
    assert_eq!(
        world.items(),
        3,
        "and read once: the cursor stood in front of it"
    );
}

#[test]
fn jsonl_labels_reach_the_archive() {
    let world = World::new();
    world.configure("", "labels = ['corp']");
    let mut labeled: serde_json::Value = serde_json::from_str(&item("1", "하나")).unwrap();
    labeled["labels"] = serde_json::json!(["hr"]);
    world.write("a.jsonl", &[labeled.to_string(), item("2", "둘")]);
    world.msgarc(&["run"]).ok();
    assert_eq!(
        world.count("SELECT label_mask FROM sources"),
        world.count("SELECT 1 << id FROM labels WHERE name = 'corp'")
    );
    assert_eq!(
        world.count("SELECT label_mask FROM items WHERE src_item_id = '1'"),
        world.count("SELECT 1 << id FROM labels WHERE name = 'hr'")
    );
    assert_eq!(
        world.count("SELECT label_mask FROM items WHERE src_item_id = '2'"),
        0
    );
}

#[test]
fn the_plugin_contract_is_printed_without_a_configuration() {
    let world = World::new();
    std::fs::remove_file(world.dir.path().join("config/msgarc/config.toml")).unwrap();
    let printed = world.msgarc(&["plugin", "protocol"]).ok().stdout;
    let source = include_str!("../../msgarc-protocol/PROTOCOL.md");
    assert_eq!(
        printed, source,
        "the binary carries the document of the repository"
    );
    assert!(printed.starts_with("# msgarc plugin protocol, version 1"));
}
