//! The world of one end-to-end test: its own configuration, data, input folder and daemon.

#![allow(dead_code)]

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags};

/// A configuration folder, a data folder, an input folder and a control address of their own.
pub struct World {
    pub dir: tempfile::TempDir,
    /// The daemon this test started in the foreground, if one runs.
    daemon: RefCell<Option<Child>>,
    /// Environment variables for the next daemon this world starts.
    daemon_env: RefCell<Vec<(String, String)>>,
}

static WORLDS: AtomicUsize = AtomicUsize::new(0);

pub fn literal(path: &Path) -> String {
    let text = path.to_str().expect("temporary paths are Unicode");
    assert!(
        !text.contains('\''),
        "a TOML literal string cannot hold a quote"
    );
    format!("'{text}'")
}

impl World {
    pub fn new() -> World {
        let world = World {
            dir: tempfile::tempdir().unwrap(),
            daemon: RefCell::new(None),
            daemon_env: RefCell::new(Vec::new()),
        };
        std::fs::create_dir_all(world.dir.path().join("config/msgarc")).unwrap();
        std::fs::create_dir_all(world.input()).unwrap();
        world.configure("", "");
        world
    }

    pub fn input(&self) -> PathBuf {
        self.dir.path().join("in")
    }

    pub fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    pub fn source(&self, name: &str, source_keys: &str, plugin_keys: &str) -> String {
        format!(
            "[[source]]\nname = '{name}'\nplugin = {}\n{source_keys}\n[source.config]\npath = {}\n{plugin_keys}\n",
            literal(Path::new(env!("CARGO_BIN_EXE_msgarc-plugin-jsonl"))),
            literal(&self.input()),
        )
    }

    /// One source named `chat-main` that reads the input folder. The arguments are extra TOML lines
    /// for the source table and for the plugin's own configuration.
    pub fn configure(&self, source_keys: &str, plugin_keys: &str) {
        self.configure_raw(&self.source("chat-main", source_keys, plugin_keys));
    }

    /// Replaces the configuration. A running daemon is stopped: it reads the configuration only when
    /// it starts, and the next `run` starts a new one.
    pub fn configure_raw(&self, sources: &str) {
        let text = format!(
            "[storage]\ndata_dir = {}\n\n{sources}",
            literal(&self.data())
        );
        std::fs::write(self.dir.path().join("config/msgarc/config.toml"), text).unwrap();
        self.stop_daemon();
    }

    /// Plugin configuration that makes the jsonl plugin wait after `records` records until `release`
    /// is called. The test decides when the plugin goes on, so it never guesses a pause.
    pub fn hold_after(&self, records: u64) -> String {
        format!(
            "hold_after_records = {records}\nhold_until = {}",
            literal(&self.dir.path().join("release"))
        )
    }

    /// Lets a plugin that `hold_after` keeps waiting go on.
    pub fn release(&self) {
        std::fs::write(self.dir.path().join("release"), "").unwrap();
    }

    /// The control address of this world: a socket path on Unix, a pipe name on Windows.
    pub fn control(&self) -> String {
        if cfg!(windows) {
            format!("msgarc-test-{}-{}", std::process::id(), self.number())
        } else {
            self.dir
                .path()
                .join("run")
                .join("control.sock")
                .to_str()
                .unwrap()
                .to_string()
        }
    }

    fn number(&self) -> usize {
        // The temporary folder is unique, so its name tells worlds apart within this process.
        let name = self
            .dir
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        name.bytes()
            .fold(WORLDS.load(Ordering::Relaxed), |hash, byte| {
                hash.wrapping_mul(31).wrapping_add(byte as usize)
            })
    }

    /// An environment variable for the daemon of this world, from its next start on.
    pub fn daemon_env(&self, name: &str, value: &str) {
        self.daemon_env
            .borrow_mut()
            .push((name.to_string(), value.to_string()));
        self.stop_daemon();
    }

