//! Phase 4: chunking, embedding, model change detection and hybrid search, against a fake endpoint.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;

use common::*;
use serde_json::{Value, json};

/// A world whose configuration has `source_keys` on its source and `extra` after it.
fn configured(world: &World, source_keys: &str, extra: &str) {
    world.configure_raw(&format!(
        "{}\n{extra}",
        world.source("chat-main", source_keys, "")
    ));
}

/// Items an hour apart: each is a session and a chunk of its own.
fn hourly(texts: &[&str]) -> Vec<String> {
    texts
        .iter()
        .enumerate()
        .map(|(i, text)| timed(&format!("m{i}"), &format!("{:02}:00", 8 + i), text))
        .collect()
}

/// One `search` call through `msgarc mcp`, in the stdio default scope.
fn mcp_search(world: &World, arguments: Value) -> Value {
    let mut child = world
        .command(&["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "0"},
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": "search", "arguments": arguments, "_meta": meta}});
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{request}").unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    drop(stdin);
    child.wait().unwrap();
    let response: Value = serde_json::from_str(&line).unwrap();
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert_ne!(response["result"]["isError"], json!(true), "{text}");
    serde_json::from_str(text).unwrap()
}

fn anchors(world: &World, result: &Value) -> Vec<String> {
    let db = world.db();
    result["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| {
            db.query_row(
                "SELECT text FROM items WHERE id = ?1",
                [hit["anchor_item_id"].as_i64().unwrap()],
                |row| row.get(0),
            )
            .unwrap()
        })
        .collect()
}

const TEXTS: [&str; 4] = [
    "아빠 정형외과 예약 화요일 4시로 바꿨어",
    "주말에 저녁 같이 먹자",
    "여행 숙소 예약 완료",
    "회의 안건 공유합니다",
];

#[test]
fn r5_a_question_in_other_words_is_found_through_mcp() {
    let fake = FakeEmbedder::start();
    let world = World::new();
    configured(&world, "", &fake.section(""));
    world.write("a.jsonl", &hourly(&TEXTS));
    let run = world.msgarc(&["run"]).ok();
    assert!(run.stdout.contains("embed: 4 chunks"), "{}", run.stdout);

    let result = mcp_search(&world, json!({"query": "병원 진료"}));
    assert_eq!(result["semantic"], "ok");
    assert_eq!(
        anchors(&world, &result)[0],
        TEXTS[0],
        "no word of the query is in it"
    );
    assert_eq!(result["hits"][0]["matched"], json!(["semantic"]));
    let keyword_only = mcp_search(&world, json!({"query": "병원 진료", "semantic": false}));
    assert_eq!(
        (
            keyword_only["semantic"].as_str(),
            keyword_only["hits"].as_array().unwrap().len()
        ),
        (Some("disabled"), 0)
    );

    let status = world.msgarc(&["status"]).ok().stdout;
    assert!(
        status.contains("embed: fake/12/") && status.contains("0 chunks without a vector"),
        "{status}"
    );
    assert!(!status.contains("unavailable"), "{status}");
    assert!(
        status.contains("last: embed ok (cli)") && status.contains(", 4 chunks"),
        "the embed stage counts chunks: {status}"
    );
}

#[test]
fn r30_a_changed_model_stops_semantic_search_until_reembed() {
    let fake = FakeEmbedder::start();
    let world = World::new();
    configured(&world, "", &fake.section(""));
    world.write("a.jsonl", &hourly(&TEXTS));
    world.msgarc(&["run"]).ok();
    assert_eq!(
        mcp_search(&world, json!({"query": "병원 진료"}))["semantic"],
        "ok"
    );

    fake.swap();
    let run = world.msgarc(&["run", "embed"]).failed();
    assert!(
        run.stdout.contains("changed") && run.stdout.contains("--reembed"),
        "{}",
        run.stdout
    );
    let status = world.msgarc(&["status"]).ok().stdout;
    assert!(
        status.contains("semantic search is unavailable") && status.contains("changed"),
        "{status}"
    );
    let result = mcp_search(&world, json!({"query": "병원 진료"}));
    assert_eq!(result["semantic"], "unavailable");

    let run = world.msgarc(&["run", "embed", "--reembed"]).ok();
    assert!(run.stdout.contains("embed: 4 chunks"), "{}", run.stdout);
    assert_eq!(
        mcp_search(&world, json!({"query": "병원 진료"}))["semantic"],
        "ok"
    );
    assert!(
        !world
            .msgarc(&["status"])
            .ok()
            .stdout
            .contains("unavailable")
    );
}

#[test]
fn r30_a_daemon_that_starts_on_a_changed_model_reports_it_before_its_first_semantic_search() {
    let fake = FakeEmbedder::start();
    let world = World::new();
    configured(&world, "", &fake.section(""));
    world.write("a.jsonl", &hourly(&TEXTS));
    world.msgarc(&["run"]).ok();
    world.stop_daemon();
    fake.swap();
    world.ensure_daemon();
    assert_eq!(
        mcp_search(&world, json!({"query": "병원 진료"}))["semantic"],
        "unavailable"
    );
    let status = world.msgarc(&["status"]).ok().stdout;
    assert!(status.contains("changed"), "{status}");
    world.msgarc(&["run", "embed", "--reembed"]).ok();
    assert_eq!(
        mcp_search(&world, json!({"query": "병원 진료"}))["semantic"],
        "ok",
        "the same daemon checks again after the vectors were rebuilt"
    );
}

#[test]
fn a_search_that_falls_back_to_keywords_says_why_in_status_and_once_in_the_daemon_log() {
    let fake = FakeEmbedder::start();
    let world = World::new();
    configured(&world, "", &fake.section(""));
    world.write("a.jsonl", &hourly(&TEXTS));
    world.msgarc(&["run"]).ok();
    assert_eq!(
        mcp_search(&world, json!({"query": "병원 진료"}))["semantic"],
        "ok"
    );

    fake.refuse(true);
    for query in ["회의 자료", "저녁 약속"] {
        assert_eq!(
            mcp_search(&world, json!({"query": query}))["semantic"],
            "unavailable"
        );
    }
    let refused = "the embedding endpoint refused the request (401)";
    let status = world.msgarc(&["status"]).ok().stdout;
    assert!(
        status.contains(&format!(
            "warning: semantic search is unavailable: {refused}"
        )),
        "{status}"
    );
    let log = world.daemon_log();
    assert_eq!(log.matches(refused).count(), 1, "{log}");

    fake.refuse(false);
    assert_eq!(
        mcp_search(&world, json!({"query": "주간 회의"}))["semantic"],
        "ok"
    );
    let status = world.msgarc(&["status"]).ok().stdout;
    assert!(!status.contains("unavailable"), "{status}");
}

#[test]
fn r29_a_restricted_source_never_reaches_the_endpoint_and_is_still_found_by_keyword() {
    let fake = FakeEmbedder::start();
    let world = World::new();
    configured(&world, "restrictions = ['corp']", &fake.section(""));
    world.write(
        "a.jsonl",
        &hourly(&["사내 보고서 마감은 금요일", "정형외과 예약"]),
    );
    let run = world.msgarc(&["run"]).ok();
    assert!(run.stdout.contains("embed: 0 chunks"), "{}", run.stdout);
    assert!(
        fake.inputs()
            .iter()
            .all(|text| !text.contains("보고서") && !text.contains("정형외과")),
        "{:?}",
        fake.inputs()
    );
    let found = world.msgarc(&["search", "보고서"]).ok().stdout;
    assert!(found.contains("사내 보고서 마감은 금요일"), "{found}");
}

#[test]
fn r23_with_embedding_off_nothing_is_sent_and_search_is_keyword_only() {
    let fake = FakeEmbedder::start();
    let world = World::new();
    configured(&world, "", &fake.section("enabled = false"));
    world.write("a.jsonl", &hourly(&TEXTS));
    let run = world.msgarc(&["run"]).ok();
    assert!(!run.stdout.contains("embed"), "{}", run.stdout);
    let result = mcp_search(&world, json!({"query": "회의"}));
    assert_eq!(result["semantic"], "disabled");
    assert_eq!(result["hits"].as_array().unwrap().len(), 1);
    assert_eq!(fake.requests(), 0, "the endpoint is never called");
    for args in [
        &["run", "embed", "--wait"][..],
        &["run", "--reembed", "--wait"],
    ] {
        let refused = world.msgarc(args).failed();
        assert!(
            refused.stderr.contains("embedding is off"),
            "{args:?}: {}",
            refused.stderr
        );
    }
    assert_eq!(
        world.count("SELECT count(*) FROM chunks"),
        0,
        "chunking is part of the embed stage"
    );
}

#[test]
fn embed_check_reports_the_endpoint() {
    let fake = FakeEmbedder::start();
    let world = World::new();
    configured(&world, "", &fake.section(""));
    let check = world.msgarc(&["embed", "check"]).ok().stdout;
    assert!(check.contains("dimension: 12"), "{check}");
    assert!(check.contains("model_id: fake/12/"), "{check}");
    assert!(check.contains("batch limit: 256 or more"), "{check}");
    assert!(check.contains("ok: chunks of 1400 characters"), "{check}");
}

#[test]
fn eval_scores_the_three_rankings_and_the_index() {
    let fake = FakeEmbedder::start();
    let world = World::new();
    configured(&world, "", &fake.section(""));
    world.write("a.jsonl", &hourly(&TEXTS));
    world.msgarc(&["run"]).ok();
    let questions = [
        json!({"id": "q1", "type": "paraphrase", "search": {"query": "병원 진료"}, "relevant": [{"source": "chat-main", "id": "m0"}]}),
        json!({"id": "q2", "type": "keyword", "search": {"query": "회의 안건"}, "relevant": [{"source": "chat-main", "id": "m3"}]}),
        json!({"id": "q3", "type": "keyword", "search": {"query": "없는 것"}, "relevant": [{"source": "chat-main", "id": "nope"}]}),
    ];
    let file = world.dir.path().join("questions.jsonl");
    std::fs::write(
        &file,
        questions
            .iter()
            .map(|q| format!("{q}\n"))
            .collect::<String>(),
    )
    .unwrap();
    let report = world
        .msgarc(&["eval", "--queries", file.to_str().unwrap()])
        .ok()
        .stdout;
    let row = |kind: &str, ranking: &str| -> Vec<String> {
        report
            .lines()
            .find(|line| line.starts_with(kind) && line.split_whitespace().nth(1) == Some(ranking))
            .unwrap_or_else(|| panic!("{kind} {ranking}: {report}"))
            .split_whitespace()
            .map(str::to_string)
            .collect()
    };
    assert_eq!(row("paraphrase", "keyword")[3], "0.000", "{report}");
    assert_eq!(row("paraphrase", "semantic")[3], "1.000", "{report}");
    assert_eq!(row("paraphrase", "hybrid")[5], "1.000", "{report}");
    assert_eq!(row("keyword", "keyword")[3], "1.000", "{report}");
    assert!(
        report.contains("1 questions without a relevant item"),
        "{report}"
    );
    assert!(
        report.contains("holds 1.000 of the exact top 10"),
        "{report}"
    );
}
