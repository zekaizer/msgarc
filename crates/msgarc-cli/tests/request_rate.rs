//! `requests_per_minute` of the daemon: its embed stage and its searches keep to it together (NFR5).

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;

use common::*;
use serde_json::{Value, json};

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

#[test]
fn nfr5_a_search_gets_no_turn_that_the_embed_stage_of_the_same_daemon_took() {
    let fake = FakeEmbedder::start();
    let world = World::new();
    let source = world.source("chat-main", "", "");
    world.configure_raw(&format!("{source}\n{}", fake.section("")));
    world.write(
        "a.jsonl",
        &[timed(
            "m0",
            "08:00",
            "아빠 정형외과 예약 화요일 4시로 바꿨어",
        )],
    );
    // Without a limit: the stage measures the endpoint and embeds the chunk, and a search reaches it.
    world.msgarc(&["run"]).ok();
    let before = fake.requests();
    assert_eq!(
        mcp_search(&world, json!({"query": "정형외과 예약"}))["semantic"],
        "ok"
    );
    assert!(fake.requests() > before, "a search's request is seen");

    // One turn a minute: the next turn after the stage's is 60 s away, far past a search's 3 s.
    world.configure_raw(&format!(
        "{source}\n{}",
        fake.section("requests_per_minute = 1\nquery_timeout_ms = 3000")
    ));
    let before = fake.requests();
    let run = world.msgarc(&["run", "embed"]).ok();
    assert!(run.stdout.contains("embed: 0 chunks"), "{}", run.stdout);
    assert_eq!(
        fake.requests(),
        before + 1,
        "the stage's model check took the new daemon's first turn"
    );
    let result = mcp_search(&world, json!({"query": "정형외과 예약"}));
    assert_eq!(result["semantic"], "unavailable");
    assert_eq!(
        fake.requests(),
        before + 1,
        "the search sent nothing to the endpoint: {:?}",
        fake.inputs().last()
    );
    assert_eq!(
        result["hits"][0]["matched"],
        json!(["keyword"]),
        "it answers with keywords: {result}"
    );
}
