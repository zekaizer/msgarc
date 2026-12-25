//! Control characters in what the archive holds: the lines printed for people show a space for each,
//! so that an item cannot start a line of its own or send an escape sequence to a terminal, and
//! `--json` gives the stored strings as they are.

mod common;

use common::*;
use serde_json::{Value, json};

const CONTAINER: &str = "가족\u{1b}]52;c;aGk=\u{7}방\r\n";
const SENDER: &str = "홍길동\u{1b}[31m\r\u{202e}\u{2066}";
const TITLE: &str = "\u{1b}[2J주간\n보고\u{2028}\u{9b}1m";
const TEXT: &str = "회의 자료\u{200f}\t입니다\u{7f}\r\n42 | 2026-11-27T10:00:00+09:00 | 가짜방 | 가짜 | 가짜 메시지\u{2029}\u{202a}끝\u{2069}\u{200e}";
const REACTION_KEY: &str = "ok\u{1b}[5m";
const REACTOR: &str = "김\n서연\u{202d}";
const NAME: &str = "보고서\u{61c}\u{202e}fdp.exe\u{2067}";
const MIME: &str = "text/plain\u{1b}[8m\n\u{85}";

/// What a line for people must not hold: control characters, line and paragraph separators and the
/// bidirectional controls.
fn forbidden(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{2028}'
                | '\u{2029}'
                | '\u{61c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        )
}

/// The lines of `stdout`, each checked to hold no forbidden character.
#[track_caller]
fn clean_lines(stdout: &str) -> Vec<&str> {
    let body = stdout.strip_suffix('\n').unwrap_or(stdout);
    for c in body.chars().filter(|&c| c != '\n') {
        assert!(!forbidden(c), "{:?} in {stdout:?}", c);
    }
    body.split('\n').collect()
}

fn archive() -> World {
    let world = World::new();
    let record = json!({
        "type": "item", "id": "m1", "container": {"id": "r1", "name": CONTAINER},
        "sender": {"id": "u1", "name": SENDER}, "ts": "2026-11-27T19:35:00+09:00",
        "title": TITLE, "text": TEXT,
        "reactions": [{"key": REACTION_KEY, "sender": {"id": "u7", "name": REACTOR}}],
        "attachments": [{"name": NAME, "mime": MIME, "size": 30}]
    });
    world.write("a.jsonl", &[record.to_string()]);
    world.msgarc(&["run"]).ok();
    world
}

#[test]
fn a_line_for_people_shows_a_space_for_each_control_character_of_the_archive() {
    let world = archive();
    let id = world.count("SELECT id FROM items WHERE src_item_id = 'm1'");
    let shown = " | 가족 ]52;c;aGk= 방 | 홍길동 [31m | [[2J주간 보고 1m] 회의 자료 입니다 42 | 2026-11-27T10:00:00+09:00 | 가짜방 | 가짜 | 가짜 메시지 끝 {ok [5m 1: 김 서연}";

    let search = world.msgarc(&["search", "회의"]).ok().stdout;
    let context = world.msgarc(&["context", &id.to_string()]).ok().stdout;
    for stdout in [&search, &context] {
        let lines = clean_lines(stdout);
        assert_eq!(lines.len(), 1, "{stdout:?}");
        assert!(lines[0].starts_with(&format!("{id} | ")), "{stdout:?}");
        assert!(lines[0].ends_with(shown), "{stdout:?}");
    }

    let named = world.msgarc(&["search", "홍길동"]).ok().stdout;
    assert!(
        clean_lines(&named).contains(&"(in sender names: 홍길동 in 홍길동 [31m)"),
        "{named:?}"
    );

    let attachments = world
        .msgarc(&["attachment", "list", &id.to_string()])
        .ok()
        .stdout;
    let lines = clean_lines(&attachments);
    assert_eq!(lines.len(), 1, "{attachments:?}");
    assert!(
        lines[0].ends_with(
            " | chat-main | 홍길동 [31m | 보고서 fdp.exe | text/plain [8m | 30 | not kept"
        ),
        "{attachments:?}"
    );
}

/// A plugin whose one original is gone, for a reason that holds escape sequences and a line break.
const GONE: &str = r#"
if request["op"] == "describe":
    print(json.dumps({"protocol": 2, "name": "script", "kind": "chat", "capabilities": {"attachments": True}}))
elif request["op"] == "fetch":
    print(json.dumps({"type": "item", "id": "1", "container": {"id": "c"}, "sender": {"name": "n"}, "ts": "2026-11-27T19:35:00+09:00", "text": "t",
                      "attachments": [{"name": "a.bin", "stored": "referenced", "ref": "a"}]}))
    print(json.dumps({"type": "done"}))
else:
    print(json.dumps({"type": "error", "code": "gone", "msg": "\u001b]0;title\u0007\u001b[31mdeleted\r\nerror: forged\u202e"}))
