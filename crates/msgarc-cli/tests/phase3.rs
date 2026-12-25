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

fn restricted(id: &str, text: &str, restrictions: &[&str]) -> String {
    let mut item: Value = serde_json::from_str(&common::item(id, text)).unwrap();
    item["restrictions"] = json!(restrictions);
    item.to_string()
}

/// A world with three items, one of them restricted `corp`, ingested and indexed.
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
            restricted("3", "회의 보고서 마감", &["corp"]),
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
    let search = &list["result"]["tools"][0];
    assert_eq!(
        search["inputSchema"]["required"],
        json!(null),
        "a filter without a query lists: {search}"
    );
    for argument in ["query", "mode", "order", "cursor"] {
        assert!(
            search["inputSchema"]["properties"][argument].is_object(),
            "{argument}: {search}"
        );
    }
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
    assert_eq!(matched_items(&found), 2);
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
        "the item restricted corp is hidden in the default scope"
    );
}

#[test]
fn r49_stdio_sources_tells_the_self_names_of_the_configuration_and_sender_finds_the_users_items() {
    let world = World::new();
    world.configure("self_names = ['홍길동']", "");
    let mut theirs: Value = serde_json::from_str(&item("2", "회의 시간 바꿔요")).unwrap();
    theirs["sender"] = json!({"id": "u2", "name": "김철수"});
    world.write(
        "a.jsonl",
        &[item("1", "내일 회의를 3시에 합시다"), theirs.to_string()],
    );
    world.msgarc(&["run"]).ok();
    let mut mcp = McpProcess::start(&world, &[]);
    let sources = tool_json(&mcp.send(call(1, "sources", json!({}), Some(NEW))));
    assert_eq!(
        sources["sources"][0]["self_names"],
        json!(["홍길동"]),
        "{sources}"
    );
    let mine = tool_json(&mcp.send(call(
        2,
        "search",
        json!({"sender": sources["sources"][0]["self_names"][0]}),
        Some(NEW),
    )));
    let texts: Vec<&str> = mine["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["lines"][0]["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["내일 회의를 3시에 합시다"], "{mine}");
    assert_eq!(mcp.close(), Some(0));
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

/// A chat item of container `room` at `ts`, optionally a reply to `reply_to`.
fn chat(
    id: &str,
    room: &str,
    sender: &str,
    ts: &str,
    text: &str,
    reply_to: Option<&str>,
) -> String {
    let mut item = json!({
        "type": "item", "id": id, "container": {"id": room, "name": room},
        "sender": {"id": sender, "name": sender}, "ts": ts, "text": text
    });
    if let Some(parent) = reply_to {
        item["reply_to"] = json!(parent);
    }
    item.to_string()
}

/// Two rooms: `팀` (container 1) holds items 1, 2 and 3, item 2 replying to 1; `가족` (container 2)
/// holds item 4, a day later.
fn rooms() -> World {
    let world = World::new();
    world.write(
        "a.jsonl",
        &[
            chat(
                "a1",
                "팀",
                "홍길동",
                "2026-11-27T19:30:00+09:00",
                "주간회의 일정",
                None,
            ),
            chat(
                "a2",
                "팀",
                "김철수",
                "2026-11-27T19:31:00+09:00",
                "회의실은 어디",
                Some("a1"),
            ),
            chat(
                "a3",
                "팀",
                "홍길동",
                "2026-11-27T19:40:00+09:00",
                "저는 출장 갑니다",
                None,
            ),
            chat(
                "a4",
                "가족",
                "엄마",
                "2026-11-28T20:00:00+09:00",
                "회의 끝나면 저녁 먹자",
                None,
            ),
        ],
    );
    world.msgarc(&["run"]).ok();
    world
}

/// The item ids at the start of the output lines, without the notes in parentheses.
fn ids(stdout: &str) -> Vec<i64> {
    let mut ids: Vec<i64> = stdout
        .lines()
        .filter(|line| !line.starts_with('('))
        .map(|line| line.split(" | ").next().unwrap().parse().expect(line))
        .collect();
    ids.sort();
    ids
}

#[test]
fn cli_search_takes_the_filters_of_the_search_tool() {
    let world = rooms();
    let search = |args: &[&str]| {
        let mut all = vec!["search"];
        all.extend_from_slice(args);
        ids(&world.msgarc(&all).ok().stdout)
    };
    assert_eq!(search(&["회의"]), [1, 2, 4]);
    assert_eq!(search(&["회의", "--sender", "홍"]), [1]);
    assert_eq!(search(&["회의", "--container", "2"]), [4]);
    assert_eq!(
        search(&["회의", "--container", "1", "--container", "2"]),
        [1, 2, 4]
    );
    assert_eq!(search(&["회의", "--source", "chat-main"]), [1, 2, 4]);
    for (flag, value, message) in [
        (
            "--source",
            "nope",
            r#"there is no source named "nope"; the sources are chat-main"#,
        ),
        (
            "--kind",
            "email",
            r#"there is no source of kind "email"; the kinds are chat"#,
        ),
        (
            "--sender",
            "아무개",
            r#"there is no sender whose name holds "아무개"; sender matches a part of the name as the lines of hits show it"#,
        ),
    ] {
        let none = world.msgarc(&["search", "회의", flag, value]);
        assert_eq!(none.code, Some(1), "{}", none.stderr);
        assert_eq!(none.stderr.trim_end(), format!("error: {message}"));
    }
    let blank = world.msgarc(&["search", "회의", "--sender", ""]);
    assert_eq!(blank.code, Some(2), "{}", blank.stderr);
    assert_eq!(
        blank.stderr.trim_end(),
        r#"error: sender "" is blank; a sender needs a part of a name, as the lines of hits show it"#
    );
    assert_eq!(search(&["회의", "--from", "2026-11-28"]), [4]);
    assert_eq!(search(&["회의", "--to", "2026-11-27"]), [1, 2]);
    assert_eq!(
        world.msgarc(&["search", "출장 저녁"]).ok().stdout,
        "(would match with --any)\n",
        "no item is printed"
    );
    assert_eq!(search(&["출장 저녁", "--any"]), [3, 4]);
    let bad = world.msgarc(&["search", "회의", "--from", "yesterday"]);
    assert_eq!(bad.code, Some(2), "{}", bad.stderr);
    assert!(bad.stderr.contains("yesterday"), "{}", bad.stderr);
}

#[test]
fn r47_r48_cli_search_reads_in_time_order_with_a_cursor_and_lists_without_words() {
    let world = rooms();
    let printed = |args: &[&str]| {
        let mut all = vec!["search"];
        all.extend_from_slice(args);
        world.msgarc(&all).ok().stdout
    };
    let page = printed(&["회의", "--order", "oldest", "--limit", "1"]);
    let lines: Vec<&str> = page.lines().collect();
    assert_eq!(
        (lines.len(), lines[0].split(" | ").next(), lines[1]),
        (3, Some("1"), "(matches: 3)"),
        "{page}"
    );
    let cursor = lines[2]
        .strip_prefix("(more with --cursor ")
        .and_then(|rest| rest.strip_suffix(')'))
        .unwrap_or_else(|| panic!("{page}"));
    let next = printed(&["회의", "--cursor", cursor, "--limit", "1"]);
    assert!(
        next.starts_with("2 | ")
            && next
                .lines()
                .nth(1)
                .unwrap()
                .starts_with("(more with --cursor "),
        "the cursor gives the order; a later page carries no count: {next}"
    );
    assert_eq!(
        printed(&["--sender", "홍길동"])
            .lines()
            .map(|line| line.split(" | ").next().unwrap())
            .collect::<Vec<_>>(),
        ["3", "1"],
        "newest first without words; a count that the lines show is not printed"
    );
    assert_eq!(
        printed(&["--sender", "홍길동", "--order", "oldest"])
            .lines()
            .next()
            .unwrap()
            .split(" | ")
            .next(),
        Some("1")
    );
    let bad = world.msgarc(&["search"]);
    assert_eq!(bad.code, Some(2), "{}", bad.stderr);
    assert!(
        bad.stderr.contains("neither a query nor a filter"),
        "{}",
        bad.stderr
    );
}

#[test]
fn cli_search_prints_what_would_match_and_where_the_words_are() {
    let world = rooms();
    let printed = |args: &[&str]| {
        let mut all = vec!["search"];
        all.extend_from_slice(args);
        world.msgarc(&all).ok().stdout
    };
    assert_eq!(
        printed(&["홍길동 출장"]),
        "(in no text: 홍길동)\n(in sender names: 홍길동 in 홍길동)\n(would match with --any)\n"
    );
    assert_eq!(
        printed(&["길동 김 출장"]),
        "(in no text: 길동 김)\n(in sender names: 길동 in 홍길동; 김 in 김철수)\n(would match with --any)\n"
    );
    assert_eq!(
        printed(&["가족 출장", "--sender", "엄마"]),
        "(in no text: 가족)\n(in container names: 가족)\n(would match with --any, without --sender)\n"
    );
    assert_eq!(
        printed(&["출장", "--container", "2", "--to", "2026-11-28"]),
        "(would match without --container)\n"
    );
    let beside = printed(&["출장 휴가", "--any"]);
    assert_eq!(
        beside.lines().skip(1).collect::<Vec<_>>(),
        ["(in no text: 휴가)"],
        "{beside}"
    );
}

#[test]
fn r33_r34_mail_recipients_and_folders_reach_the_tools_and_addresses_only_where_allowed() {
    let world = World::new();
    world.configure_raw(&format!(
        "{}\n[[mcp.scope]]\nname = 'names'\n\n[[mcp.scope]]\nname = 'addresses'\nshow_addresses = true\n",
        world.source("work-mail", "", "kind = 'email'")
    ));
    let mut mail: Value = serde_json::from_str(&chat(
        "m1",
        "회의록 공유",
        "Park",
        "2026-11-28T09:00:00+09:00",
        "회의록 보냅니다",
        None,
    ))
    .unwrap();
    mail["recipients"] = json!([
        {"role": "to", "name": "Kim Minsu", "address": "kim@corp.example"},
        {"role": "cc", "address": "lee@corp.example"}
    ]);
    mail["folder"] = json!("Sent Items");
    let mut before = mail.clone();
    before.as_object_mut().unwrap().remove("recipients");
    before.as_object_mut().unwrap().remove("folder");
    world.write("a.jsonl", &[before.to_string()]);
    world.msgarc(&["run"]).ok();
    assert_eq!(world.count("SELECT count(*) FROM item_recipients"), 0);
    world.write("a.jsonl", &[mail.to_string()]);
    world.msgarc(&["run", "--full"]).ok();
    assert_eq!(world.items(), 1, "the mail is rewritten, not stored twice");

    let line = |scope: &str, arguments: Value| {
        let mut mcp = McpProcess::start(&world, &["--scope", scope]);
        let answer = tool_json(&mcp.send(call(1, "search", arguments, Some(NEW))));
        mcp.close();
        answer["hits"]
            .as_array()
            .unwrap()
            .first()
            .map(|hit| hit["lines"][0].clone())
    };
    let named = line("names", json!({"query": "회의록"})).unwrap();
    assert_eq!(named["folder"], "Sent Items");
    assert_eq!(
        named["recipients"],
        json!([{"role": "to", "name": "Kim Minsu"}, {"role": "cc"}])
    );
    let addressed = line("addresses", json!({"query": "회의록"})).unwrap();
    assert_eq!(addressed["recipients"][1]["address"], "lee@corp.example");
    assert!(line("names", json!({"query": "회의록", "recipient": "lee@"})).is_none());
    assert!(line("addresses", json!({"query": "회의록", "recipient": "lee@"})).is_some());
    assert!(line("names", json!({"query": "회의록", "folder": "inbox"})).is_none());

    let cli = world
        .msgarc(&[
            "search",
            "회의록",
            "--recipient",
            "kim@corp",
            "--folder",
            "sent",
        ])
        .ok()
        .stdout;
    assert_eq!(cli.lines().count(), 1, "the CLI sees addresses: {cli}");
}

#[test]
fn cli_context_reads_around_an_item_and_along_its_thread() {
    let world = rooms();
    let context = |args: &[&str]| {
        let mut all = vec!["context"];
        all.extend_from_slice(args);
        world.msgarc(&all).ok().stdout
    };
    let window = context(&["2", "--before", "1", "--after", "1"]);
    assert_eq!(ids(&window), [1, 2, 3]);
    assert!(
        window.lines().next().unwrap().contains("홍길동")
            && window.contains("팀")
            && window.contains("회의실은 어디"),
        "{window}"
    );
    assert_eq!(ids(&context(&["2", "--before", "0", "--after", "0"])), [2]);
    assert_eq!(ids(&context(&["2", "--thread"])), [1, 2]);
    let missing = world.msgarc(&["context", "999"]).failed();
    assert!(
        missing.stderr.contains("there is no item with id 999"),
        "{}",
        missing.stderr
    );
}

#[test]
fn r26_stdio_gets_the_scope_of_its_arguments_or_the_default_scope() {
    let scopes = "[mcp.stdio]\ndefault_scope = 'cloud'\n[[mcp.scope]]\nname = 'cloud'\n[[mcp.scope]]\nname = 'internal'\nclearances = ['corp']\n";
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

const CLOUD_TOKEN: &str = "test-token-cloud";
const INTERNAL_TOKEN: &str = "test-token-internal";

/// HTTP on `bind` with two scopes: `cloud` sees unrestricted items, `internal` also those restricted corp.
fn http_scopes(bind: &str, extra: &str) -> String {
    format!(
        "[mcp.http]\nbind = '{bind}'\n{extra}\n\
         [[mcp.scope]]\nname = 'cloud'\ntoken_sha256 = '62433ba50d49799e4e55526fc11e2710d8992d30492736c7a18b98a8b11775ff'\n\
         [[mcp.scope]]\nname = 'internal'\nclearances = ['corp']\ntoken_sha256 = '9fb242fc1899b514b8f540f48c42b240a6408a3d0f44c2ad13aff71ae7d62ee5'\n"
    )
}

/// The `host:port` the daemon serves MCP at, as `msgarc status` shows it.
fn http_address(world: &World) -> String {
    world.ensure_daemon();
    let status = world.msgarc(&["status"]).ok().stdout;
    status
        .lines()
        .find_map(|line| line.strip_prefix("mcp: http://"))
        .and_then(|rest| rest.strip_suffix("/mcp"))
        .unwrap_or_else(|| panic!("status shows no MCP address: {status}"))
        .to_string()
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|_| panic!("{} {}", self.status, self.body))
    }
}

