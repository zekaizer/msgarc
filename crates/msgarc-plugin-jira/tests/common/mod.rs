//! A fake Jira Data Center on a loopback port, and the plugin run as a process against it. The
//! fake records every request under a mutex; tests read the record after the plugin exits.

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

pub const TOKEN_ENV: &str = "MSGARC_TEST_JIRA_TOKEN";
pub const TOKEN: &str = "pat-6f1d0e2c9b8a7d3e";
/// 2026-12-01T03:00:20Z.
pub const T: i64 = 1_796_094_020_000;
/// The server's clock, which the `Date` of every answer gives.
pub const NOW: i64 = T + 3_600_000;
/// What every search asks after the user's JQL.
pub const ORDER: &str = " ORDER BY updated ASC, id ASC";
/// The proxy variables in the order `docs/design/plugins.md` gives, which is ureq's.
pub const PROXY_VARIABLES: [&str; 6] = [
    "ALL_PROXY",
    "all_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
];

/// Jira's way of writing a time: milliseconds and an offset without a colon.
pub fn jira_time(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms)
        .unwrap()
        .strftime("%Y-%m-%dT%H:%M:%S%.3f+0000")
        .to_string()
}

pub fn user(key: &str, name: &str) -> Value {
    json!({"key": key, "name": key, "displayName": name, "active": true})
}

pub struct FakeIssue {
    pub id: u64,
    pub key: String,
    pub summary: String,
    pub description: Option<String>,
    pub created: i64,
    pub updated: i64,
    pub creator: Option<Value>,
    pub security: Option<Value>,
    pub comments: Vec<Value>,
    pub histories: Vec<Value>,
}

/// An issue of project DEMO, created a day before `T`, by Ada.
pub fn issue(id: u64, updated: i64) -> FakeIssue {
    FakeIssue {
        id,
        key: format!("DEMO-{id}"),
        summary: format!("Issue {id}"),
        description: None,
        created: T - 86_400_000,
        updated,
        creator: Some(user("ada", "Ada Example")),
        security: None,
        comments: vec![],
        histories: vec![],
    }
}

impl FakeIssue {
    pub fn comment(mut self, id: u64, author: Option<Value>, body: &str, created: i64) -> Self {
        let mut comment = json!({
            "id": id.to_string(), "body": body,
            "created": jira_time(created), "updated": jira_time(created),
        });
        if let Some(author) = author {
            comment["author"] = author.clone();
            comment["updateAuthor"] = author;
        }
        self.comments.push(comment);
        self
    }

    /// `items` are `(field, fromString, toString)`.
    pub fn history(
        mut self,
        id: u64,
        author: Value,
        created: i64,
        items: &[(&str, &str, &str)],
    ) -> Self {
        let items: Vec<Value> = items
            .iter()
            .map(|(field, from, to)| {
                json!({"field": field, "fieldtype": "jira", "from": null, "fromString": from, "to": null, "toString": to})
            })
            .collect();
        self.histories.push(json!({
            "id": id.to_string(), "author": author, "created": jira_time(created), "items": items,
        }));
        self
    }

    fn json(&self, embed: usize) -> Value {
        let mut fields = json!({
            "summary": self.summary,
            "description": self.description,
            "created": jira_time(self.created),
            "updated": jira_time(self.updated),
            "comment": {
                "startAt": 0, "maxResults": embed, "total": self.comments.len(),
                "comments": self.comments.iter().take(embed).collect::<Vec<_>>(),
            },
        });
        if let Some(creator) = &self.creator {
            fields["creator"] = creator.clone();
        }
        if let Some(security) = &self.security {
            fields["security"] = security.clone();
        }
        json!({
            "id": self.id.to_string(),
            "key": self.key,
            "self": format!("https://jira.example.com/rest/api/2/issue/{}", self.id),
            "fields": fields,
            "changelog": {
                "startAt": 0, "maxResults": self.histories.len(), "total": self.histories.len(),
                "histories": self.histories,
            },
        })
    }
}

#[derive(Debug, Clone)]
pub struct Request {
    pub path: String,
    pub query: BTreeMap<String, String>,
    pub authorization: Option<String>,
    pub cookie: Option<String>,
}

impl Request {
    pub fn jql(&self) -> &str {
        &self.query["jql"]
    }

    pub fn start_at(&self) -> u32 {
        self.query["startAt"].parse().unwrap()
    }

    /// The `updated >= ` and `updated < ` bounds of a search.
    pub fn bounds(&self) -> (Option<i64>, i64) {
        let jql = self.jql();
        let number = |after: &str| -> Option<i64> {
            let at = jql.find(after)? + after.len();
            jql[at..].split(' ').next()?.parse().ok()
        };
        (
            number(" AND updated >= "),
            number(" AND updated < ").expect("every search has an upper bound"),
        )
    }
}

struct Reply {
    path: String,
    status: u16,
    headers: String,
    body: Vec<u8>,
}

type Hook = Box<dyn FnMut(&Request, &mut Vec<FakeIssue>) + Send>;

