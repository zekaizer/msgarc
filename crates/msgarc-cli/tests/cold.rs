//! ADR 0021: cold sources through the daemon, with texts that `msgarc-plugin-jsonl` reads again.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use common::*;
use msgarc_core::cold::{ID_SPAN, Texts};
use msgarc_core::config::Config;
use msgarc_core::plugin::ProcessPlugin;
use serde_json::{Value, json};

const REPORT: &[u8] = b"synthetic report";

fn mail(id: &str, at: &str, sender: &str, title: &str, text: &str) -> String {
    json!({"type": "item", "id": id, "container": {"id": "t1", "name": title}, "sender": {"name": sender},
           "ts": format!("2025-03-{at}T10:00:00+09:00"), "title": title, "text": text,
           "attachments": if id == "m1" { json!([{"name": "report.txt", "size": REPORT.len(), "stored": "referenced", "ref": "report.txt"}]) } else { json!([]) }})
    .to_string()
}

/// The source `old` is cold, and `chat-main` has one item of its own.
fn world(old_keys: &str, old_plugin: &str) -> World {
    let world = World::new();
    let hot = world.dir.path().join("hot");
    std::fs::create_dir(&hot).unwrap();
    let line = mail("h1", "20", "이영희", "회의", "견적서 검토 회의입니다");
    std::fs::write(hot.join("a.jsonl"), line + "\n").unwrap();
    world.write(
        "a.jsonl",
        &[
            mail("m1", "01", "홍길동", "견적", "내일까지 견적서 부탁드립니다"),
            mail("m2", "02", "이영희", "견적", "견적서 첨부합니다"),
        ],
    );
    std::fs::write(world.input().join("report.txt"), REPORT).unwrap();
    let jsonl = literal(std::path::Path::new(env!(
        "CARGO_BIN_EXE_msgarc-plugin-jsonl"
    )));
    world.configure_raw(&format!(
        "{}\n[[source]]\nname = 'chat-main'\nplugin = {jsonl}\n[source.config]\npath = {}\n{}",
        world.source(
            "old",
            &format!("cold = true\n{old_keys}"),
            &format!("read = true\nkind = 'email'\n{old_plugin}")
        ),
        literal(&hot),
        "[[mcp.scope]]\nname = 'cloud'\n",
    ));
    world.msgarc(&["run"]).ok();
    world
}

fn search(world: &World, args: &[&str]) -> Value {
    let mut all = vec!["search", "--json"];
    all.extend(args);
    serde_json::from_str(&world.msgarc(&all).ok().stdout).unwrap()
}

fn audit(world: &World) -> String {
    std::fs::read_to_string(world.data().join("logs").join("audit.log")).unwrap()
}

#[test]
fn r53_r54_a_cold_source_is_searched_by_name_with_the_texts_of_its_files() {
    let world = world("", "");
    assert_eq!(world.items(), 1, "only the item of chat-main");
    let everywhere = search(&world, &["견적서"]);
    assert_eq!(everywhere["hits"].as_array().unwrap().len(), 1);
    assert_eq!(everywhere["cold"], json!([{"source": "old", "up_to": 2}]));
    assert!(!audit(&world).contains("read="), "no plugin started");

    let named = search(&world, &["견적서", "--source", "old", "--order", "oldest"]);
    let texts: Vec<&str> = named["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["lines"][0]["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["내일까지 견적서 부탁드립니다", "견적서 첨부합니다"]);
    assert_eq!(named["matches"], json!({"total": 2}));
    assert!(
        audit(&world).contains("tool=search results=2 read=2"),
        "{}",
        audit(&world)
    );

    // The text comes from the file as it is now.
    world.write(
        "a.jsonl",
        &[mail("m2", "02", "이영희", "견적", "견적서 최종본")],
    );
    let id = (ID_SPAN + 2).to_string();
    let context = world.msgarc(&["context", &id, "--json"]).ok().stdout;
    let context: Value = serde_json::from_str(&context).unwrap();
    assert_eq!(context["items"][0]["text_unavailable"], true, "m1 is gone");
    assert_eq!(context["items"][1]["text"], "견적서 최종본");
    let printed = world
        .msgarc(&["search", "견적서", "--source", "old"])
        .ok()
        .stdout;
    assert!(printed.contains("(text not readable now)"), "{printed}");
    let hint = world.msgarc(&["search", "견적서"]).ok().stdout;
    assert!(
        hint.contains("(up to 2 more in the cold source old: search it with --source old)"),
        "{hint}"
    );
}