/// One HTTP/1.1 exchange on a connection of its own. A `Host` in `headers` replaces the default one.
fn http(address: &str, method: &str, headers: &[(&str, &str)], body: &str) -> Reply {
    use std::io::Read;

    let mut stream = std::net::TcpStream::connect(address).unwrap();
    let mut head = format!("{method} /mcp HTTP/1.1\r\nConnection: close\r\n");
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("host"))
    {
        head.push_str(&format!("Host: {address}\r\n"));
    }
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-length"))
    {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(body.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, body) = text.split_once("\r\n\r\n").expect("a complete response");
    let mut lines = head.lines();
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_string(), value.trim().to_string()))
        .collect();
    let chunked = headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("transfer-encoding") && value.eq_ignore_ascii_case("chunked")
    });
    let body = if chunked {
        dechunk(body)
    } else {
        body.to_string()
    };
    Reply {
        status,
        headers,
        body,
    }
}

fn dechunk(mut body: &str) -> String {
    let mut out = String::new();
    while let Some((size, rest)) = body.split_once("\r\n") {
        let size = usize::from_str_radix(size.trim(), 16).unwrap();
        if size == 0 {
            break;
        }
        out.push_str(&rest[..size]);
        body = &rest[size + 2..];
    }
    out
}

/// A JSON-RPC message over HTTP with the headers of its protocol generation.
fn mcp_post(address: &str, token: Option<&str>, message: &Value, extra: &[(&str, &str)]) -> Reply {
    let bearer = token.map(|token| format!("Bearer {token}"));
    let method = message["method"].as_str().unwrap_or_default().to_string();
    let name = message["params"]["name"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let new = message["params"]["_meta"].is_object();
    let mut headers: Vec<(&str, &str)> = vec![
        ("Content-Type", "application/json"),
        ("Accept", "application/json, text/event-stream"),
    ];
    if let Some(bearer) = &bearer {
        headers.push(("Authorization", bearer));
    }
    if new {
        headers.push(("MCP-Protocol-Version", NEW));
        headers.push(("Mcp-Method", &method));
        if !name.is_empty() {
            headers.push(("Mcp-Name", &name));
        }
    }
    headers.extend_from_slice(extra);
    http(address, "POST", &headers, &message.to_string())
}

/// The items a search answer marks as matched. Matches next to each other share one hit.
fn matched_items(answer: &Value) -> usize {
    answer["hits"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|hit| hit["lines"].as_array().unwrap())
        .filter(|line| line["hit"] == true)
        .map(|line| line["item_id"].as_i64().unwrap())
        .collect::<std::collections::BTreeSet<_>>()
        .len()
}

fn hits_over_http(address: &str, token: Option<&str>, query: &str) -> usize {
    let reply = mcp_post(
        address,
        token,
        &call(1, "search", json!({"query": query}), Some(NEW)),
        &[],
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    matched_items(&tool_json(&reply.json()))
}

#[test]
fn r19_http_needs_a_token_even_on_loopback_and_the_token_picks_the_scope() {
    let world = archive(&http_scopes("127.0.0.1:0", ""));
    let address = http_address(&world);
    let list = request(1, "tools/list", json!({}), Some(NEW));

    let none = mcp_post(&address, None, &list, &[]);
    assert_eq!(none.status, 401, "{}", none.body);
    assert!(
        none.header("www-authenticate")
            .is_some_and(|v| v.starts_with("Bearer"))
    );
    assert_eq!(mcp_post(&address, Some("wrong"), &list, &[]).status, 401);
    let listed = mcp_post(&address, Some(CLOUD_TOKEN), &list, &[]);
    assert_eq!(listed.status, 200, "{}", listed.body);
    assert!(
        listed
            .header("content-type")
            .is_some_and(|v| v.starts_with("application/json"))
    );
    assert_eq!(
        listed.json()["result"]["tools"].as_array().unwrap().len(),
        5
    );

    assert_eq!(
        hits_over_http(&address, Some(CLOUD_TOKEN), "보고서"),
        0,
        "R26"
    );
    assert_eq!(hits_over_http(&address, Some(INTERNAL_TOKEN), "보고서"), 1);
    assert_eq!(hits_over_http(&address, Some(CLOUD_TOKEN), "회의"), 2);

    // A legacy client: no session is issued, and none is needed afterwards.
    let initialize = json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": {"protocolVersion": LEGACY, "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}
    });
    let initialized = mcp_post(&address, Some(CLOUD_TOKEN), &initialize, &[]);
    assert_eq!(initialized.status, 200, "{}", initialized.body);
    assert!(initialized.header("mcp-session-id").is_none());
    let legacy = [("MCP-Protocol-Version", LEGACY)];
    let found = mcp_post(
        &address,
        Some(CLOUD_TOKEN),
        &call(1, "search", json!({"query": "주간회의"}), None),
        &legacy,
    );
    assert_eq!(found.status, 200, "{}", found.body);
    let anchor = tool_json(&found.json())["hits"][0]["anchor_item_id"].clone();
    let context = mcp_post(
        &address,
        Some(CLOUD_TOKEN),
        &call(2, "context", json!({"item_id": anchor}), None),
        &legacy,
    );
    assert!(
        !tool_json(&context.json())["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn r19_anonymous_loopback_requests_get_the_configured_scope() {
    let world = archive(&http_scopes(
        "127.0.0.1:0",
        "anonymous_loopback_scope = 'internal'",
    ));
    let address = http_address(&world);
    assert_eq!(hits_over_http(&address, None, "보고서"), 1);
    assert_eq!(
        hits_over_http(&address, Some(CLOUD_TOKEN), "보고서"),
        0,
        "a token still picks its own scope"
    );
    let wrong = mcp_post(
        &address,
        Some("wrong"),
        &request(1, "tools/list", json!({}), Some(NEW)),
        &[],
    );
    assert_eq!(wrong.status, 401, "a wrong token is not anonymous");
}

#[test]
fn http_refuses_browser_origins_foreign_hosts_and_large_bodies() {
    let world = archive(&http_scopes("127.0.0.1:0", ""));
    let address = http_address(&world);
    let list = request(1, "tools/list", json!({}), Some(NEW));
    let port = address.rsplit(':').next().unwrap().to_string();
    let local_origin = format!("http://localhost:{port}");
    for (header, value) in [
        ("Origin", "http://evil.example"),
        ("Origin", local_origin.as_str()),
        ("Host", "evil.example"),
    ] {
        let reply = mcp_post(&address, Some(CLOUD_TOKEN), &list, &[(header, value)]);
        assert_eq!(reply.status, 403, "{header}: {value}: {}", reply.body);
    }
    let large = mcp_post(
        &address,
        Some(CLOUD_TOKEN),
        &json!("x".repeat(2_000_000)),
        &[],
    );
    assert_eq!(large.status, 413, "{}", large.body);
    let stream = http(
        &address,
        "GET",
        &[
            ("Authorization", &format!("Bearer {CLOUD_TOKEN}")),
            ("Accept", "text/event-stream"),
        ],
        "",
    );
    assert_eq!(stream.status, 405, "no SSE stream");
}

/// A server that closes a connection with a body still to come resets it, and the client may lose the
/// answer. The next request on the connection is answered only when the body was read.
#[test]
fn a_refused_request_is_answered_and_its_body_read() {
    use std::io::{BufRead, BufReader, Read};

    let world = archive(&http_scopes("127.0.0.1:0", ""));
    let address = http_address(&world);
    let list = request(1, "tools/list", json!({}), Some(NEW)).to_string();
    let head = |token: &str, host: &str, length: usize| {
        format!(
            "POST /mcp HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\nMCP-Protocol-Version: {NEW}\r\nMcp-Method: tools/list\r\n\
             Content-Length: {length}\r\n\r\n"
        )
    };
    let large = "x".repeat(2_000_000);
    for (refused, body, status) in [
        (head("wrong", &address, list.len()), &list, 401),
        (head(CLOUD_TOKEN, "evil.example", list.len()), &list, 403),
        (head(CLOUD_TOKEN, &address, large.len()), &large, 413),
    ] {
        let mut stream = std::net::TcpStream::connect(&address).unwrap();
        let mut answers = BufReader::new(stream.try_clone().unwrap());
        let mut answer = || -> std::io::Result<u16> {
            let mut lines = Vec::new();
            loop {
                let mut line = String::new();
                if answers.read_line(&mut line)? == 0 {
                    return Err(std::io::ErrorKind::UnexpectedEof.into());
                }
                if line == "\r\n" {
                    break;
                }
                lines.push(line.to_ascii_lowercase());
            }
            let length = lines
                .iter()
                .find_map(|line| line.strip_prefix("content-length:"))
                .map_or(0, |length| length.trim().parse().unwrap());
            answers.read_exact(&mut vec![0; length])?;
            Ok(lines[0].split(' ').nth(1).unwrap().parse().unwrap())
        };
        stream.write_all(refused.as_bytes()).unwrap();
        assert_eq!(answer().unwrap(), status);
        let next = format!("{body}{}{list}", head(CLOUD_TOKEN, &address, list.len()));
        let sent = stream.write_all(next.as_bytes());
        assert_eq!(answer().ok(), Some(200), "after {status}: {sent:?}");
    }
}

/// An address of this machine other than loopback, if it has one.
fn other_interface() -> Option<std::net::IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    // Connecting a UDP socket sends nothing; it only picks the interface of the route.
    socket.connect("192.0.2.1:9").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

#[test]
fn r18_a_loopback_bind_is_closed_to_other_interfaces_and_a_lan_bind_is_open() {
    let Some(lan) = other_interface() else {
        eprintln!("skipped: this machine has no interface besides loopback");
        return;
    };
    let world = archive(&http_scopes("127.0.0.1:0", ""));
    let address = http_address(&world);
    let port: u16 = address.rsplit(':').next().unwrap().parse().unwrap();
    let outside = std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::new(lan, port),
        Duration::from_secs(10),
    );
    assert!(outside.is_err(), "{lan}:{port} answered");
    let status = world.msgarc(&["status"]).ok().stdout;
    assert!(!status.contains("warning"), "{status}");

    world.configure_raw(&format!(
        "{}\n{}",
        world.source("chat-main", "", ""),
        http_scopes(&format!("{lan}:0"), "")
    ));
    let address = http_address(&world);
    assert!(address.starts_with(&lan.to_string()), "{address}");
    assert_eq!(hits_over_http(&address, Some(CLOUD_TOKEN), "회의"), 2);
    let status = world.msgarc(&["status"]).ok().stdout;
    assert!(
        status.contains("warning") && status.contains("plaintext"),
        "{status}"
    );
    assert!(
        world.daemon_log().contains("plaintext"),
        "the warning is logged at startup"
    );
}

