//! Phase 1 end to end: the `msgarc` binary and its daemon run the real `msgarc-plugin-jsonl` process.
//!
//! Test names start with the requirement or the row of `docs/design/testing.md` they cover.

mod common;

use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use common::*;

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
    assert_eq!(
        world.msgarc(&["search", "저녁"]).ok().stdout,
        "(in no text: 저녁)\n"
    );
    assert_eq!(
        world.msgarc(&["search", "회의\" OR \"점심"]).ok().stdout,
        "(in no text: OR)\n(would match with --any)\n",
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
        "(in no text: 회의)\n",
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
        "idle_timeout_minutes = 0.1",
        "cursor_every = 2\nhold_after_records = 4",
    );
    world.write("a.jsonl", &numbered(0..5));
    // The plugin waits for ever, so the run ends only if the host ends it after the idle timeout.
    // That timeout is the behavior under test; it is the one place where the test waits for time.
    assert_run_fails(&world, "no output for", 2);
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

    world.configure("", "describe_protocol = 1");
    std::fs::remove_file(world.input().join("b.jsonl")).unwrap();
    assert_run_fails(&world, "protocol 1", 1);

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
    // The plugin stops after two cursors and five more items; those five sit in an open transaction
    // until the daemon is killed.
    world.configure("", &format!("cursor_every = 10\n{}", world.hold_after(27)));
    world.write("a.jsonl", &numbered(0..40));
    world.run_queued(&["ingest"]).ok();
    world.wait_for("SELECT count(*) FROM items", |items| items == 20);
    world.kill_daemon();
    // Nobody ends the plugin of a killed daemon. Released, it writes into the closed pipe and exits.
    world.release();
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
        "the next daemon records the killed run as failed"
    );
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
    assert_eq!(
        world.msgarc(&["search", "회의"]).ok().stdout,
        "(in no text: 회의)\n"
    );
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
    world.configure("", "describe_protocol = 1");
    assert!(
        world
            .msgarc(&["plugin", "check", "chat-main"])
            .failed()
            .stderr
            .contains("protocol 1")
    );
}

#[test]
fn plugin_check_shows_every_field_of_the_describe_answer() {
    let world = World::new();
    world.configure("", "restrictions = ['corp', 'hr']\nread = true");
    let checked = world.msgarc(&["plugin", "check", "chat-main"]).ok().stdout;
    assert_eq!(
        checked,
        "plugin jsonl (protocol 2)\nkind chat\nrestrictions corp hr\nincremental true\ndeletes true\nattachments true\ndiscard false\nannotate false\nread true\nannotator -\n"
    );
    world.configure(
        "",
        &format!(
            "kind = 'email'\nblobs = {}\ncategories = [{{ category = 'auto/bot', sender = 'bot' }}]",
            literal(world.dir.path())
        ),
    );
    let checked = world.msgarc(&["plugin", "check", "chat-main"]).ok().stdout;
    assert_eq!(
        checked,
        "plugin jsonl (protocol 2)\nkind email\nrestrictions \nincremental true\ndeletes true\nattachments true\ndiscard true\nannotate true\nread false\nannotator [{\"category\":\"auto/bot\",\"sender\":\"bot\"}]\n"
    );
}

#[test]
fn plugin_check_with_fetch_reads_to_the_first_cursor_and_stores_nothing() {
    let world = World::new();
    std::fs::write(
        world.input().join("a.jsonl"),
        numbered(0..5).join("\n") + "\n",
    )
    .unwrap();
    // The jsonl plugin writes a cursor after every two lines: the check stops at the first.
    world.configure("", "cursor_every = 2");
    let checked = world
        .msgarc(&["plugin", "check", "chat-main", "--fetch"])
        .ok()
        .stdout;
    assert!(
        checked.contains("\nfetch: 2 items, 0 deletes, to the first cursor in "),
        "{checked}"
    );
    // By default it writes its cursor after the last line, before done.
    world.configure("", "");
    let whole = world
        .msgarc(&["plugin", "check", "chat-main", "--fetch"])
        .ok()
        .stdout;
    assert!(
        whole.contains("\nfetch: 5 items, 0 deletes, to the first cursor in "),
        "{whole}"
    );
    assert!(
        !world.data().join("archive.db").exists(),
        "nothing is stored"
    );
    world.configure("", "fail_after_records = 1");
    let failed = world
        .msgarc(&["plugin", "check", "chat-main", "--fetch"])
        .failed();
    assert!(!failed.stdout.contains("fetch:"), "{}", failed.stdout);
    assert!(!failed.stderr.is_empty());
}