#[test]
fn r55_a_plugin_that_ends_early_leaves_the_texts_after_it_out() {
    let world = world("", "");
    world.configure_raw(&world.source(
        "old",
        "cold = true",
        "read = true\nkind = 'email'\nfail_after_records = 1",
    ));
    let found = search(&world, &["--source", "old", "--order", "oldest"]);
    let line = |hit: usize| found["hits"][hit]["lines"][0].clone();
    assert_eq!(line(0)["text"], "내일까지 견적서 부탁드립니다");
    assert_eq!(line(1)["text_unavailable"], true);
    assert_eq!(line(1)["title"], "견적");
    let log = std::fs::read_to_string(world.data().join("logs/plugin-old.log")).unwrap();
    assert!(log.contains("[error] read:"), "{log}");
}

#[test]
fn a_plugin_that_does_not_answer_is_ended_at_the_limit() {
    let world = world("", "");
    world.configure_raw(&world.source(
        "old",
        "cold = true",
        "read = true\nkind = 'email'\nhold_after_records = 0",
    ));
    let config = Config::load(&world.dir.path().join("config/msgarc/config.toml")).unwrap();
    let plugin = ProcessPlugin::for_source(&config, &config.sources[0]).unwrap();
    let mut texts = plugin.texts(Duration::from_millis(300));
    assert_eq!(texts.text("m1"), None);
    assert_eq!(texts.text("m2"), None, "and is not started again");
}

#[test]
fn a_plugin_that_reads_texts_is_asked_nothing_more_once_its_cancel_flag_is_set() {
    let world = world("", "");
    world.configure_raw(&world.source("old", "cold = true", "read = true\nkind = 'email'"));
    let config = Config::load(&world.dir.path().join("config/msgarc/config.toml")).unwrap();
    let stop = AtomicBool::new(false);
    let plugin = ProcessPlugin::for_source(&config, &config.sources[0])
        .unwrap()
        .cancelled_by(&stop);
    let mut texts = plugin.texts(Duration::from_secs(60));
    assert_eq!(
        texts.text("m1").as_deref(),
        Some("내일까지 견적서 부탁드립니다")
    );
    stop.store(true, Ordering::Relaxed);
    assert_eq!(texts.text("m2"), None);
}

/// A plugin that answers `read` with the text `text of <ref>`, as `answer` of its configuration
/// says: `without` writes no ref, `wrong` another ref, and `twice` the ref asked, two times.
const READS: &str = r#"
if request["op"] == "describe":
    print(json.dumps({"protocol": 2, "name": "script", "kind": "email", "capabilities": {"read": True}}))
    sys.exit(0)
answer = request["config"]["answer"]
for line in iter(sys.stdin.readline, ""):
    asked = json.loads(line)["ref"]
    text = {"type": "text", "text": "text of " + asked}
    if answer == "wrong":
        text["ref"] = "other"
    elif answer == "twice":
        text["ref"] = asked
    print(json.dumps(text), flush=True)
    if answer == "twice":
        print(json.dumps(text), flush=True)
"#;

/// The texts of m1, m2 and m3 that the plugin `READS` gives, and its log. None without Python.
fn read_three(answer: &str) -> Option<(Vec<Option<String>>, String)> {
    let world = World::new();
    let keys = format!("[source.config]\nanswer = '{answer}'\n");
    let Some(source) = python_source(&world, "reads", READS, &keys) else {
        eprintln!("skipped: no Python interpreter in PATH");
        return None;
    };
    world.configure_raw(&source);
    let config = Config::load(&world.dir.path().join("config/msgarc/config.toml")).unwrap();
    let plugin = ProcessPlugin::for_source(&config, &config.sources[0]).unwrap();
    let mut texts = plugin.texts(Duration::from_secs(60));
    let read = ["m1", "m2", "m3"].map(|reference| texts.text(reference));
    drop(texts);
    let log = std::fs::read_to_string(world.data().join("logs/plugin-reads.log")).unwrap();
    Some((read.to_vec(), log))
}

#[test]
fn r55_an_answer_for_another_ref_ends_the_read() {
    let Some((texts, log)) = read_three("wrong") else {
        return;
    };
    assert_eq!(texts, [None, None, None]);
    assert!(
        log.contains("[error] read: the answer is for another ref"),
        "{log}"
    );
}

#[test]
fn r55_a_second_answer_for_one_ref_ends_the_read_at_the_next_ref() {
    let Some((texts, log)) = read_three("twice") else {
        return;
    };
    assert_eq!(texts, [Some("text of m1".to_string()), None, None]);
    assert!(
        log.contains("[error] read: the answer is for another ref"),
        "{log}"
    );
}