#[test]
fn a_new_token_is_shown_once_and_the_configuration_holds_only_its_hash() {
    let world = World::new();
    let created = world
        .msgarc(&["token", "new", "--scope", "cloud"])
        .ok()
        .stdout;
    let token = created
        .lines()
        .find_map(|line| line.strip_prefix("token: "))
        .unwrap_or_else(|| panic!("{created}"))
        .to_string();
    let hash_line = created
        .lines()
        .find(|line| line.starts_with("token_sha256 = "))
        .unwrap_or_else(|| panic!("{created}"))
        .to_string();
    assert!(token.len() >= 64, "{token}");
    let again = world
        .msgarc(&["token", "new", "--scope", "cloud"])
        .ok()
        .stdout;
    assert!(!again.contains(&token), "every token is new");
    assert!(
        world
            .command(&["token", "new", "--scope", "Not A Name"])
            .output()
            .unwrap()
            .status
            .code()
            == Some(2)
    );

    world.configure_raw(&format!(
        "{}\n[mcp.http]\nbind = '127.0.0.1:0'\n[[mcp.scope]]\nname = 'cloud'\n{hash_line}\n",
        world.source("chat-main", "", "")
    ));
    world.write("a.jsonl", &[item("1", "주간회의 자료")]);
    world.msgarc(&["run"]).ok();
    let address = http_address(&world);
    assert_eq!(hits_over_http(&address, Some(&token), "주간회의"), 1);
    let config =
        std::fs::read_to_string(world.dir.path().join("config/msgarc/config.toml")).unwrap();
    assert!(
        !config.contains(&token),
        "the configuration does not hold the token"
    );
}