pub struct State {
    pub issues: Vec<FakeIssue>,
    pub requests: Vec<Request>,
    replies: VecDeque<Reply>,
    /// The most issues a search returns, whatever it asks.
    pub cap: usize,
    /// The comments a search embeds of an issue.
    pub embed: usize,
    /// The most comments a comment page holds.
    pub comment_page: usize,
    /// Whether answers carry a `Date` header.
    pub date: bool,
    /// A text of every search answer and what replaces it, for what a JSON value cannot hold.
    pub rewrite: Option<(String, String)>,
    after_search: Option<Hook>,
}

pub struct FakeJira {
    pub url: String,
    state: Arc<Mutex<State>>,
}

impl FakeJira {
    pub fn start() -> FakeJira {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State {
            issues: vec![],
            requests: vec![],
            replies: VecDeque::new(),
            cap: 1000,
            embed: 1000,
            comment_page: 1000,
            date: true,
            rewrite: None,
            after_search: None,
        }));
        let shared = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let state = shared.clone();
                std::thread::spawn(move || serve(stream.unwrap(), &state));
            }
        });
        FakeJira { url, state }
    }

    pub fn add(&self, issue: FakeIssue) {
        self.state.lock().unwrap().issues.push(issue);
    }

    pub fn set(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.state.lock().unwrap());
    }

    /// The next request to `path` gets this answer instead of Jira's.
    pub fn reply(
        &self,
        path: &str,
        status: u16,
        headers: &str,
        body: &(impl AsRef<[u8]> + ?Sized),
    ) {
        self.state.lock().unwrap().replies.push_back(Reply {
            path: path.to_string(),
            status,
            headers: headers.to_string(),
            body: body.as_ref().to_vec(),
        });
    }

    /// Runs on the issues after each search is answered.
    pub fn after_search(&self, hook: impl FnMut(&Request, &mut Vec<FakeIssue>) + Send + 'static) {
        self.state.lock().unwrap().after_search = Some(Box::new(hook));
    }

    pub fn requests(&self) -> Vec<Request> {
        self.state.lock().unwrap().requests.clone()
    }

    pub fn searches(&self) -> Vec<Request> {
        self.requests()
            .into_iter()
            .filter(|request| request.path == "/rest/api/2/search")
            .collect()
    }

    pub fn config(&self, extra: Value) -> Value {
        let mut config =
            json!({"base_url": self.url, "jql": "project = DEMO", "token_env": TOKEN_ENV});
        for (key, value) in extra.as_object().unwrap() {
            config[key] = value.clone();
        }
        config
    }
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap();
                out.push(u8::from_str_radix(hex, 16).unwrap());
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap()
}

fn serve(stream: TcpStream, state: &Mutex<State>) {
    let mut reader = BufReader::new(stream);
    let mut first = String::new();
    if reader.read_line(&mut first).unwrap_or(0) == 0 {
        return;
    }
    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':').unwrap();
        headers.insert(name.to_ascii_lowercase(), value.trim().to_string());
    }
    let target = first.split(' ').nth(1).unwrap();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let request = Request {
        path: path.to_string(),
        query: query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                (decode(name), decode(value))
            })
            .collect(),
        authorization: headers.get("authorization").cloned(),
        cookie: headers.get("cookie").cloned(),
    };
    let (status, extra, body, date) = {
        let mut state = state.lock().unwrap();
        state.requests.push(request.clone());
        let (status, extra, body) = answer(&mut state, &request);
        (status, extra, body, state.date)
    };
    let mut head = format!("HTTP/1.1 {status} X\r\n");
    if !extra.to_ascii_lowercase().contains("content-type") {
        head.push_str("Content-Type: application/json;charset=UTF-8\r\n");
    }
    if date {
        let now = jiff::Timestamp::from_millisecond(NOW).unwrap();
        let printer = jiff::fmt::rfc2822::DateTimePrinter::new();
        head.push_str(&format!(
            "Date: {}\r\n",
            printer.timestamp_to_rfc9110_string(&now).unwrap()
        ));
    }
    head.push_str("Set-Cookie: JSESSIONID=fake-session-id; Path=/; HttpOnly\r\n");
    head.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n{extra}\r\n",
        body.len()
    ));
    let mut stream = reader.into_inner();
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&body);
}

