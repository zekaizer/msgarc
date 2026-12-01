//! A source whose block leaves the configuration (R26): its configuration restrictions are gone with
//! the block, so only the CLI and a scope cleared for everything see its items.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use common::*;
use serde_json::{Value, json};

/// `msgarc mcp`, asked one tool call at a time with the request metadata of MCP 2026-07-28.
struct Mcp {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<String>,
    next_id: u64,
}

impl Mcp {
    fn start(world: &World, args: &[&str]) -> Mcp {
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
        Mcp {
            stdin: child.stdin.take().unwrap(),
            child,
            lines,
            next_id: 1,
        }
    }

    /// The text of the tool's answer: its JSON, or the message of a tool error.
    fn call(&mut self, tool: &str, arguments: Value) -> Result<String, String> {
        let request = json!({
            "jsonrpc": "2.0", "id": self.next_id, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments, "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientInfo": {"name": "test", "version": "0"},
                "io.modelcontextprotocol/clientCapabilities": {},
            }}
        });
        self.next_id += 1;
        writeln!(self.stdin, "{request}").unwrap();
        self.stdin.flush().unwrap();
        // A deadline instead of a hang when the server never answers; a healthy one answers at once.
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(60))
            .expect("msgarc mcp answers every request");
        let response: Value = serde_json::from_str(&line).unwrap();
        let result = &response["result"];
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("not a tool result: {response}"))
            .to_string();
        if result["isError"] == json!(true) {
            Err(text)
        } else {
            Ok(text)
        }
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const SCOPES: &str = "[mcp.stdio]\ndefault_scope = 'cloud'\n\
     [[mcp.scope]]\nname = 'cloud'\n\
     [[mcp.scope]]\nname = 'internal'\nclearances = ['corp']\n\
     [[mcp.scope]]\nname = 'everything'\nclearances = ['*']\n";

/// What the five tools answer in the scope of `args`, each as the JSON of the answer or the message of
/// the tool error.
fn answers(world: &World, args: &[&str]) -> Vec<Result<String, String>> {
    let item = world.count("SELECT id FROM items WHERE src_item_id = 'q1'");
    let container = world.count("SELECT id FROM containers");
    let mut mcp = Mcp::start(world, args);
    vec![
        mcp.call("search", json!({"query": "보고서"})),
        mcp.call("context", json!({"item_id": item})),
        mcp.call("range", json!({"container_id": container})),
        mcp.call("sources", json!({})),
        mcp.call("containers", json!({})),
    ]
}

/// Whether `answer` holds the text of the item, its container or its source. Not the word searched
/// for: a search that finds nothing names it among the words no text holds.
fn shows_the_source(answer: &Result<String, String>) -> bool {
    let text = answer.as_ref().unwrap_or_else(|error| error);
    text.contains("실적") || text.contains("가족방") || text.contains("chat-main")
}

#[test]
fn r26_a_source_whose_block_is_removed_is_seen_only_unrestricted() {
    let world = World::new();
    world.configure_raw(&format!(
        "{}{SCOPES}",
        world.source("chat-main", "restrictions = ['corp']", "")
    ));
    world.write("a.jsonl", &[item("q1", "분기 실적 보고서")]);
    world.msgarc(&["run"]).ok();
    assert!(shows_the_source(
        &answers(&world, &["--scope", "internal"])[0]
    ));
    assert!(!shows_the_source(&answers(&world, &[])[0]));

    world.configure_raw(SCOPES);
    world.ensure_daemon();
    let item = world.count("SELECT id FROM items WHERE src_item_id = 'q1'");
    let container = world.count("SELECT id FROM containers");
    for scope in [&[][..], &["--scope", "internal"]] {
        let answers = answers(&world, scope);
        for answer in &answers {
            assert!(!shows_the_source(answer), "{scope:?}: {answer:?}");
        }
        assert_eq!(
            answers[1..3],
            [
                Err(format!("there is no item with id {item}")),
                Err(format!("there is no container with id {container}"))
            ],
            "{scope:?}: its ids look missing"
        );
    }
    for answer in answers(&world, &["--scope", "everything"]) {
        assert!(shows_the_source(&answer), "{answer:?}");
    }
    let cli = world.msgarc(&["search", "보고서"]).ok().stdout;
    assert!(cli.contains("분기 실적 보고서"), "{cli}");
}
