//! ADR 0008: attachments as the CLI shows them, with originals that `msgarc-plugin-jsonl` reads from
//! the source's folder.

mod common;

use std::time::{Duration, Instant};

use common::*;
use serde_json::{Value, json};

const PDF: &[u8] = b"%PDF-1.4\nsynthetic\n";
const PNG: &[u8] = b"\x89PNG synthetic";

fn hash(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

fn mail(id: &str, sender: &str, at: &str, attachments: Value) -> String {
    json!({
        "type": "item", "id": id, "container": {"id": format!("t-{id}"), "name": format!("제목 {id}")},
        "sender": {"name": sender}, "ts": format!("2026-11-{at}:00+09:00"), "title": format!("제목 {id}"),
        "text": "첨부 확인 부탁드립니다", "folder": "INBOX", "attachments": attachments
    })
    .to_string()
}

/// Item 1 (Kim): plan.pdf with a hash, logo.png inline. Item 2 (Park): 회의록.hwp without an
/// original. Item 3 (Shop): missing.bin, whose file does not exist, and escape.txt, whose `ref`
/// leaves the source's folder.
fn archive() -> World {
    let world = World::new();
    let files = world.input().join("files");
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("plan.pdf"), PDF).unwrap();
    std::fs::write(files.join("logo.png"), PNG).unwrap();
    std::fs::write(world.dir.path().join("secret.txt"), b"outside the source").unwrap();
    world.write(
        "a.jsonl",
        &[
            mail(
                "m1",
                "Kim Minsu",
                "27T09:00",
                json!([
                    {"name": "plan.pdf", "mime": "application/pdf", "size": PDF.len(), "stored": "referenced",
                     "ref": "files/plan.pdf", "hash": hash(PDF)},
                    {"name": "logo.png", "mime": "image/png", "size": PNG.len(), "stored": "referenced",
                     "ref": "files/logo.png", "inline": true, "content_id": "logo@example.com"}
                ]),
            ),
            mail(
                "m2",
                "Park Jiyoung",
                "27T10:00",
                json!([{"name": "회의록.hwp", "mime": "application/x-hwp", "size": 30}]),
            ),
            mail(
                "m3",
                "Shop News",
                // Two days on: after the end of the 27th in every time zone, as m1 is before it.
                "29T09:00",
                json!([
                    {"name": "missing.bin", "stored": "referenced", "ref": "files/missing.bin"},
                    {"name": "escape.txt", "stored": "referenced", "ref": "../secret.txt"}
                ]),
            ),
        ],
    );
    world.msgarc(&["run"]).ok();
    world
}

/// An instant as the CLI prints it: in the time zone of this machine, which is the daemon's.
fn local(instant: &str) -> String {
    instant
        .parse::<jiff::Timestamp>()
        .unwrap()
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .strftime("%Y-%m-%dT%H:%M:%S%:z")
        .to_string()
}

fn rows(stdout: &str) -> Vec<Value> {
    serde_json::from_str::<Value>(stdout).unwrap()["attachments"]
        .as_array()
        .unwrap()
        .clone()
}