fn audit_log(world: &World) -> String {
    std::fs::read_to_string(world.data().join("logs").join("audit.log")).unwrap_or_default()
}

#[test]
fn r27_every_lookup_and_refusal_leaves_one_line_without_bodies_or_queries() {
    let world = archive(&http_scopes("127.0.0.1:0", ""));
    let address = http_address(&world);
    world.msgarc(&["search", "주간회의"]).ok();
    let mut mcp = McpProcess::start(&world, &["--scope", "internal"]);
    let found = tool_json(&mcp.send(call(1, "search", json!({"query": "주간회의"}), Some(NEW))));
    let anchor = found["hits"][0]["anchor_item_id"].clone();
    tool_json(&mcp.send(call(2, "context", json!({"item_id": anchor}), Some(NEW))));
    let (error, _) =
        tool_result(&mcp.send(call(3, "context", json!({"item_id": 999_999}), Some(NEW))));
    assert!(error);
    mcp.close();
    assert_eq!(hits_over_http(&address, Some(CLOUD_TOKEN), "주간회의"), 1);
    let list = request(1, "tools/list", json!({}), Some(NEW));
    assert_eq!(mcp_post(&address, None, &list, &[]).status, 401);
    assert_eq!(mcp_post(&address, Some("wrong"), &list, &[]).status, 401);
    world
        .msgarc(&["run", "ingest", "--reset-restrictions"])
        .ok();

    let log = audit_log(&world);
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 8, "{log}");
    let has = |parts: &[&str]| {
        lines
            .iter()
            .any(|line| parts.iter().all(|part| line.contains(part)))
    };
    assert!(
        has(&[
            "via=cli",
            "scope=(unrestricted)",
            "tool=search",
            "results=1"
        ]),
        "{log}"
    );
    assert!(
        has(&["via=stdio", "scope=internal", "tool=search", "results=1"]),
        "{log}"
    );
    assert!(
        has(&["via=stdio", "scope=internal", "tool=context", "results="]),
        "{log}"
    );
    assert!(
        has(&[
            "via=stdio",
            "scope=internal",
            "tool=context",
            "error=not_found"
        ]),
        "{log}"
    );
    assert!(
        has(&["via=http", "scope=cloud", "tool=search", "results=1"]),
        "{log}"
    );
    assert!(
        has(&["via=http", "refused", "no token", "127.0.0.1"]),
        "{log}"
    );
    assert!(has(&["via=http", "refused", "unknown token"]), "{log}");
    assert!(has(&["reset_restrictions", "source=*"]), "{log}");
    assert!(
        !log.contains("주간회의"),
        "neither bodies nor queries: {log}"
    );
    assert!(!log.contains("wrong"), "nor tokens: {log}");
}

