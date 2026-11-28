//! Phase 3: MCP over stdio and HTTP, scopes, tokens, limits and the audit log.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use common::*;
use serde_json::{Value, json};

const NEW: &str = "2026-07-28";
const LEGACY: &str = "2025-11-25";

/// `msgarc mcp` driven line by line, as an MCP client drives it.
struct McpProcess {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
}

impl McpProcess {
    fn start(world: &World, args: &[&str]) -> McpProcess {
        let mut all = vec!["mcp"];
        all.extend_from_slice(args);
        let mut child = world
            .command(&all)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        McpProcess {
            stdin: child.stdin.take(),
            child,
            lines,
        }
    }

    fn notify(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{message}").unwrap();
        stdin.flush().unwrap();
    }

    fn send(&mut self, message: Value) -> Value {
        self.notify(message);
        // A deadline instead of a hang when the server never answers; a healthy one answers at once.
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(60))
            .expect("msgarc mcp answers every request");
        serde_json::from_str(&line).unwrap()
    }

    /// Closes standard input and returns the exit code.
    fn close(mut self) -> Option<i32> {
        drop(self.stdin.take());
        self.child.wait().unwrap().code()
    }
}

fn meta(version: &str) -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": version,
        "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "0"},
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

/// A JSON-RPC request; with `version`, the per-request metadata of 2026-07-28.
fn request(id: u64, method: &str, params: Value, version: Option<&str>) -> Value {
    let mut params = params;
    if let Some(version) = version {
        params["_meta"] = meta(version);
    }
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn call(id: u64, tool: &str, arguments: Value, version: Option<&str>) -> Value {
    request(
        id,
        "tools/call",
        json!({"name": tool, "arguments": arguments}),
        version,
    )
}

/// The text of a tool result and whether it is a tool error.
fn tool_result(response: &Value) -> (bool, String) {
    let result = &response["result"];
    assert!(result.is_object(), "not a tool result: {response}");
    let text = result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    (result["isError"] == json!(true), text)
}

fn tool_json(response: &Value) -> Value {
    let (error, text) = tool_result(response);
    assert!(!error, "tool error: {text}");
    serde_json::from_str(&text).unwrap()
}

fn legacy_handshake(mcp: &mut McpProcess) {
    let initialized = mcp.send(json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": {"protocolVersion": LEGACY, "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}
    }));
    assert_eq!(initialized["result"]["protocolVersion"], LEGACY);
    mcp.notify(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
}

fn labeled(id: &str, text: &str, labels: &[&str]) -> String {
    let mut item: Value = serde_json::from_str(&common::item(id, text)).unwrap();
    item["labels"] = json!(labels);
    item.to_string()
}

/// A world with three items, one of them labeled `corp`, ingested and indexed.
fn archive(mcp_keys: &str) -> World {
    let world = World::new();
    world.configure_raw(&format!(
        "{}\n{mcp_keys}",
        world.source("chat-main", "", "")
    ));
    world.write(
        "a.jsonl",
        &[
            item("1", "내일 회의를 3시에 합시다"),
            item("2", "주간회의 자료 공유합니다"),
            labeled("3", "회의 보고서 마감", &["corp"]),
        ],
    );
    world.msgarc(&["run"]).ok();
    world
}

const TOOLS: [&str; 5] = ["search", "context", "range", "sources", "containers"];