"#;

#[test]
fn an_error_of_the_daemon_shows_a_space_for_each_control_character_of_a_plugin() {
    let world = World::new();
    let Some(source) = python_source(&world, "gone", GONE, "") else {
        return;
    };
    world.configure_raw(&source);
    world.msgarc(&["run"]).ok();
    let id = world.count("SELECT id FROM items WHERE src_item_id = '1'");
    let refused = world
        .msgarc(&[
            "attachment",
            "get",
            &id.to_string(),
            "0",
            "--out",
            world.dir.path().to_str().unwrap(),
        ])
        .failed();
    assert_eq!(
        refused.stderr,
        "error: the original is gone: ]0;title [31mdeleted error: forged\n"
    );
}

/// What a plugin or an endpoint writes into an error: escape sequences, a line break and a
/// bidirectional control.
const FORGED: &str = "\u{1b}]0;title\u{7}\u{1b}[31mbad\r\nerror: forged\u{202e}";
const FORGED_SHOWN: &str = "]0;title [31mbad error: forged";

/// The one line of `lines` that starts with `start`, which holds `FORGED` as it is shown.
#[track_caller]
fn shows_forged(lines: &[&str], start: &str) {
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with(start) && line.contains(FORGED_SHOWN)),
        "no line {start:?}...{FORGED_SHOWN:?} in {lines:?}"
    );
}

#[test]
fn the_error_of_a_run_shows_a_space_for_each_control_character_of_a_plugin() {
    let world = World::new();
    // The host's message names the type it does not know as written.
    world.write("a.jsonl", &[json!({ "type": FORGED }).to_string()]);
    let run = world.msgarc(&["run"]).failed();
    shows_forged(
        &clean_lines(&run.stdout),
        "ingest chat-main: failed, 0 items kept: ",
    );
    let status = world.msgarc(&["status"]).ok().stdout;
    shows_forged(&clean_lines(&status), "last: ingest chat-main failed ");
    let checked = world
        .msgarc(&["plugin", "check", "chat-main", "--fetch"])
        .failed();
    shows_forged(&clean_lines(&checked.stderr), "error: ");
}

#[test]
fn the_error_of_the_embed_stage_shows_nothing_of_the_answer_of_the_endpoint() {
    let fake = FakeEmbedder::start();
    fake.refuse_with(FORGED);
    let world = World::new();
    world.configure_raw(&format!(
        "{}\n{}",
        world.source("chat-main", "", ""),
        fake.section("")
    ));
    world.write("a.jsonl", &[item("1", "하나")]);
    let run = world.msgarc(&["run"]).failed();
    let status = world.msgarc(&["status"]).ok().stdout;
    let refused = format!("(401) with an answer of {} bytes", FORGED.len());
    for (lines, start) in [
        (
            clean_lines(&run.stdout),
            "embed: failed, 0 chunks embedded: ",
        ),
        (clean_lines(&status), "last: embed failed "),
    ] {
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with(start) && line.contains(&refused)),
            "no line {start:?}...{refused:?} in {lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("forged")),
            "{lines:?}"
        );
    }
}

#[test]
fn json_gives_the_strings_of_the_archive_as_they_are_stored() {
    let world = archive();
    let id = world.count("SELECT id FROM items WHERE src_item_id = 'm1'");
    let value = |args: &[&str]| -> Value {
        let stdout = world.msgarc(args).ok().stdout;
        assert_eq!(stdout.lines().count(), 1, "{stdout:?}");
        serde_json::from_str(&stdout).unwrap()
    };
    let stored = |line: &Value| {
        assert_eq!(line["title"], TITLE, "{line}");
        assert_eq!(line["sender"], SENDER, "{line}");
        assert_eq!(line["text"], TEXT, "{line}");
        assert_eq!(line["reactions"][0]["key"], REACTION_KEY, "{line}");
        assert_eq!(line["reactions"][0]["by"], json!([REACTOR]), "{line}");
        assert_eq!(line["attachments"], json!([NAME]), "{line}");
    };

    let found = value(&["search", "회의", "--json"]);
    assert_eq!(found["hits"][0]["container"]["name"], CONTAINER, "{found}");
    stored(&found["hits"][0]["lines"][0]);

    let around = value(&["context", &id.to_string(), "--json"]);
    assert_eq!(around["container"]["name"], CONTAINER, "{around}");
    stored(&around["items"][0]);

    let listed = value(&["attachment", "list", &id.to_string(), "--json"]);
    let row = &listed["attachments"][0];
    assert_eq!(
        (
            &row["name"],
            &row["mime"],
            &row["sender"],
            &row["container"],
            &row["title"]
        ),
        (
            &json!(NAME),
            &json!(MIME),
            &json!(SENDER),
            &json!(CONTAINER),
            &json!(TITLE)
        ),
        "{listed}"
    );
}