    /// Starts `msgarc daemon` in the foreground unless one runs, and waits until it answers.
    pub fn ensure_daemon(&self) {
        // A daemon that answers runs, whether this test started it or `msgarc start` did.
        if self.msgarc(&["status"]).code == Some(0) {
            return;
        }
        // One that does not answer but still exists is shutting down after `msgarc stop`: it holds
        // the address and the archive until it has exited.
        if let Some(mut child) = self.daemon.borrow_mut().take() {
            let deadline = Instant::now() + Duration::from_secs(60);
            while child.try_wait().unwrap().is_none() {
                assert!(Instant::now() < deadline, "the stopped daemon did not exit");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let mut command = self.command(&["daemon"]);
        for (name, value) in self.daemon_env.borrow().iter() {
            command.env(name, value);
        }
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.msgarc(&["status"]).code != Some(0) {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("the daemon exited with {status}: {}", self.daemon_log());
            }
            assert!(Instant::now() < deadline, "the daemon did not answer");
            std::thread::sleep(Duration::from_millis(20));
        }
        *self.daemon.borrow_mut() = Some(child);
    }

    /// Asks the daemon of this world to stop, if one answers, and waits for the one this test started.
    pub fn stop_daemon(&self) {
        let _ = self
            .command(&["stop"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if let Some(mut child) = self.daemon.borrow_mut().take() {
            let deadline = Instant::now() + Duration::from_secs(30);
            while child.try_wait().unwrap().is_none() {
                if Instant::now() > deadline {
                    let _ = child.kill();
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    /// Ends the daemon this test started without letting it stop cleanly, as a crash would.
    pub fn kill_daemon(&self) {
        let mut child = self.daemon.borrow_mut().take().expect("a daemon runs");
        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// Waits for the daemon this test started to exit on its own and returns its exit code.
    pub fn wait_daemon_exit(&self, timeout: Duration) -> Option<i32> {
        let mut child = self.daemon.borrow_mut().take().expect("a daemon runs");
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status.code();
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("the daemon did not exit within {timeout:?}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn daemon_pid(&self) -> Option<u32> {
        self.daemon.borrow().as_ref().map(Child::id)
    }

    /// Waits until the daemon log holds `text`: the daemon's own statement that a step happened.
    pub fn wait_until_logged(&self, text: &str) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !self.daemon_log().contains(text) {
            assert!(
                Instant::now() < deadline,
                "the daemon never logged {text:?}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    pub fn daemon_log(&self) -> String {
        std::fs::read_to_string(self.data().join("logs").join("daemon.log")).unwrap_or_default()
    }

    pub fn write(&self, file: &str, lines: &[String]) {
        std::fs::write(
            self.input().join(file),
            lines
                .iter()
                .map(|line| format!("{line}\n"))
                .collect::<String>(),
        )
        .unwrap();
    }

    pub fn append(&self, file: &str, lines: &[String]) {
        use std::io::Write;
        let mut handle = std::fs::OpenOptions::new()
            .append(true)
            .open(self.input().join(file))
            .unwrap();
        for line in lines {
            writeln!(handle, "{line}").unwrap();
        }
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_msgarc"));
        let config_home = self.dir.path().join("config");
        // The configuration folder comes from one of these, depending on the platform.
        command
            .args(args)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("APPDATA", &config_home)
            .env("MSGARC_CONTROL", self.control());
        command
    }

    /// Runs `msgarc` with `args`. `run` goes to the daemon of this world, which is started first, and
    /// waits for the job; `run_queued` sends it without waiting.
    pub fn msgarc(&self, args: &[&str]) -> Run {
        let mut args = args.to_vec();
        if args.first() == Some(&"search") {
            self.ensure_daemon();
        }
        if args.first() == Some(&"run") {
            self.ensure_daemon();
            if !args.contains(&"--wait") {
                args.push("--wait");
            }
        }
        Run::from(self.command(&args).output().unwrap())
    }

    /// `msgarc run` without `--wait`.
    pub fn run_queued(&self, args: &[&str]) -> Run {
        self.ensure_daemon();
        let mut all = vec!["run"];
        all.extend_from_slice(args);
        Run::from(self.command(&all).output().unwrap())
    }

    pub fn spawn(&self, args: &[&str]) -> Child {
        self.command(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    pub fn db(&self) -> Connection {
        let connection = Connection::open_with_flags(
            self.data().join("archive.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        connection.busy_timeout(Duration::from_secs(5)).unwrap();
        connection
    }

    pub fn count(&self, sql: &str) -> i64 {
        self.db().query_row(sql, [], |row| row.get(0)).unwrap()
    }

    pub fn items(&self) -> i64 {
        self.count("SELECT count(*) FROM items")
    }

    /// Every stored item as `id|text`, for comparing two archives.
    pub fn dump(&self) -> Vec<String> {
        let db = self.db();
        let mut statement = db
            .prepare(
                "SELECT i.src_item_id || '|' || i.text || '|' || i.ts_ms || '|' || i.sender_name || '|' || c.src_container_id
                 FROM items i JOIN containers c ON c.id = i.container_id WHERE i.deleted_at IS NULL ORDER BY i.src_item_id",
            )
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|row| row.unwrap())
            .collect()
    }

    pub fn cursor(&self) -> Option<String> {
        self.db()
            .query_row(
                "SELECT cursor FROM sources WHERE name = 'chat-main'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// The status and error text of the most recent ingest run.
    pub fn last_ingest(&self) -> (String, String) {
        self.db()
            .query_row(
                "SELECT status, coalesce(error, '') FROM job_runs WHERE stage = 'ingest' ORDER BY id DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    }

    /// Waits until `sql` returns a value that `ready` accepts, while another process writes the archive.
    pub fn wait_for(&self, sql: &str, ready: impl Fn(i64) -> bool) -> i64 {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let path = self.data().join("archive.db");
            let value = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .and_then(|db| db.query_row(sql, [], |row| row.get::<_, i64>(0)));
            match value {
                Ok(value) if ready(value) => return value,
                _ if Instant::now() > deadline => panic!("timed out waiting for {sql}"),
                _ => std::thread::sleep(Duration::from_millis(1)),
            }
        }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.stop_daemon();
    }
}

pub struct Run {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl From<Output> for Run {
    fn from(output: Output) -> Run {
        Run {
            code: output.status.code(),
            stdout: String::from_utf8(output.stdout).expect("msgarc prints UTF-8"),
            stderr: String::from_utf8(output.stderr).expect("msgarc prints UTF-8"),
        }
    }
}

impl Run {
    #[track_caller]
    pub fn ok(self) -> Run {
        assert_eq!(
            self.code,
            Some(0),
            "stdout: {}\nstderr: {}",
            self.stdout,
            self.stderr
        );
        self
    }

    #[track_caller]
    pub fn failed(self) -> Run {
        assert_eq!(
            self.code,
            Some(1),
            "stdout: {}\nstderr: {}",
            self.stdout,
            self.stderr
        );
        self
    }
}

pub fn item(id: &str, text: &str) -> String {
    serde_json::json!({
        "type": "item", "id": id, "container": {"id": "r1", "name": "가족방"},
        "sender": {"id": "u1", "name": "홍길동"}, "ts": "2026-11-27T19:35:00+09:00", "text": text
    })
    .to_string()
}

/// A `log` record as a line of an input file: the jsonl plugin passes it on as it is.
pub fn log(level: &str, msg: &str) -> String {
    serde_json::json!({"type": "log", "level": level, "msg": msg}).to_string()
}

pub fn numbered(range: std::ops::Range<usize>) -> Vec<String> {
    range
        .map(|i| item(&format!("m{i:05}"), &format!("메시지 번호{i}")))
        .collect()
}

/// Runs a broken source twice: once where the breakage follows a cursor, once where no cursor precedes it.
#[track_caller]
pub fn assert_run_fails(world: &World, expected_error: &str, committed: i64) {
    let run = world.msgarc(&["run"]).failed();
    assert!(run.stdout.contains("failed"), "{}", run.stdout);
    let (status, error) = world.last_ingest();
    assert_eq!(status, "failed");
    assert!(
        error.contains(expected_error),
        "{error:?} does not mention {expected_error:?}"
    );
    assert_eq!(world.items(), committed);
}

pub fn python() -> Option<&'static str> {
    ["python3", "python"].into_iter().find(|name| {
        Command::new(name)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    })
}

/// A source whose plugin is the Python script `body`, with `request` bound to the parsed request.
/// Returns None when no interpreter is available.
pub fn python_source(world: &World, name: &str, body: &str, source_keys: &str) -> Option<String> {
    let python = python()?;
    let script = world.dir.path().join(format!("{name}.py"));
    let prelude = "import json, os, sys, time\nrequest = json.loads(sys.stdin.readline())\n";
    std::fs::write(&script, format!("{prelude}{body}")).unwrap();
    Some(format!(
        "[[source]]\nname = '{name}'\nplugin = '{python}'\nargs = [{}]\n{source_keys}\n",
        literal(&script)
    ))
}

pub const DESCRIBE: &str = r#"if request["op"] == "describe":
    print(json.dumps({"protocol": 2, "name": "script", "kind": "chat"}))
    sys.exit(0)
"#;

pub fn python_item(id: &str) -> String {
    format!(
        r#"print(json.dumps({{"type": "item", "id": "{id}", "container": {{"id": "c"}}, "sender": {{"name": "n"}}, "ts": "2026-11-27T19:35:00+09:00", "text": "주간회의 {id}"}}, ensure_ascii=False), flush=True)
"#
    )
}

/// The body of a plugin script that is a wrapper around the reader it starts, as `python wrapper.py`
/// is: it writes two items and a cursor, then waits until `release` exists. The reader stays in the
/// process group and the Job Object of the plugin and waits for `release` too. Its pid is renamed
/// into place at `pid_file` before the first line, so the file is whole and there once the host
/// has a line.
pub fn python_wrapper(pid_file: &Path, release: &Path) -> String {
    format!(
        r#"{DESCRIBE}import subprocess
release = {release:?}
child = subprocess.Popen([sys.executable, "-c", "import os, time\nwhile not os.path.exists(%r):\n    time.sleep(0.01)\n" % release], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
open({pid:?} + ".tmp", "w").write(str(child.pid))
os.replace({pid:?} + ".tmp", {pid:?})
{}{}print(json.dumps({{"type": "cursor", "value": 2}}), flush=True)
while not os.path.exists(release):
    time.sleep(0.01)
"#,
        python_item("1"),
        python_item("2"),
        pid = pid_file.to_str().unwrap(),
        release = release.to_str().unwrap(),
    )
}

/// Whether a process with this id exists.
pub fn process_alive(pid: u32) -> bool {
    if cfg!(windows) {
        let output = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .any(|word| word == pid.to_string())
    } else {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    }
}

/// The pid that `msgarc status` reports.
pub fn status_pid(status: &str) -> u32 {
    let line = status
        .lines()
        .find(|line| line.starts_with("daemon: running, pid "))
        .expect("a status line");
    line.trim_start_matches("daemon: running, pid ")
        .parse()
        .unwrap()
}

/// A command that runs in the background while the test goes on, and whose output is read later.
pub struct Started(Child);

pub trait OutputLater {
    fn output_later(&mut self) -> Started;
}

impl OutputLater for Command {
    fn output_later(&mut self) -> Started {
        Started(
            self.stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    }
}

impl Started {
    pub fn finish(self) -> Run {
        Run::from(self.0.wait_with_output().unwrap())
    }
}

/// An embedding endpoint for tests, speaking the OpenAI embeddings API on loopback. A text's vector
/// comes from the topic words it holds, so that texts of one topic are close whatever their words.
pub struct FakeEmbedder {
    pub url: String,
    state: std::sync::Arc<FakeEmbedState>,
}

#[derive(Default)]
struct FakeEmbedState {
    inputs: std::sync::Mutex<Vec<String>>,
    requests: AtomicUsize,
    /// Another model behind the same name: every vector is turned around.
    swapped: std::sync::atomic::AtomicBool,
    /// Every request is refused with 401, as with a wrong API key.
    refusing: std::sync::atomic::AtomicBool,
    /// The body of a refusal, when it is not the default one.
    refusal: std::sync::Mutex<Option<String>>,
}

const TOPICS: [&[&str]; 4] = [
    &["병원", "정형외과", "진료", "치과", "검진"],
    &["저녁", "점심", "식당", "밥"],
    &["회의", "미팅", "안건"],
    &["여행", "비행기", "숙소"],
];

fn topical(text: &str, swapped: bool) -> Vec<f32> {
    let mut vector = vec![0.0f32; 12];
    for (topic, words) in TOPICS.iter().enumerate() {
        if words.iter().any(|word| text.contains(word)) {
            vector[topic] += 1.0;
        }
    }
    for (i, byte) in blake3::hash(text.as_bytes()).as_bytes()[..8]
        .iter()
        .enumerate()
    {
        vector[4 + i] = f32::from(*byte) / 2550.0;
    }
    if swapped {
        vector.reverse();
    }
    vector
}

impl FakeEmbedder {
    pub fn start() -> FakeEmbedder {
        use std::io::{BufRead, BufReader, Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let state = std::sync::Arc::new(FakeEmbedState::default());
        let shared = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let state = shared.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream);
                    let mut length = 0;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some(value) =
                            line.to_ascii_lowercase().strip_prefix("content-length:")
                        {
                            length = value.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut body = vec![0; length];
                    if reader.read_exact(&mut body).is_err() {
                        return;
                    }
                    let request: serde_json::Value =
                        serde_json::from_slice(&body).unwrap_or_default();
                    let inputs: Vec<String> = request["input"]
                        .as_array()
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(|i| i.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    state.requests.fetch_add(1, Ordering::SeqCst);
                    state.inputs.lock().unwrap().extend(inputs.iter().cloned());
                    let mut stream = reader.into_inner();
                    if state.refusing.load(Ordering::SeqCst) {
                        let answer = state
                            .refusal
                            .lock()
                            .unwrap()
                            .clone()
                            .unwrap_or_else(|| r#"{"error": "invalid api key"}"#.to_string());
                        let _ = write!(
                            stream,
                            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                            answer.len()
                        );
                        return;
                    }
                    let swapped = state.swapped.load(Ordering::SeqCst);
                    let data: Vec<serde_json::Value> = inputs
                        .iter()
                        .enumerate()
                        .map(|(i, text)| serde_json::json!({"index": i, "embedding": topical(text, swapped)}))
                        .collect();
                    let answer = serde_json::json!({"object": "list", "data": data}).to_string();
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                        answer.len()
                    );
                });
            }
        });
        FakeEmbedder { url, state }
    }

    /// Puts another model behind the same name.
    pub fn swap(&self) {
        self.state.swapped.store(true, Ordering::SeqCst);
    }

    /// Refuses every request from now on, or answers again.
    pub fn refuse(&self, refusing: bool) {
        self.state.refusing.store(refusing, Ordering::SeqCst);
    }

    /// Refuses every request from now on, with `body` as the text of the answer.
    pub fn refuse_with(&self, body: &str) {
        *self.state.refusal.lock().unwrap() = Some(body.to_string());
        self.refuse(true);
    }

    /// Every text it was asked to embed.
    pub fn inputs(&self) -> Vec<String> {
        self.state.inputs.lock().unwrap().clone()
    }

    pub fn requests(&self) -> usize {
        self.state.requests.load(Ordering::SeqCst)
    }

    /// The `[embed]` table for this endpoint.
    pub fn section(&self, extra: &str) -> String {
        format!(
            "[embed]\nbase_url = '{}'\nmodel = 'fake'\nbatch_size = 4\n{extra}\n",
            self.url
        )
    }
}

/// An item at a time of day, `HH:MM`, on 2026-11-27.
pub fn timed(id: &str, at: &str, text: &str) -> String {
    serde_json::json!({
        "type": "item", "id": id, "container": {"id": "r1", "name": "가족방"},
        "sender": {"id": "u1", "name": "홍길동"}, "ts": format!("2026-11-27T{at}:00+09:00"), "text": text
    })
    .to_string()
}