#[test]
fn r8_ic2_stdio_new_protocol_search_then_context() {
    let world = archive("");
    let mut mcp = McpProcess::start(&world, &[]);
    let discover = mcp.send(request(1, "server/discover", json!({}), Some(NEW)));
    assert!(
        discover["result"]["supportedVersions"]
            .as_array()
            .unwrap()
            .contains(&json!(NEW)),
        "{discover}"
    );
    let list = mcp.send(request(2, "tools/list", json!({}), Some(NEW)));
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, TOOLS, "a fixed order");
    assert_eq!(
        (&list["result"]["ttlMs"], &list["result"]["cacheScope"]),
        (&json!(3_600_000), &json!("private"))
    );

    let found = tool_json(&mcp.send(call(3, "search", json!({"query": "주간회의"}), Some(NEW))));
    let hits = found["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1, "{found}");
    assert_eq!(found["semantic"], "disabled");
    let anchor = hits[0]["anchor_item_id"].clone();
    let context = tool_json(&mcp.send(call(
        4,
        "context",
        json!({"item_id": anchor, "before": 5, "after": 5}),
        Some(NEW),
    )));
    let texts: Vec<&str> = context["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line["text"].as_str().unwrap())
        .collect();
    assert!(texts.contains(&"주간회의 자료 공유합니다"), "{context}");
    assert_eq!(mcp.close(), Some(0), "the server ends when its input ends");
}

#[test]
fn r8_ic2_stdio_legacy_protocol_search_then_context() {
    let world = archive("");
    let mut mcp = McpProcess::start(&world, &[]);
    legacy_handshake(&mut mcp);
    let list = mcp.send(request(1, "tools/list", json!({}), None));
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 5);
    assert!(
        list["result"].get("ttlMs").is_none(),
        "legacy clients get no cache hints: {list}"
    );
    let found = tool_json(&mcp.send(call(
        2,
        "search",
        json!({"query": "회의", "limit": 2}),
        None,
    )));
    assert_eq!(found["hits"].as_array().unwrap().len(), 2);
    let anchor = found["hits"][0]["anchor_item_id"].clone();
    let context = tool_json(&mcp.send(call(3, "context", json!({"item_id": anchor}), None)));
    assert!(!context["items"].as_array().unwrap().is_empty());
    let sources = tool_json(&mcp.send(call(4, "sources", json!({}), None)));
    assert_eq!(sources["sources"][0]["name"], "chat-main");
    let container = sources["sources"][0]["containers"].clone();
    assert_eq!(container, 1);
    let containers = tool_json(&mcp.send(call(5, "containers", json!({}), None)));
    let id = containers["containers"][0]["id"].clone();
    let range = tool_json(&mcp.send(call(6, "range", json!({"container_id": id}), None)));
    assert_eq!(
        range["items"].as_array().unwrap().len(),
        2,
        "the item labeled corp is hidden in the default scope"
    );
}

#[test]
fn a_missing_id_and_a_bad_argument_are_tool_errors() {
    let world = archive("");
    let mut mcp = McpProcess::start(&world, &[]);
    let (error, text) =
        tool_result(&mcp.send(call(1, "context", json!({"item_id": 999_999}), Some(NEW))));
    assert!(error && text.contains("999999"), "{text}");
    let (error, text) = tool_result(&mcp.send(call(
        2,
        "range",
        json!({"container_id": 999_999}),
        Some(NEW),
    )));
    assert!(error && text.contains("999999"), "{text}");
    let (error, _) = tool_result(&mcp.send(call(
        3,
        "search",
        json!({"query": "회의", "from": "yesterday"}),
        Some(NEW),
    )));
    assert!(error);
    let (error, _) = tool_result(&mcp.send(call(4, "search", json!({"limit": 3}), Some(NEW))));
    assert!(error, "query is required");
}

#[test]
fn r26_stdio_gets_the_scope_of_its_arguments_or_the_default_scope() {
    let scopes = "[mcp.stdio]\ndefault_scope = 'cloud'\n[[mcp.scope]]\nname = 'cloud'\n[[mcp.scope]]\nname = 'internal'\nallow_labels = ['corp']\n";
    let world = archive(scopes);
    let hits = |args: &[&str]| {
        let mut mcp = McpProcess::start(&world, args);
        let response = mcp.send(call(1, "search", json!({"query": "보고서"}), Some(NEW)));
        tool_result(&response)
    };
    let (error, text) = hits(&[]);
    assert!(!error, "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["hits"],
        json!([])
    );
    let (error, text) = hits(&["--scope", "internal"]);
    assert!(!error, "{text}");
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let (error, text) = hits(&["--scope", "nope"]);
    assert!(error && text.contains("nope"), "{text}");
}

#[test]
fn d5_stdio_without_a_daemon_answers_with_a_tool_error() {
    let world = World::new();
    let mut mcp = McpProcess::start(&world, &[]);
    let list = mcp.send(request(1, "tools/list", json!({}), Some(NEW)));
    assert_eq!(
        list["result"]["tools"].as_array().unwrap().len(),
        5,
        "the tool list needs no daemon"
    );
    let (error, text) =
        tool_result(&mcp.send(call(2, "search", json!({"query": "회의"}), Some(NEW))));
    assert!(error, "{text}");
    assert!(text.contains("daemon is not running"), "{text}");
    assert!(text.contains("msgarc start"), "{text}");
}