#[test]
fn r27_queries_are_logged_only_when_the_configuration_asks() {
    let world = archive("[audit]\nlog_queries = true\n");
    world.msgarc(&["search", "주간회의"]).ok();
    let log = audit_log(&world);
    assert!(log.contains("query=\"주간회의\""), "{log}");
    assert!(
        !log.contains("자료 공유합니다"),
        "bodies are never logged: {log}"
    );
}

#[cfg(unix)]
fn chmod(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
fn mode_of(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[cfg(unix)]
#[test]
fn a_plugin_that_another_user_can_change_is_not_run() {
    let world = World::new();
    let bin = world.dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    chmod(&bin, 0o755);
    let plugin = bin.join("plugin");
    std::fs::copy(env!("CARGO_BIN_EXE_msgarc-plugin-jsonl"), &plugin).unwrap();
    world.configure_raw(&format!(
        "[[source]]\nname = 'chat-main'\nplugin = {}\n[source.config]\npath = {}\n",
        literal(&plugin),
        literal(&world.input())
    ));
    world.write("a.jsonl", &[item("1", "하나")]);

    chmod(&plugin, 0o757);
    let run = world.msgarc(&["run", "ingest"]).failed();
    assert!(run.stdout.contains("another user"), "{}", run.stdout);
    chmod(&plugin, 0o755);
    chmod(&bin, 0o777);
    let run = world.msgarc(&["run", "ingest"]).failed();
    assert!(
        run.stdout.contains("another user"),
        "the folder counts too: {}",
        run.stdout
    );
    assert_eq!(world.items(), 0);
    chmod(&bin, 0o755);
    world.msgarc(&["run", "ingest"]).ok();
    assert_eq!(world.items(), 1);
}

/// The standard error of `msgarc daemon`, which must refuse to start. One that starts anyway is ended
/// and fails the test instead of running on.
#[cfg(unix)]
fn daemon_refused(world: &World) -> String {
    use std::io::Read;

    let mut child = world
        .command(&["daemon"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("the daemon started");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(status.code(), Some(1), "{stderr}");
    stderr
}

#[cfg(unix)]
#[test]
fn the_daemon_refuses_files_others_can_change_warns_about_readable_ones_and_keeps_its_own_private()
{
    let world = World::new();
    let config = world.dir.path().join("config/msgarc/config.toml");
    world.write("a.jsonl", &[item("1", "하나")]);
    chmod(&config, 0o646);
    let refused = daemon_refused(&world);
    assert!(
        refused.contains("config.toml") && refused.contains("another user"),
        "{refused}"
    );

    chmod(&config, 0o644);
    world.msgarc(&["run"]).ok();
    let log = world.daemon_log();
    assert!(
        log.contains("config.toml") && log.contains("read"),
        "a warning: {log}"
    );
    for created in ["archive.db", "logs/daemon.log", "logs/audit.log"] {
        let path = world.data().join(created);
        if path.exists() {
            assert_eq!(mode_of(&path) & 0o077, 0, "{created} is private");
        }
    }
    assert_eq!(
        mode_of(&world.data()) & 0o077,
        0,
        "the data folder is private"
    );
    world.stop_daemon();

    chmod(&world.data(), 0o777);
    let refused = daemon_refused(&world);
    assert!(refused.contains("another user"), "{refused}");
    chmod(&world.data(), 0o700);
    chmod(&world.data().join("archive.db"), 0o666);
    let refused = daemon_refused(&world);
    assert!(refused.contains("archive.db"), "{refused}");
}

#[cfg(unix)]
#[test]
fn the_daemon_refuses_a_folder_of_the_archive_and_files_beside_it_that_others_can_change() {
    let world = World::new();
    let shared = world.dir.path().join("shared");
    let db = shared.join("archive.db");
    world.configure_raw(&format!(
        "db = {}\n{}",
        literal(&db),
        world.source("chat-main", "", "")
    ));
    world.write("a.jsonl", &[item("1", "하나")]);
    std::fs::create_dir_all(&shared).unwrap();
    chmod(&shared, 0o777);
    let refused = daemon_refused(&world);
    assert!(
        refused.contains("another user") && refused.contains("shared"),
        "the folder of the archive, outside the data folder: {refused}"
    );

    chmod(&shared, 0o700);
    world.msgarc(&["run"]).ok();
    world.stop_daemon();
    for beside in ["archive.db-wal", "archive.db-shm", "archive.db.lock"] {
        let path = shared.join(beside);
        std::fs::write(&path, "").unwrap();
        chmod(&path, 0o666);
        let refused = daemon_refused(&world);
        assert!(
            refused.contains("another user") && refused.contains(beside),
            "{beside}: {refused}"
        );
        std::fs::remove_file(&path).unwrap();
    }
    world.msgarc(&["run"]).ok();
}

#[cfg(unix)]
#[test]
fn an_archive_lock_that_others_can_change_is_refused_before_it_is_taken() {
    let world = World::new();
    world.write("a.jsonl", &[item("1", "하나")]);
    std::fs::create_dir_all(world.data()).unwrap();
    chmod(&world.data(), 0o700);
    // Every user may write the lock, and the test holds it as another user's process would.
    let lock = world.data().join("archive.db.lock");
    let held = std::fs::File::create(&lock).unwrap();
    chmod(&lock, 0o666);
    held.try_lock().unwrap();

    let refused = daemon_refused(&world);
    assert!(
        refused.contains("another user") && refused.contains("archive.db.lock"),
        "the permissions, not the lock: {refused}"
    );
    drop(held);
}

#[cfg(unix)]
#[test]
fn plugin_check_keeps_the_folders_and_the_log_it_creates_private() {
    let world = World::new();
    world.write("a.jsonl", &[item("1", "하나")]);
    // Under the umask of a usual login shell, which leaves new files readable by every user.
    let check = world.command(&["plugin", "check", "chat-main", "--fetch"]);
    let mut shell = std::process::Command::new("sh");
    shell
        .args(["-c", "umask 022 && exec \"$0\" \"$@\""])
        .arg(check.get_program())
        .args(check.get_args());
    for (name, value) in check.get_envs() {
        if let Some(value) = value {
            shell.env(name, value);
        }
    }
    Run::from(shell.output().unwrap()).ok();
    for created in [
        "",
        "logs",
        "logs/plugin-chat-main.log",
        "plugin-state",
        "plugin-state/chat-main",
    ] {
        assert_eq!(
            mode_of(&world.data().join(created)) & 0o077,
            0,
            "{created:?} in the data folder is private"
        );
    }
}

#[test]
fn r27_requests_refused_for_their_arguments_headers_or_size_are_logged_too() {
    let world = archive(&http_scopes("127.0.0.1:0", ""));
    let address = http_address(&world);
    let mut mcp = McpProcess::start(&world, &[]);
    let (error, _) = tool_result(&mcp.send(call(1, "search", json!({"query": 5}), Some(NEW))));
    assert!(error);
    mcp.close();
    let mut unknown = McpProcess::start(&world, &["--scope", "nope"]);
    let (error, _) = tool_result(&unknown.send(call(1, "sources", json!({}), Some(NEW))));
    assert!(error);
    unknown.close();
    let list = request(1, "tools/list", json!({}), Some(NEW));
    assert_eq!(
        mcp_post(
            &address,
            Some(CLOUD_TOKEN),
            &list,
            &[("Origin", "http://evil.example")]
        )
        .status,
        403
    );
    assert_eq!(
        mcp_post(
            &address,
            Some(CLOUD_TOKEN),
            &json!("x".repeat(2_000_000)),
            &[],
        )
        .status,
        413
    );
    let lower = format!("bearer {CLOUD_TOKEN}");
    let reply = http(
        &address,
        "POST",
        &[
            ("Authorization", &lower),
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
            ("MCP-Protocol-Version", NEW),
            ("Mcp-Method", "tools/list"),
        ],
        &list.to_string(),
    );
    assert_eq!(
        reply.status, 200,
        "the scheme name is case-insensitive: {}",
        reply.body
    );

    let log = audit_log(&world);
    let has = |parts: &[&str]| {
        log.lines()
            .any(|line| parts.iter().all(|part| line.contains(part)))
    };
    assert!(
        has(&["via=stdio", "tool=search", "error=bad_argument"]),
        "{log}"
    );
    assert!(
        has(&[
            "via=stdio",
            "scope=\"nope\" tool=sources",
            "error=unknown_scope"
        ]),
        "{log}"
    );
    assert!(has(&["via=http", "refused", "403"]), "{log}");
    assert!(has(&["via=http", "refused", "413"]), "{log}");
}

#[cfg(unix)]
#[test]
fn a_plugin_linked_from_a_folder_others_can_change_is_not_run() {
    let world = World::new();
    let (bin, shared) = (
        world.dir.path().join("bin"),
        world.dir.path().join("shared"),
    );
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&shared).unwrap();
    chmod(&bin, 0o755);
    let target = shared.join("plugin");
    std::fs::copy(env!("CARGO_BIN_EXE_msgarc-plugin-jsonl"), &target).unwrap();
    let link = bin.join("plugin");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    world.configure_raw(&format!(
        "[[source]]\nname = 'chat-main'\nplugin = {}\n[source.config]\npath = {}\n",
        literal(&link),
        literal(&world.input())
    ));
    world.write("a.jsonl", &[item("1", "하나")]);
    chmod(&shared, 0o777);
    let run = world.msgarc(&["run", "ingest"]).failed();
    assert!(
        run.stdout.contains("another user"),
        "the folder of the target counts: {}",
        run.stdout
    );
    chmod(&shared, 0o755);
    world.msgarc(&["run", "ingest"]).ok();
}