fn names(stdout: &str) -> Vec<String> {
    rows(stdout)
        .iter()
        .map(|row| row["name"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn attachments_are_listed_and_found_by_item_and_file_conditions() {
    let world = archive();
    let find = |args: &[&str]| {
        let mut all = vec!["attachment", "find", "--json"];
        all.extend_from_slice(args);
        names(&world.msgarc(&all).ok().stdout)
    };
    assert_eq!(
        find(&[]),
        [
            "missing.bin",
            "escape.txt",
            "회의록.hwp",
            "plan.pdf",
            "logo.png"
        ]
    );
    assert_eq!(find(&["--sender", "kim"]), ["plan.pdf", "logo.png"]);
    assert_eq!(find(&["--name", "회의"]), ["회의록.hwp"]);
    assert_eq!(find(&["--mime", "image/"]), ["logo.png"]);
    assert_eq!(find(&["--inline"]), ["logo.png"]);
    assert_eq!(
        find(&["--stored", "--to", "2026-11-27"]),
        ["plan.pdf", "logo.png"]
    );
    assert_eq!(
        find(&["--item", "2", "--item", "3", "--limit", "2"]).len(),
        2
    );
    assert_eq!(find(&["--source", "nowhere"]), [""; 0]);
    assert_eq!(find(&["--min-size", "20"]), ["회의록.hwp"]);

    let listed = world.msgarc(&["attachment", "list", "1", "--json"]).ok();
    assert_eq!(
        rows(&listed.stdout)[0],
        json!({"item_id": 1, "pos": 0, "name": "plan.pdf", "mime": "application/pdf", "size": PDF.len(),
               "stored": "referenced", "hash": hash(PDF), "source": "chat-main",
               "ts": local("2026-11-27T09:00:00+09:00"), "container": "제목 m1", "sender": "Kim Minsu", "title": "제목 m1", "folder": "INBOX"})
    );
    let lines = world.msgarc(&["attachment", "list", "1"]).ok().stdout;
    assert_eq!(lines.lines().count(), 2, "{lines}");
    assert!(
        lines.lines().next().unwrap().starts_with("1 | 0 | ")
            && lines.contains("plan.pdf")
            && lines.contains("application/pdf")
            && lines.contains("referenced"),
        "{lines}"
    );
    assert!(
        !lines.contains("files/plan.pdf"),
        "a ref is the plugin's own: {lines}"
    );

    let bad = world.msgarc(&["attachment", "find", "--from", "someday"]);
    assert_eq!(bad.code, Some(2), "a bad argument: {}", bad.stderr);
    assert!(bad.stderr.contains("is not a date"), "{}", bad.stderr);
}

#[test]
fn r46_search_finds_an_item_by_a_part_of_an_attachment_name() {
    let world = archive();
    let found = world.msgarc(&["search", "회의록"]).ok().stdout;
    assert!(
        found.starts_with("2 | ") && found.contains("Park Jiyoung"),
        "{found}"
    );
    assert_eq!(found.lines().count(), 1, "{found}");
    let inline = world.msgarc(&["search", "logo"]).ok().stdout;
    assert!(
        inline.starts_with("1 | ") && inline.lines().count() == 1,
        "an inline attachment is found as well: {inline}"
    );
}

#[test]
fn an_original_is_written_to_a_file_after_it_was_checked() {
    let world = archive();
    let out = world.dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let get = |item: &str, pos: &str| {
        world.msgarc(&[
            "attachment",
            "get",
            item,
            pos,
            "--out",
            out.to_str().unwrap(),
        ])
    };

    let got = get("1", "0").ok();
    assert_eq!(std::fs::read(out.join("plan.pdf")).unwrap(), PDF);
    assert!(
        got.stdout.contains("plan.pdf") && got.stdout.contains(&PDF.len().to_string()),
        "{}",
        got.stdout
    );
    let again = get("1", "0").failed();
    assert!(again.stderr.contains("already exists"), "{}", again.stderr);

    // Without a hash the size alone is compared.
    get("1", "1").ok();
    assert_eq!(std::fs::read(out.join("logo.png")).unwrap(), PNG);

    for (item, pos, expected) in [
        ("2", "0", "is not kept"),
        ("1", "7", "item 1 has no attachment 7"),
        ("99", "0", "there is no item with id 99"),
        ("3", "0", "the original is gone"),
    ] {
        let refused = get(item, pos).failed();
        assert!(
            refused.stderr.contains(expected),
            "{item}.{pos}: {}",
            refused.stderr
        );
    }
    let escaped = get("3", "1").failed();
    assert!(
        !escaped.stderr.contains("outside the source") && !out.join("escape.txt").exists(),
        "a ref does not lead out of the source's folder: {}",
        escaped.stderr
    );

    // The file changed after the ingest: what the plugin sends is no longer what the item describes.
    std::fs::remove_file(out.join("plan.pdf")).unwrap();
    let mut other = PDF.to_vec();
    other[5] = b'9';
    std::fs::write(world.input().join("files/plan.pdf"), &other).unwrap();
    let changed = get("1", "0").failed();
    assert!(changed.stderr.contains("other bytes"), "{}", changed.stderr);
    assert_eq!(
        std::fs::read_dir(&out).unwrap().count(),
        1,
        "only logo.png is there"
    );
}

#[test]
fn check_reads_every_kept_original_and_reports_what_it_cannot_read() {
    let world = archive();
    let report = world.msgarc(&["attachment", "check", "--json"]).failed();
    let report: Value = serde_json::from_str(&report.stdout).unwrap();
    assert_eq!(report["checked"], 4);
    assert_eq!(report["ok"], 2);
    let problems: Vec<(i64, i64, &str)> = report["problems"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            (
                p["item_id"].as_i64().unwrap(),
                p["pos"].as_i64().unwrap(),
                p["problem"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(problems, [(3, 0, "gone"), (3, 1, "failed")]);

    let fine = world.msgarc(&["attachment", "check", "--item", "1"]).ok();
    assert!(fine.stdout.contains("2 checked, 2 ok"), "{}", fine.stdout);

    std::fs::write(world.input().join("files/plan.pdf"), b"short").unwrap();
    let changed = world
        .msgarc(&["attachment", "check", "--item", "1"])
        .failed();
    assert!(
        changed.stdout.contains("1 | 0 | plan.pdf | changed")
            && changed.stdout.contains("2 checked, 1 ok"),
        "{}",
        changed.stdout
    );
}

#[test]
fn an_original_needs_its_source_in_the_configuration_and_a_plugin_that_hands_it_out() {
    let world = archive();
    let out = world.dir.path().to_str().unwrap().to_string();
    // A disabled source no longer ingests; its originals are still read.
    world.configure("enabled = false", "");
    world.ensure_daemon();
    world
        .msgarc(&["attachment", "get", "1", "0", "--out", &out])
        .ok();

    world.configure_raw(&world.source("other", "", ""));
    world.ensure_daemon();
    let removed = world
        .msgarc(&["attachment", "get", "1", "1", "--out", &out])
        .failed();
    assert!(
        removed
            .stderr
            .contains("source \"chat-main\" is not in the configuration"),
        "{}",
        removed.stderr
    );
}

#[test]
fn the_daemon_must_run_and_every_request_leaves_an_audit_line() {
    let world = archive();
    world.msgarc(&["attachment", "find"]).ok();
    world
        .msgarc(&[
            "attachment",
            "get",
            "1",
            "0",
            "--out",
            world.dir.path().to_str().unwrap(),
        ])
        .ok();
    world
        .msgarc(&[
            "attachment",
            "get",
            "3",
            "0",
            "--out",
            world.dir.path().to_str().unwrap(),
        ])
        .failed();
    world.msgarc(&["attachment", "check", "--item", "1"]).ok();
    let audit = std::fs::read_to_string(world.data().join("logs/audit.log")).unwrap();
    for line in [
        "via=cli scope=(unrestricted) tool=attachment_find results=5",
        "via=cli scope=(unrestricted) tool=attachment_get results=1",
        "via=cli scope=(unrestricted) tool=attachment_get error=gone",
        "via=cli scope=(unrestricted) tool=attachment_check results=2",
    ] {
        assert!(audit.contains(line), "{line}\n{audit}");
    }
    assert!(
        !audit.contains("plan.pdf"),
        "no file name in the audit log: {audit}"
    );

    world.stop_daemon();
    let stopped = world.msgarc(&["attachment", "find"]);
    assert_eq!(stopped.code, Some(3), "{}", stopped.stderr);
}

#[test]
fn an_empty_original_and_one_of_several_data_lines_arrive_whole() {
    let world = World::new();
    let files = world.input().join("files");
    std::fs::create_dir_all(&files).unwrap();
    // Many data lines of the plugin, and not a multiple of their size.
    let large: Vec<u8> = (0..7 * 1024 * 1024 + 5).map(|i| (i % 251) as u8).collect();
    std::fs::write(files.join("large.bin"), &large).unwrap();
    std::fs::write(files.join("empty.txt"), b"").unwrap();
    world.write(
        "a.jsonl",
        &[mail(
            "m1",
            "Kim",
            "27T09:00",
            json!([
                {"name": "large.bin", "size": large.len(), "stored": "referenced", "ref": "files/large.bin", "hash": hash(&large)},
                {"name": "empty.txt", "size": 0, "stored": "referenced", "ref": "files/empty.txt", "hash": hash(b"")}
            ]),
        )],
    );
    world.msgarc(&["run"]).ok();
    let out = world.dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    for pos in ["0", "1"] {
        world
            .msgarc(&[
                "attachment",
                "get",
                "1",
                pos,
                "--out",
                out.to_str().unwrap(),
            ])
            .ok();
    }
    assert!(std::fs::read(out.join("large.bin")).unwrap() == large);
    assert_eq!(std::fs::read(out.join("empty.txt")).unwrap(), b"");
    world.msgarc(&["attachment", "check"]).ok();
}

/// A plugin whose `attachment` answer breaks the contract in the way its `ref` names.
const BROKEN: &str = r#"
if request["op"] == "describe":
    print(json.dumps({"protocol": 2, "name": "script", "kind": "chat", "capabilities": {"attachments": request["config"].get("hands_out", True)}}))
elif request["op"] == "fetch":
    refs = ["after-done", "not-base64", "no-done", "exits", "two-errors", "unknown-type"]
    print(json.dumps({"type": "item", "id": "1", "container": {"id": "c"}, "sender": {"name": "n"}, "ts": "2026-11-27T19:35:00+09:00", "text": "t",
                      "attachments": [{"name": r + ".bin", "stored": "referenced", "ref": r} for r in refs]}))
    print(json.dumps({"type": "done"}))
else:
    how = request["ref"]
    data = json.dumps({"type": "data", "base64": "aGVsbG8="})
    done = json.dumps({"type": "done"})
    if how == "after-done":
        print(data); print(done); print(data)
    elif how == "not-base64":
        print(json.dumps({"type": "data", "base64": "not base64!"})); print(done)
    elif how == "no-done":
        print(data)
    elif how == "exits":
        print(data); print(done); sys.stdout.flush(); sys.exit(4)
    elif how == "two-errors":
        error = json.dumps({"type": "error", "code": "gone", "msg": "x"})
        print(error); print(error)
    else:
        print(json.dumps({"type": "item"}))
"#;

#[test]
fn an_answer_that_breaks_the_contract_writes_no_file() {
    let world = World::new();
    let Some(source) = python_source(&world, "broken", BROKEN, "") else {
        return;
    };
    world.configure_raw(&source);
    world.msgarc(&["run"]).ok();
    let out = world.dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    for pos in 0..6 {
        let run = world
            .msgarc(&[
                "attachment",
                "get",
                "1",
                &pos.to_string(),
                "--out",
                out.to_str().unwrap(),
            ])
            .failed();
        assert!(!run.stderr.is_empty());
        assert_eq!(
            std::fs::read_dir(&out).unwrap().count(),
            0,
            "attachment {pos}: {}",
            run.stderr
        );
    }
    let report = world.msgarc(&["attachment", "check", "--json"]).failed();
    let report: Value = serde_json::from_str(&report.stdout).unwrap();
    assert_eq!(
        (report["checked"].as_i64(), report["ok"].as_i64()),
        (Some(6), Some(0))
    );
}

/// A plugin that, asked for an original, writes its pid to the file `pid` of its config and sends
/// nothing for two minutes.
const SILENT: &str = r#"
if request["op"] == "describe":
    print(json.dumps({"protocol": 2, "name": "script", "kind": "chat", "capabilities": {"attachments": True}}))
elif request["op"] == "fetch":
    print(json.dumps({"type": "item", "id": "1", "container": {"id": "c"}, "sender": {"name": "n"}, "ts": "2026-11-27T19:35:00+09:00", "text": "t",
                      "attachments": [{"name": "big.bin", "stored": "referenced", "ref": "big"}]}))
    print(json.dumps({"type": "done"}))
else:
    pid = request["config"]["pid"]
    open(pid + ".tmp", "w").write(str(os.getpid()))
    os.replace(pid + ".tmp", pid)
    time.sleep(120)
"#;

#[test]
fn the_plugin_that_reads_an_original_is_ended_when_the_daemon_stops() {
    let world = World::new();
    let pid_file = world.dir.path().join("plugin.pid");
    let keys = format!("[source.config]\npid = {}\n", literal(&pid_file));
    let Some(source) = python_source(&world, "silent", SILENT, &keys) else {
        return;
    };
    world.configure_raw(&source);
    world.msgarc(&["run"]).ok();
    let out = world.dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let mut get = world.spawn(&[
        "attachment",
        "get",
        "1",
        "0",
        "--out",
        out.to_str().unwrap(),
    ]);
    // The plugin renames a complete file into place, so the file is whole once it exists.
    let deadline = Instant::now() + Duration::from_secs(60);
    while !pid_file.exists() {
        assert!(
            Instant::now() < deadline,
            "the plugin did not write its pid"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let plugin: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();

    world.stop_daemon();
    let deadline = Instant::now() + Duration::from_secs(10);
    while process_alive(plugin) {
        assert!(Instant::now() < deadline, "the plugin was left running");
        std::thread::sleep(Duration::from_millis(20));
    }
    get.wait().unwrap();
    assert_eq!(
        std::fs::read_dir(&out).unwrap().count(),
        0,
        "nothing is left of the file"
    );
}

#[test]
fn a_plugin_that_hands_out_no_originals_is_not_asked() {
    let world = World::new();
    let Some(source) = python_source(
        &world,
        "broken",
        BROKEN,
        "[source.config]\nhands_out = false\n",
    ) else {
        return;
    };
    world.configure_raw(&source);
    world.msgarc(&["run"]).ok();
    let refused = world
        .msgarc(&[
            "attachment",
            "get",
            "1",
            "0",
            "--out",
            world.dir.path().to_str().unwrap(),
        ])
        .failed();
    assert!(
        refused.stderr.contains("hands out no originals"),
        "{}",
        refused.stderr
    );
}

#[test]
fn the_jsonl_plugin_sends_an_original_in_lines_of_bounded_size() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let bytes: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(dir.path().join("big.bin"), &bytes).unwrap();
    let request = json!({"protocol": 2, "op": "attachment", "source": "s", "cursor": null,
                         "state_dir": dir.path(), "config": {"path": dir.path()}, "ref": "big.bin"});
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_msgarc-plugin-jsonl"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.take().unwrap(), "{request}").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let records: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.last().unwrap(), &json!({"type": "done"}));
    let lines: Vec<usize> = records
        .iter()
        .filter(|record| record["type"] == "data")
        .map(|record| record["base64"].as_str().unwrap().len())
        .collect();
    assert!(lines.iter().all(|len| *len <= 65_536), "{lines:?}");
    assert!(lines.len() >= 7, "{lines:?}");
}