fn answer(state: &mut State, request: &Request) -> (u16, String, Vec<u8>) {
    if let Some(at) = state
        .replies
        .iter()
        .position(|reply| reply.path == request.path)
    {
        let reply = state.replies.remove(at).unwrap();
        return (reply.status, reply.headers, reply.body);
    }
    let ok = |body: Value| (200, String::new(), body.to_string().into_bytes());
    if request.path == "/rest/api/2/serverInfo" {
        return ok(
            json!({"baseUrl": "https://jira.example.com", "version": "10.3.26", "versionNumbers": [10, 3, 26], "deploymentType": "Server", "buildNumber": 10_030_026, "serverTitle": "Example Jira"}),
        );
    }
    if request.path == "/rest/api/2/search" {
        let jql = request.jql();
        if !jql.starts_with("(project = DEMO)") || !jql.ends_with(ORDER) {
            let error =
                json!({"errorMessages": [format!("fake: unexpected JQL {jql}")], "errors": {}});
            return (400, String::new(), error.to_string().into_bytes());
        }
        let (from, until) = request.bounds();
        let mut hits: Vec<&FakeIssue> = state
            .issues
            .iter()
            .filter(|issue| from.is_none_or(|from| issue.updated >= from) && issue.updated < until)
            .collect();
        hits.sort_by_key(|issue| (issue.updated, issue.id));
        let max: usize = request.query["maxResults"].parse().unwrap();
        let page: Vec<Value> = hits
            .iter()
            .skip(request.start_at() as usize)
            .take(max.min(state.cap))
            .map(|issue| issue.json(state.embed))
            .collect();
        let body = json!({"startAt": request.start_at(), "maxResults": max.min(state.cap), "total": hits.len(), "issues": page});
        if let Some(mut hook) = state.after_search.take() {
            hook(request, &mut state.issues);
            state.after_search = Some(hook);
        }
        let mut body = body.to_string();
        if let Some((from, to)) = &state.rewrite {
            body = body.replace(from, to);
        }
        return (200, String::new(), body.into_bytes());
    }
    let comment = request
        .path
        .strip_prefix("/rest/api/2/issue/")
        .and_then(|rest| rest.strip_suffix("/comment"));
    if let Some(issue) = comment.and_then(|id| state.issues.iter().find(|i| i.id.to_string() == id))
    {
        let start: usize = request.query["startAt"].parse().unwrap();
        let page: Vec<&Value> = issue
            .comments
            .iter()
            .skip(start)
            .take(state.comment_page)
            .collect();
        return ok(
            json!({"startAt": start, "maxResults": state.comment_page, "total": issue.comments.len(), "comments": page}),
        );
    }
    (
        404,
        String::new(),
        json!({"errorMessages": ["fake: no such resource"]})
            .to_string()
            .into_bytes(),
    )
}

pub struct Run {
    pub records: Vec<Value>,
    pub stdout: String,
    pub stderr: String,
    pub success: bool,
}

impl Run {
    pub fn ids(&self) -> Vec<&str> {
        self.of("item")
            .map(|item| item["id"].as_str().unwrap())
            .collect()
    }

    pub fn item(&self, id: &str) -> &Value {
        self.of("item")
            .filter(|item| item["id"] == id)
            .last()
            .unwrap()
    }

    pub fn cursors(&self) -> Vec<i64> {
        self.of("cursor")
            .map(|cursor| cursor["value"]["since"].as_i64().unwrap())
            .collect()
    }

    pub fn last_cursor(&self) -> Value {
        self.of("cursor")
            .last()
            .map(|cursor| cursor["value"].clone())
            .unwrap_or(Value::Null)
    }

    pub fn logs(&self) -> Vec<&str> {
        self.of("log")
            .map(|log| log["msg"].as_str().unwrap())
            .collect()
    }

    fn of<'a>(&'a self, kind: &'a str) -> impl Iterator<Item = &'a Value> {
        self.records
            .iter()
            .filter(move |record| record["type"] == kind)
    }
}

/// Runs `msgarc-plugin-jira` with `op`, `secrets` in the request, the stored `items` after the
/// request line, and `env` as `send` passes it.
pub fn plugin(
    op: &str,
    config: &Value,
    cursor: &Value,
    secrets: &[(&str, &str)],
    env: &[(&str, &str)],
    items: &[Value],
) -> Run {
    let state = tempfile::tempdir().unwrap();
    let mut request = json!({"protocol": 2, "op": op, "source": "jira", "cursor": cursor, "state_dir": state.path(), "config": config});
    if !secrets.is_empty() {
        request["secrets"] = secrets
            .iter()
            .map(|(name, value)| (name.to_string(), json!(value)))
            .collect::<serde_json::Map<_, _>>()
            .into();
    }
    send(&request, env, items)
}

/// Runs `msgarc-plugin-jira` with the request line `request`, the stored `items` after it, and
/// `env` on top of the test's environment without the token variable and without the variables
/// that name a proxy or except a host from one: no test depends on the shell that runs it.
pub fn send(request: &Value, env: &[(&str, &str)], items: &[Value]) -> Run {
    let mut command = Command::new(env!("CARGO_BIN_EXE_msgarc-plugin-jira"));
    for name in PROXY_VARIABLES.iter().chain(&["NO_PROXY", "no_proxy"]) {
        command.env_remove(name);
    }
    command
        .env_remove(TOKEN_ENV)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in env {
        command.env(name, value);
    }
    let mut child = command.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{request}").unwrap();
    for item in items {
        writeln!(stdin, "{item}").unwrap();
    }
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    Run {
        records: stdout
            .lines()
            .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}")))
            .collect(),
        stdout,
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        success: output.status.success(),
    }
}

/// A fetch with the token in the request.
pub fn fetch(config: &Value, cursor: &Value) -> Run {
    plugin("fetch", config, cursor, &[(TOKEN_ENV, TOKEN)], &[], &[])
}