#[test]
fn an_answer_without_a_ref_answers_the_ref_asked_last() {
    let Some((texts, _)) = read_three("without") else {
        return;
    };
    let expected = ["m1", "m2", "m3"].map(|reference| Some(format!("text of {reference}")));
    assert_eq!(texts, expected);
}

#[test]
fn the_jsonl_plugin_answers_each_ref_with_the_ref() {
    use std::io::Write;
    let world = World::new();
    world.write(
        "a.jsonl",
        &[mail("m2", "02", "이영희", "견적", "견적서 첨부합니다")],
    );
    let request = json!({"protocol": 2, "op": "read", "source": "old", "cursor": null,
                         "state_dir": world.dir.path(), "config": {"path": world.input(), "read": true}});
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_msgarc-plugin-jsonl"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for line in [request, json!({"ref": "m2"}), json!({"ref": "m9"})] {
        writeln!(stdin, "{line}").unwrap();
    }
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let answers: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        answers,
        [
            json!({"type": "text", "text": "견적서 첨부합니다", "ref": "m2"}),
            json!({"type": "error", "code": "gone", "msg": "no line has this id", "ref": "m9"})
        ]
    );
}

#[test]
fn r26_a_scope_learns_nothing_of_a_cold_source_it_does_not_see() {
    let world = world("restrictions = ['corp']", "");
    let answer = |request: Value| {
        let lines = [
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}}),
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": request}),
        ];
        mcp(&world, &lines)
    };
    let found = answer(json!({"name": "search", "arguments": {"query": "견적서"}}));
    assert!(found.contains("견적서 검토 회의입니다"), "{found}");
    assert!(!found.contains("old"), "{found}");
    let sources = answer(json!({"name": "sources", "arguments": {}}));
    assert!(
        sources.contains("chat-main") && !sources.contains("old"),
        "{sources}"
    );
    let context = answer(json!({"name": "context", "arguments": {"item_id": ID_SPAN + 1}}));
    assert!(
        context.contains(&format!("there is no item with id {}", ID_SPAN + 1)),
        "{context}"
    );
    let named =
        answer(json!({"name": "search", "arguments": {"query": "견적서", "source": "old"}}));
    assert!(named.contains("there is no source named"), "{named}");
}

/// The answer to the last of `lines` from `msgarc mcp` in the scope `cloud`.
fn mcp(world: &World, lines: &[Value]) -> String {
    use std::io::{BufRead, Write};
    let mut child = world
        .command(&["mcp", "--scope", "cloud"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for line in lines {
        writeln!(stdin, "{line}").unwrap();
    }
    let answers = std::io::BufReader::new(child.stdout.take().unwrap());
    let answer = answers
        .lines()
        .map(|line| line.unwrap())
        .find(|line| line.contains("\"id\":2"))
        .unwrap();
    drop(stdin);
    child.wait().unwrap();
    answer
}

#[test]
fn r35_attachments_of_a_cold_source_are_found_and_read_and_its_items_not_removed() {
    let world = world("", "");
    let out = world.dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let found = world
        .msgarc(&["attachment", "find", "--source", "old", "--json"])
        .ok()
        .stdout;
    let item = (ID_SPAN + 1).to_string();
    assert!(
        found.contains(&item) && found.contains("report.txt"),
        "{found}"
    );
    world
        .msgarc(&[
            "attachment",
            "get",
            &item,
            "0",
            "--out",
            out.to_str().unwrap(),
        ])
        .ok();
    assert_eq!(std::fs::read(out.join("report.txt")).unwrap(), REPORT);

    for selection in [["--source", "old"], ["--container", &item]] {
        let mut args = vec!["prune", "items", "--reason", "test"];
        args.extend(selection);
        let refused = world.msgarc(&args);
        assert_ne!(refused.code, Some(0));
        assert!(
            refused.stderr.contains("cold source cannot be removed"),
            "{}",
            refused.stderr
        );
    }
}

#[test]
fn a_source_does_not_change_between_cold_and_hot() {
    let world = world("", "");
    world.configure_raw(&world.source("old", "", "read = true\nkind = 'email'"));
    let run = world.msgarc(&["run"]);
    assert_ne!(run.code, Some(0));
    assert!(
        format!("{}{}", run.stdout, run.stderr).contains("is cold"),
        "{}{}",
        run.stdout,
        run.stderr
    );
    assert_eq!(world.items(), 1);
}