#[test]
fn usage_and_configuration_errors_have_their_exit_codes() {
    let world = World::new();
    assert_eq!(
        world
            .command(&["run", "--no-such-flag"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(2)
    );
    assert_eq!(
        world
            .command(&["run", "vectors"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(2),
        "a stage that does not exist is a usage error"
    );
    assert_eq!(world.msgarc(&[]).code, Some(2));
    world.configure_raw("[[source]]\nname = 'x'\n");
    let start = world.msgarc(&["start"]).failed();
    assert!(start.stderr.contains("plugin"), "{}", start.stderr);
    std::fs::remove_file(world.dir.path().join("config/msgarc/config.toml")).unwrap();
    assert!(
        world
            .msgarc(&["start"])
            .failed()
            .stderr
            .contains("config.toml")
    );
    assert!(
        world
            .msgarc(&["daemon"])
            .failed()
            .stderr
            .contains("config.toml")
    );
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
    print(json.dumps({"protocol": 2, "name": "env-script", "kind": "chat"}))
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
        world.msgarc(&["run", "ingest", "--full"]).ok();
        let text: String = world
            .db()
            .query_row("SELECT text FROM items", [], |row| row.get(0))
            .unwrap();
        text.split(' ').map(str::to_string).collect()
    };

    world.daemon_env("MSGARC_TEST_SECRET", "1");
    world.daemon_env("MSGARC_TEST_EXTRA", "1");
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

fn secret_source(world: &World, name: &str, source_keys: &str) -> Option<String> {
    python_source(
        world,
        name,
        r#"open(os.path.join(request["state_dir"], "started-" + request["op"]), "w").close()
if request["op"] == "describe":
    if "secrets" in request:
        sys.exit("describe carried secrets")
    print(json.dumps({"protocol": 2, "name": "secret-script", "kind": "chat"}))
    sys.exit(0)
seen = json.dumps({"secrets": request.get("secrets"), "env": sorted(os.environ)})
print(json.dumps({"type": "item", "id": "seen", "container": {"id": "c"}, "sender": {"name": "n"},
                  "ts": "2026-11-27T19:35:00+09:00", "text": seen}))
print(json.dumps({"type": "done"}))
"#,
        source_keys,
    )
}

fn started(world: &World, name: &str, op: &str) -> bool {
    world
        .data()
        .join("plugin-state")
        .join(name)
        .join(format!("started-{op}"))
        .exists()
}

#[test]
fn plugin_isolation_a_secret_reaches_the_plugin_in_the_request_and_not_in_its_environment() {
    let world = World::new();
    let (Some(scripted), Some(plain), Some(failing)) = (
        secret_source(&world, "scripted", "secrets = ['MSGARC_TEST_SECRET']"),
        secret_source(&world, "plain", ""),
        python_source(
            &world,
            "failing",
            &format!(
                r#"{DESCRIBE}print(json.dumps({{"type": "log", "level": "error", "msg": "login refused"}}), flush=True)
sys.stderr.write("could not log in\n")
sys.exit(1 if request.get("secrets") == {{"MSGARC_TEST_SECRET": "s3cret-6f1d0e"}} else 2)
"#
            ),
            "secrets = ['MSGARC_TEST_SECRET']",
        ),
    ) else {
        eprintln!("skipped: no Python interpreter in PATH");
        return;
    };
    world.daemon_env("MSGARC_TEST_SECRET", "s3cret-6f1d0e");
    world.configure_raw(&format!("{scripted}{plain}{failing}"));
    world.msgarc(&["run", "ingest", "--full"]).failed();
    let seen = |source: &str| -> serde_json::Value {
        let text: String = world
            .db()
            .query_row(
                "SELECT i.text FROM items i JOIN sources s ON s.id = i.source_id WHERE s.name = ?1",
                [source],
                |row| row.get(0),
            )
            .unwrap();
        serde_json::from_str(&text).unwrap()
    };

    let scripted = seen("scripted");
    assert_eq!(
        scripted["secrets"],
        serde_json::json!({"MSGARC_TEST_SECRET": "s3cret-6f1d0e"})
    );
    let names = scripted["env"].as_array().unwrap();
    assert!(
        !names.iter().any(|name| name
            .as_str()
            .unwrap()
            .eq_ignore_ascii_case("MSGARC_TEST_SECRET")),
        "{names:?}"
    );
    assert_eq!(
        seen("plain")["secrets"],
        serde_json::Value::Null,
        "a source without secrets sends no secrets field"
    );

    let error: String = world
        .db()
        .query_row(
            "SELECT j.error FROM job_runs j JOIN sources s ON s.id = j.source_id
             WHERE s.name = 'failing' AND j.status = 'failed'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(error, "the plugin exited with code 1");
    let failing_log =
        std::fs::read_to_string(world.data().join("logs/plugin-failing.log")).unwrap();
    assert!(
        failing_log.contains("login refused") && failing_log.contains("could not log in"),
        "{failing_log}"
    );
    for log in std::fs::read_dir(world.data().join("logs")).unwrap() {
        let path = log.unwrap().path();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("s3cret-6f1d0e"), "{}", path.display());
    }
    assert_eq!(
        world.count("SELECT count(*) FROM job_runs WHERE error LIKE '%s3cret-6f1d0e%'"),
        0
    );
}

#[test]
fn plugin_isolation_an_unset_secret_fails_the_run_before_the_plugin_starts() {
    let world = World::new();
    let Some(source) = secret_source(&world, "scripted", "secrets = ['MSGARC_TEST_UNSET_SECRET']")
    else {
        eprintln!("skipped: no Python interpreter in PATH");
        return;
    };
    world.configure_raw(&source);
    let run = world.msgarc(&["run", "ingest"]).failed();
    assert!(
        run.stdout.contains("ingest scripted: failed"),
        "{}",
        run.stdout
    );
    assert_eq!(
        world.last_ingest(),
        (
            "failed".to_string(),
            "the plugin could not be started: name 1 in secrets of source \"scripted\" is not set in the environment of msgarc".to_string()
        )
    );
    assert!(started(&world, "scripted", "describe"));
    assert!(!started(&world, "scripted", "fetch"));
}

#[test]
fn plugin_isolation_a_value_written_in_secrets_reaches_no_message_and_no_log() {
    // As a user might paste a token in place of the name of its variable; built here so that no
    // literal of the repository looks like a credential. Without `=` it passes for a name.
    let value = ["dG9r", "ZW5f", "dmFs", "dWVf", "MTIz"].concat();
    let world = World::new();
    let Some(source) = secret_source(
        &world,
        "scripted",
        &format!("secrets = ['MSGARC_TEST_SECRET', '{value}']"),
    ) else {
        eprintln!("skipped: no Python interpreter in PATH");
        return;
    };
    world.daemon_env("MSGARC_TEST_SECRET", "v");
    world.configure_raw(&source);
    let run = world.msgarc(&["run", "ingest"]).failed();
    let unset = "name 2 in secrets of source \"scripted\" is not set in the environment of msgarc";
    assert_eq!(
        world.last_ingest(),
        (
            "failed".to_string(),
            format!("the plugin could not be started: {unset}")
        )
    );
    let status = world.msgarc(&["status"]).ok();
    let checked = Run::from(
        world
            .command(&["plugin", "check", "scripted", "--fetch"])
            .env("MSGARC_TEST_SECRET", "v")
            .output()
            .unwrap(),
    )
    .failed();
    assert!(checked.stderr.contains(unset), "{}", checked.stderr);
    let mut said = vec![
        run.stdout,
        run.stderr,
        status.stdout,
        checked.stdout,
        checked.stderr,
    ];
    for log in std::fs::read_dir(world.data().join("logs")).unwrap() {
        said.push(std::fs::read_to_string(log.unwrap().path()).unwrap());
    }
    for text in said {
        assert!(!text.contains(&value), "{text}");
    }
}

#[test]
fn plugin_isolation_plugin_check_needs_a_secret_only_to_fetch() {
    let world = World::new();
    let Some(source) = secret_source(&world, "scripted", "secrets = ['MSGARC_TEST_UNSET_SECRET']")
    else {
        eprintln!("skipped: no Python interpreter in PATH");
        return;
    };
    world.configure_raw(&source);
    let check = |args: &[&str], value: Option<&str>| {
        let mut command = world.command(args);
        match value {
            Some(value) => command.env("MSGARC_TEST_UNSET_SECRET", value),
            None => command.env_remove("MSGARC_TEST_UNSET_SECRET"),
        };
        Run::from(command.output().unwrap())
    };

    let described = check(&["plugin", "check", "scripted"], None).ok();
    assert!(
        described
            .stdout
            .contains("plugin secret-script (protocol 2)"),
        "{}",
        described.stdout
    );
    let refused = check(&["plugin", "check", "scripted", "--fetch"], None).failed();
    assert!(
        refused.stderr.contains(
            "name 1 in secrets of source \"scripted\" is not set in the environment of msgarc"
        ),
        "{}",
        refused.stderr
    );
    assert!(!started(&world, "scripted", "fetch"));
    let fetched = check(&["plugin", "check", "scripted", "--fetch"], Some("v")).ok();
    assert!(
        fetched.stdout.contains("fetch: 1 items"),
        "{}",
        fetched.stdout
    );
}

#[cfg(unix)]
#[test]
fn plugin_isolation_a_secret_that_is_not_utf8_fails_a_fetch_before_the_plugin_starts() {
    use std::os::unix::ffi::OsStrExt;
    let world = World::new();
    let Some(source) = secret_source(&world, "scripted", "secrets = ['MSGARC_TEST_BYTES_SECRET']")
    else {
        eprintln!("skipped: no Python interpreter in PATH");
        return;
    };
    world.configure_raw(&source);
    let refused = Run::from(
        world
            .command(&["plugin", "check", "scripted", "--fetch"])
            .env(
                "MSGARC_TEST_BYTES_SECRET",
                std::ffi::OsStr::from_bytes(b"pw-\xff\xfe"),
            )
            .output()
            .unwrap(),
    )
    .failed();
    assert!(
        refused.stderr.contains(
            "name 1 in secrets of source \"scripted\" is set in the environment of msgarc, but its value is not UTF-8"
        ),
        "{}",
        refused.stderr
    );
    assert!(started(&world, "scripted", "describe"));
    assert!(!started(&world, "scripted", "fetch"));
}

#[test]
fn plugin_isolation_ops_other_than_fetch_run_without_an_unset_secret() {
    let world = World::new();
    let body = r#"with open(os.path.join(request["state_dir"], "secrets-" + request["op"]), "w") as seen:
    seen.write(json.dumps(request.get("secrets", "no secrets key")))
if request["op"] == "describe":
    print(json.dumps({"protocol": 2, "name": "script", "kind": "chat", "capabilities": {"attachments": True}}))
elif request["op"] == "fetch":
    print(json.dumps({"type": "item", "id": "m1", "container": {"id": "c"}, "sender": {"name": "n"},
                      "ts": "2026-11-27T19:35:00+09:00", "text": "t",
                      "attachments": [{"name": "a.txt", "size": 2, "stored": "referenced", "ref": "a"}]}))
    print(json.dumps({"type": "done"}))
else:
    print(json.dumps({"type": "data", "base64": "aGk="}))
    print(json.dumps({"type": "done"}))
"#;
    let (Some(without), Some(with)) = (
        python_source(&world, "scripted", body, ""),
        python_source(
            &world,
            "scripted",
            body,
            "secrets = ['MSGARC_TEST_OPTIONAL_SECRET']",
        ),
    ) else {
        eprintln!("skipped: no Python interpreter in PATH");
        return;
    };
    world.configure_raw(&without);
    world.msgarc(&["run", "ingest"]).ok();
    world.configure_raw(&with);
    let seen = || {
        std::fs::read_to_string(
            world
                .data()
                .join("plugin-state/scripted/secrets-attachment"),
        )
        .unwrap()
    };
    let get = |folder: &str| {
        let out = world.dir.path().join(folder);
        std::fs::create_dir(&out).unwrap();
        world.ensure_daemon();
        world
            .msgarc(&[
                "attachment",
                "get",
                "1",
                "0",
                "--out",
                out.to_str().unwrap(),
            ])
            .ok();
        assert_eq!(std::fs::read(out.join("a.txt")).unwrap(), b"hi");
    };

    get("unset");
    assert_eq!(seen(), r#""no secrets key""#);
    world.daemon_env("MSGARC_TEST_OPTIONAL_SECRET", "s3cret-6f1d0e");
    get("set");
    assert_eq!(
        seen(),
        r#"{"MSGARC_TEST_OPTIONAL_SECRET": "s3cret-6f1d0e"}"#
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
    print(json.dumps({"protocol": 2, "name": "export-script", "kind": "chat"}))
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
    let Some(source) = python_source(&world, "lingers", &body, "idle_timeout_minutes = 0.1") else {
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

#[test]
fn the_idle_timeout_ends_the_processes_that_the_plugin_started() {
    let world = World::new();
    let pid_file = world.dir.path().join("descendant.pid");
    let release = world.dir.path().join("release");
    let body = python_wrapper(&pid_file, &release);
    let Some(source) = python_source(&world, "wrapper", &body, "idle_timeout_minutes = 0.1") else {
        eprintln!("skipped: no Python interpreter in PATH");
        return;
    };
    world.configure_raw(&source);
    // The plugin waits for ever after its cursor; the idle timeout is what ends it.
    let run = world.msgarc(&["run"]).failed();
    assert!(run.stdout.contains("no output for"), "{}", run.stdout);
    let descendant: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while process_alive(descendant) {
        if Instant::now() >= deadline {
            std::fs::write(&release, "").unwrap();
            panic!("the process that the plugin started was left running");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(world.items(), 2);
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
fn the_warn_records_of_a_run_are_counted_in_its_job_run_and_their_text_stays_in_the_log_file() {
    let world = World::new();
    world.write(
        "a.jsonl",
        &[
            item("1", "하나"),
            log("warn", "첨부 하나를 건너뜀"),
            log("info", "읽는 중"),
            item("2", "둘"),
            log("warn", "줄 하나를 건너뜀"),
        ],
    );
    world.msgarc(&["run"]).ok();
    assert_eq!(world.items(), 2);
    assert_eq!(
        world.count("SELECT warnings FROM job_runs WHERE stage = 'ingest'"),
        2
    );
    assert_eq!(
        world.count("SELECT warnings FROM job_runs WHERE stage = 'index'"),
        0
    );
    let said = std::fs::read_to_string(world.data().join("logs/plugin-chat-main.log")).unwrap();
    for line in [
        "[warn] 첨부 하나를 건너뜀",
        "[info] 읽는 중",
        "[warn] 줄 하나를 건너뜀",
    ] {
        assert!(said.contains(line), "{said}");
    }

    world.append("a.jsonl", &[item("3", "셋")]);
    world.msgarc(&["run", "ingest"]).ok();
    assert_eq!(
        world
            .count("SELECT warnings FROM job_runs WHERE stage = 'ingest' ORDER BY id DESC LIMIT 1"),
        0,
        "the next run of the source wrote none"
    );
}

#[test]
fn the_state_folder_is_created_and_is_the_working_directory_unless_the_configuration_names_one() {
    let world = World::new();
    let body = r#"if request["op"] == "describe":
    print(json.dumps({"protocol": 2, "name": "script", "kind": "chat"}))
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
    let start = world.msgarc(&["start"]).failed();
    assert!(start.stderr.contains("not a database"), "{}", start.stderr);
    assert!(
        world
            .msgarc(&["daemon"])
            .failed()
            .stderr
            .contains("database")
    );
    let search = world.command(&["search", "하나"]).output().unwrap();
    assert_eq!(
        search.status.code(),
        Some(3),
        "search asks the daemon, which cannot start"
    );
    assert_eq!(
        std::fs::read(world.data().join("archive.db")).unwrap(),
        garbage
    );
}

#[test]
fn a_second_daemon_is_refused_and_identical_requests_are_merged() {
    let world = World::new();
    world.configure("", &format!("cursor_every = 1\n{}", world.hold_after(2)));
    world.write("a.jsonl", &numbered(0..4));
    world.run_queued(&[]).ok();
    world.wait_for("SELECT count(*) FROM items", |items| items == 1);

    let same_address = world.msgarc(&["daemon"]).failed();
    assert!(
        same_address.stderr.contains("already running"),
        "{}",
        same_address.stderr
    );
    let other_address = world
        .command(&["daemon"])
        .env("MSGARC_CONTROL", format!("{}-2", world.control()))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&other_address.stderr);
    assert_eq!(other_address.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("another msgarc process"), "{stderr}");

    let searching = world.msgarc(&["search", "메시지"]).ok();
    assert_eq!(
        searching.stdout, "(in no text: 메시지)\n",
        "search reads while the daemon writes; nothing is indexed yet"
    );

    // The same request while the first one runs gets the result of the first one. The plugin goes on
    // only after the daemon has logged that the request joined.
    let joining = world.command(&["run", "--wait"]).output_later();
    world.wait_until_logged("joined an identical job");
    world.release();
    let merged = joining.finish().ok();
    assert!(
        merged.stdout.contains("ingest chat-main: 4 items"),
        "{}",
        merged.stdout
    );
    assert_eq!(world.items(), 4);
    assert_eq!(
        world.count("SELECT count(*) FROM job_runs WHERE stage = 'ingest'"),
        1,
        "one job served both"
    );
    assert_eq!(
        world.count("SELECT count(*) FROM job_runs WHERE status != 'ok'"),
        0
    );
}
#[test]
fn a_closed_output_ends_search_quietly() {
    let world = World::new();
    // Long bodies in containers of their own: the hits fill more than a pipe buffer holds.
    let long = "가".repeat(3_000);
    let items: Vec<String> = (0..50)
        .map(|i| {
            serde_json::json!({
                "type": "item", "id": format!("m{i}"), "container": {"id": format!("r{i}")},
                "sender": {"name": "홍길동"}, "ts": "2026-11-27T19:35:00+09:00",
                "text": format!("메시지 {long}")
            })
            .to_string()
        })
        .collect();
    world.write("a.jsonl", &items);
    world.msgarc(&["run"]).ok();
    let mut search = world.command(&["search", "메시지", "--limit", "50"]);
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
fn jsonl_restrictions_reach_the_archive() {
    let world = World::new();
    world.configure("", "restrictions = ['corp']");
    let mut restricted: serde_json::Value = serde_json::from_str(&item("1", "하나")).unwrap();
    restricted["restrictions"] = serde_json::json!(["hr"]);
    world.write("a.jsonl", &[restricted.to_string(), item("2", "둘")]);
    world.msgarc(&["run"]).ok();
    assert_eq!(
        world.count("SELECT restriction_mask FROM sources"),
        world.count("SELECT 1 << id FROM restrictions WHERE name = 'corp'")
    );
    assert_eq!(
        world.count("SELECT restriction_mask FROM items WHERE src_item_id = '1'"),
        world.count("SELECT 1 << id FROM restrictions WHERE name = 'hr'")
    );
    assert_eq!(
        world.count("SELECT restriction_mask FROM items WHERE src_item_id = '2'"),
        0
    );
}

#[test]
fn jsonl_restrictions_that_are_not_a_list_of_names_fail_the_run_before_anything_is_stored() {
    for wrong in ["restrictions = 'corp'", "restrictions = ['corp', 1]"] {
        let world = World::new();
        world.configure("", wrong);
        world.write("a.jsonl", &[item("1", "하나")]);
        assert_run_fails(&world, "exited with code 1", 0);
        let said = std::fs::read_to_string(world.data().join("logs/plugin-chat-main.log")).unwrap();
        assert!(
            said.contains("restrictions must be a list of names"),
            "{wrong}: {said}"
        );

        world.configure("", "restrictions = ['corp']");
        world.msgarc(&["run"]).ok();
        assert_eq!(world.items(), 1, "the list form is read");
        assert_eq!(
            world.count("SELECT restriction_mask FROM sources"),
            world.count("SELECT 1 << id FROM restrictions WHERE name = 'corp'")
        );
    }
}

#[test]
fn a_jsonl_key_it_does_not_know_or_a_value_of_the_wrong_type_fails_every_request_by_name() {
    let world = World::new();
    for (keys, said) in [
        (
            "restriction = ['corp']",
            "unknown field `restriction`, expected one of `path`, `kind`",
        ),
        ("kind = 1", "kind must be text, not 1"),
        (
            "cursor_every = '10'",
            "cursor_every must be a whole number of at least 1, not \"10\"",
        ),
        (
            "cursor_every = 0",
            "cursor_every must be a whole number of at least 1, not 0",
        ),
        (
            "synthetic_ids = 'yes'",
            "synthetic_ids must be true or false, not \"yes\"",
        ),
        ("read = 1", "read must be true or false, not 1"),
        (
            "categories = 'auto/bot'",
            "categories must be a list of tables, not \"auto/bot\"",
        ),
        (
            "categories = [{ category = 'auto/bot', sendr = 'bot' }]",
            "categories: rule 1 has the key \"sendr\"; a rule has category, sender and text",
        ),
        (
            "categories = [{ category = 'auto/bot', sender = 1 }]",
            "categories: rule 1: sender must be text, not 1",
        ),
    ] {
        world.configure("", keys);
        let checked = world.msgarc(&["plugin", "check", "chat-main"]).failed();
        assert!(checked.stdout.is_empty(), "{keys}: {}", checked.stdout);
        let log = std::fs::read_to_string(world.data().join("logs/plugin-chat-main.log")).unwrap();
        let last = log.lines().last().unwrap_or_default();
        assert!(
            last.starts_with("msgarc-plugin-jsonl: [source.config] is not valid: ")
                && last.contains(said),
            "{keys}: {log}"
        );
    }
}

#[test]
fn the_name_restrictions_had_in_protocol_1_is_refused_wherever_it_would_be_ignored() {
    // An item that still says `labels`: ignoring the field would show what it hides.
    let world = World::new();
    world.configure("", "");
    let mut old: serde_json::Value = serde_json::from_str(&item("2", "둘")).unwrap();
    old["labels"] = serde_json::json!(["corp"]);
    world.write("a.jsonl", &[item("1", "하나")]);
    world.msgarc(&["run", "--wait"]).ok();
    world.write("b.jsonl", &[old.to_string()]);
    assert_run_fails(&world, "restrictions", 1);
    // The word inside a text is no field.
    let quoted = item("2", r#"the field \"labels\" is gone"#);
    world.write("b.jsonl", &[quoted]);
    world.msgarc(&["run", "--wait"]).ok();
    assert_eq!(world.items(), 2);

    // The key of the plugin, and the keys of the host.
    let world = World::new();
    world.configure("", "labels = ['corp']");
    world.write("a.jsonl", &[item("1", "하나")]);
    assert_run_fails(&world, "exited with code 1", 0);
    let said = std::fs::read_to_string(world.data().join("logs/plugin-chat-main.log")).unwrap();
    assert!(said.contains("restrictions"), "{said}");
    for old_key in [
        world.source("chat-main", "labels = ['corp']", ""),
        format!(
            "{}[[mcp.scope]]\nname = 'cloud'\nallow_labels = []\n",
            world.source("chat-main", "", "")
        ),
    ] {
        world.stop_daemon();
        world.configure_raw(&old_key);
        let refused = world.msgarc(&["start"]).failed();
        assert!(
            refused.stderr.contains("labels"),
            "the configuration is refused by name: {}",
            refused.stderr
        );
    }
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
    assert!(printed.starts_with("# msgarc plugin protocol, version 2"));
}
