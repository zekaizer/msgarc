//! Running a source plugin and checking what it writes (`docs/design/plugins.md`).

use std::env::VarError;
use std::fmt;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use base64::Engine;
use msgarc_protocol::{
    Annotation, MAX_LINE_BYTES, Op, PROTOCOL_VERSION, Part, Request, Secrets, TextLine, TextRef,
};

use crate::config::{Config, SourceConfig};
use crate::{Error, Result, platform};

pub use msgarc_protocol::{Describe, Missing};

pub type Value = serde_json::Value;
pub type Record = msgarc_protocol::Record<Value>;
pub type Item = msgarc_protocol::Item<Value>;

/// Why a plugin run counts as failed (R22).
#[derive(Debug)]
pub enum PluginError {
    Start(std::io::Error),
    Io(std::io::Error),
    /// A line that breaks the format rules. Lines are counted from 1.
    Line {
        number: u64,
        reason: String,
    },
    /// A record that is well-formed but that the host cannot accept.
    Invalid(String),
    /// The process ended with a failure status. None when a signal ended it.
    Exit(Option<i32>),
    NoDone,
    AfterDone,
    Idle(Duration),
    Describe(String),
    /// The answer to `attachment` broke its rules.
    Attachment(String),
    /// The answer to `annotate` broke its rules.
    Annotate(String),
}

impl fmt::Display for PluginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PluginError::Start(source) => write!(f, "the plugin could not be started: {source}"),
            PluginError::Io(source) => write!(f, "reading from the plugin failed: {source}"),
            PluginError::Line { number, reason } => write!(f, "line {number}: {reason}"),
            PluginError::Invalid(reason) => write!(f, "{reason}"),
            PluginError::Exit(Some(code)) => write!(f, "the plugin exited with code {code}"),
            PluginError::Exit(None) => write!(f, "the plugin was ended by a signal"),
            PluginError::NoDone => write!(f, "the plugin ended without a done record"),
            PluginError::AfterDone => write!(f, "the plugin wrote a line after the done record"),
            PluginError::Idle(limit) => write!(f, "no output for {} seconds", limit.as_secs_f64()),
            PluginError::Describe(reason) => write!(f, "describe: {reason}"),
            PluginError::Attachment(reason) => write!(f, "attachment: {reason}"),
            PluginError::Annotate(reason) => write!(f, "annotate: {reason}"),
        }
    }
}

/// What the host asks of the plugin of one source. Implemented by [`ProcessPlugin`] and by test fakes.
pub trait Plugin {
    fn describe(&self) -> Result<Describe>;

    /// Passes every `item`, `delete`, `cursor` and `log` record to `sink`, in the order the plugin
    /// wrote them.
    ///
    /// Returns Ok only when the plugin finished normally: a `done` record as its last line and a
    /// successful exit. An error from `sink` ends the plugin and is returned unchanged.
    fn fetch(
        &self,
        cursor: Option<&Value>,
        sink: &mut dyn FnMut(Record) -> Result<()>,
    ) -> Result<()>;

    /// Passes the bytes of the original behind `reference` to `sink`, in order.
    ///
    /// Returns `Ok(Some(..))` when the plugin answered that it cannot hand the original out: whether
    /// it is gone or only unavailable now, and its reason. `sink` may have received bytes before.
    fn attachment(
        &self,
        reference: &str,
        sink: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<Option<(Missing, String)>>;

    /// Has the plugin delete its owned originals with these hashes. Returns the bytes it freed;
    /// an original it no longer had counts as none.
    fn discard(&self, hashes: &[String]) -> Result<u64>;

    /// What the plugin says of each of `items` now, in their order.
    fn annotate(&self, items: &[Item]) -> Result<Vec<Annotated>>;
}

/// What a plugin says of one stored item in its answer to `annotate`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Annotated {
    pub category: Option<String>,
    /// Aliases to add to the container of the item (ADR 0020).
    pub aliases: Vec<String>,
}

/// A plugin that is an executable, started once per call.
pub struct ProcessPlugin<'a> {
    source: String,
    program: PathBuf,
    args: Vec<String>,
    config: Value,
    /// The folder named in the request. The plugin keeps its own state there.
    state_dir: String,
    working_dir: PathBuf,
    idle_timeout: Duration,
    extra_env: Vec<String>,
    secrets: Vec<String>,
    /// Receives the plugin's stderr and its `log` records.
    log_file: PathBuf,
    /// When set, the plugin is ended and the call fails with `Error::Cancelled`.
    cancel: Option<Cancel<'a>>,
}

/// The cancel flag of a plugin.
#[derive(Clone)]
enum Cancel<'a> {
    Borrowed(&'a AtomicBool),
    Shared(Arc<AtomicBool>),
}

impl Cancel<'_> {
    fn flag(&self) -> &AtomicBool {
        match self {
            Cancel::Borrowed(flag) => flag,
            Cancel::Shared(flag) => flag,
        }
    }
}

impl<'a> ProcessPlugin<'a> {
    /// Prepares the folders the plugin of `source` needs. Starts nothing.
    /// Refuses an executable that another user could replace: it would run with this user's rights.
    /// The executable is judged after links are followed, and so are the folder named in the
    /// configuration and, for a link, the folder of its target.
    fn check_program(&self) -> Result<()> {
        let target = platform::link_target(&self.program);
        let folders = [Some(self.program.as_path()), target.as_deref()]
            .into_iter()
            .flatten()
            .filter_map(|path| path.parent())
            .filter(|folder| !folder.as_os_str().is_empty());
        for path in std::iter::once(self.program.as_path()).chain(folders) {
            // A missing executable fails to start with its own error.
            if let Ok(platform::Exposure::Writable(how)) = platform::exposure(path) {
                return Err(Error::Plugin(PluginError::Start(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "another user can change {}: {how}; msgarc does not run it",
                        path.display()
                    ),
                ))));
            }
        }
        Ok(())
    }

    pub fn for_source(config: &Config, source: &SourceConfig) -> Result<ProcessPlugin<'static>> {
        let create = |dir: &std::path::Path| {
            std::fs::create_dir_all(dir)
                .map_err(|e| Error::Io(format!("creating {}", dir.display()), e))
        };
        let logs = config.data_dir.join("logs");
        create(&logs)?;
        let (state_dir, working_dir) = match &source.state_dir {
            // A folder the configuration names is on the machine where the plugin runs, which may be another one.
            Some(explicit) => (explicit.clone(), config.data_dir.clone()),
            None => {
                let dir = config.data_dir.join("plugin-state").join(&source.name);
                create(&dir)?;
                let text = dir.to_str().ok_or_else(|| {
                    Error::Config(format!(
                        "the state folder {} is not valid Unicode",
                        dir.display()
                    ))
                })?;
                (text.to_string(), dir)
            }
        };
        if platform::working_dir_too_long(&working_dir) {
            return Err(Error::Config(format!(
                "source {:?}: the working folder {} is too long to start a process in",
                source.name,
                working_dir.display()
            )));
        }
        Ok(ProcessPlugin {
            source: source.name.clone(),
            program: source.plugin.clone(),
            args: source.args.clone(),
            config: source.config.clone(),
            state_dir,
            working_dir,
            idle_timeout: source.idle_timeout,
            extra_env: source.env.clone(),
            secrets: source.secrets.clone(),
            log_file: logs.join(format!("plugin-{}.log", source.name)),
            cancel: None,
        })
    }

    /// Makes every call watch `flag`: once it is set, the plugin is ended and the call fails with
    /// `Error::Cancelled`, also while the plugin writes nothing.
    pub fn cancelled_by(self, flag: &'a AtomicBool) -> ProcessPlugin<'a> {
        ProcessPlugin {
            cancel: Some(Cancel::Borrowed(flag)),
            ..self
        }
    }

    /// `cancelled_by` with a flag that the plugin keeps a share of.
    pub fn cancelled_by_shared(self, flag: Arc<AtomicBool>) -> ProcessPlugin<'a> {
        ProcessPlugin {
            cancel: Some(Cancel::Shared(flag)),
            ..self
        }
    }

    fn cancel_flag(&self) -> Option<&AtomicBool> {
        self.cancel.as_ref().map(Cancel::flag)
    }

    fn open_log(&self) -> std::io::Result<std::fs::File> {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log_file)
    }

    /// Appends a line to the plugin's log file, which is diagnostics: a failure to write is let go.
    fn note(&self, line: &str) {
        if let Ok(mut log) = self.open_log() {
            let _ = writeln!(log, "{line}");
        }
    }

    /// Why only `fetch` needs every secret: ADR 0018.
    fn secrets(&self, op: Op) -> Result<Secrets> {
        let read = |name: &String| {
            let refused = |kind: ErrorKind, problem: &str| {
                Error::Plugin(PluginError::Start(std::io::Error::new(
                    kind,
                    format!("the secret {name} of source {:?} {problem}", self.source),
                )))
            };
            match std::env::var(name) {
                Ok(value) => Ok((name.clone(), value)),
                Err(VarError::NotPresent) => Err(refused(
                    ErrorKind::NotFound,
                    "is not set in the environment of msgarc",
                )),
                Err(VarError::NotUnicode(_)) => Err(refused(
                    ErrorKind::InvalidData,
                    "is set in the environment of msgarc, but its value is not UTF-8",
                )),
            }
        };
        match op {
            Op::Describe => Ok(Secrets::default()),
            Op::Fetch => self.secrets.iter().map(read).collect(),
            Op::Attachment | Op::Discard | Op::Annotate | Op::Read => Ok(self
                .secrets
                .iter()
                .filter_map(|name| read(name).ok())
                .collect()),
        }
    }

    /// Starts the plugin with its stdin and stdout piped.
    fn start(&self) -> Result<(std::process::Child, platform::ProcessGroup)> {
        self.check_program()?;
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .current_dir(&self.working_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(
                self.open_log()
                    .map_err(|e| Error::Io(format!("opening {}", self.log_file.display()), e))?,
            )
            .env_clear()
            .env(platform::PYTHONUTF8, "1");
        for name in platform::PLUGIN_ENV
            .iter()
            .copied()
            .chain(self.extra_env.iter().map(String::as_str))
        {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        platform::spawn_grouped(&mut command).map_err(|e| Error::Plugin(PluginError::Start(e)))
    }

    /// What reads texts of the source through the op `read`. The plugin starts with the first text.
    pub fn texts(self, limit: Duration) -> PluginTexts<'a> {
        PluginTexts {
            plugin: self,
            limit,
            state: Reading::Idle,
        }
    }

    /// Starts the plugin, sends one request and passes each output line to `on_line`.
    /// Returns Ok after the output ended and the process exited successfully.
    fn exchange(
        &self,
        op: Op,
        cursor: Option<&Value>,
        reference: Option<&str>,
        hashes: &[String],
        on_line: &mut dyn FnMut(u64, &str) -> Result<()>,
    ) -> Result<()> {
        self.exchange_with(op, cursor, reference, hashes, Vec::new(), on_line)
    }

    /// `exchange`, with `input` written to the plugin after the request line.
    fn exchange_with(
        &self,
        op: Op,
        cursor: Option<&Value>,
        reference: Option<&str>,
        hashes: &[String],
        input: Vec<u8>,
        on_line: &mut dyn FnMut(u64, &str) -> Result<()>,
    ) -> Result<()> {
        let secrets = self.secrets(op)?;
        let request = Request {
            protocol: PROTOCOL_VERSION,
            op,
            source: self.source.clone(),
            cursor: cursor.cloned(),
            state_dir: self.state_dir.clone(),
            config: self.config.clone(),
            reference: reference.map(str::to_string),
            hashes: hashes.to_vec(),
            secrets,
        };
        let mut request_line =
            serde_json::to_vec(&request).expect("a request has only string keys");
        request_line.push(b'\n');
        request_line.extend(input);

        let (child, group) = self.start()?;
        let mut process = Started { child, group };

        let mut stdin = process.child.stdin.take().expect("stdin is piped");
        let stdout = process.child.stdout.take().expect("stdout is piped");
        // A plugin that does not read its request must not block the host on a full pipe. Neither pipe
        // thread is joined: a descendant that left the process tree of the plugin can hold a pipe open
        // for as long as it runs. Each thread ends with its pipe, the reader also at the first line
        // after the call returned.
        std::thread::spawn(move || {
            let _ = stdin.write_all(&request_line);
        });
        // The bound gives back-pressure: a plugin cannot outrun the database by more than this many
        // lines. A line of an original may be 8 MB, so only one waits while another is written.
        let ahead = if op == Op::Attachment { 1 } else { 64 };
        let (sender, receiver) = mpsc::sync_channel(ahead);
        std::thread::spawn(move || {
            let mut stdout = BufReader::new(stdout);
            loop {
                let line = read_line(&mut stdout, MAX_LINE_BYTES);
                let last = !matches!(line, Ok(Some(_)));
                if sender.send(line).is_err() || last {
                    break;
                }
            }
        });

        let mut number = 0;
        let mut last_output = Instant::now();
        let read = loop {
            if cancelled(self.cancel_flag()) {
                break Err(Error::Cancelled);
            }
            let idle_left = self.idle_timeout.saturating_sub(last_output.elapsed());
            if idle_left.is_zero() {
                break Err(Error::Plugin(PluginError::Idle(self.idle_timeout)));
            }
            // Wake regularly to see the cancel flag, which a plugin that writes nothing would hide.
            match receiver.recv_timeout(idle_left.min(CANCEL_POLL)) {
                Ok(Ok(Some(line))) => {
                    last_output = Instant::now();
                    number += 1;
                    if let Err(error) = on_line(number, &line) {
                        break Err(error);
                    }
                }
                Ok(Ok(None)) | Err(mpsc::RecvTimeoutError::Disconnected) => break Ok(()),
                Ok(Err(reason)) => {
                    break Err(Error::Plugin(PluginError::Line {
                        number: number + 1,
                        reason,
                    }));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        };
        let status = match read {
            Ok(()) => wait_until(
                &mut process.child,
                Instant::now().checked_add(self.idle_timeout),
                self.cancel_flag(),
            )
            .ok_or_else(|| {
                if cancelled(self.cancel_flag()) {
                    Error::Cancelled
                } else {
                    Error::Plugin(PluginError::Idle(self.idle_timeout))
                }
            }),
            Err(error) => Err(error),
        };
        if status.is_err() {
            process.group.terminate(&mut process.child);
        }
        match status? {
            status if status.success() => Ok(()),
            status => Err(Error::Plugin(PluginError::Exit(status.code()))),
        }
    }
}

/// The plugin of one exchange. Dropped while a panic of the host unwinds, it ends the plugin's process
/// tree: the job runner goes on after a panic, and the plugin must not run beside the next one.
struct Started {
    child: std::process::Child,
    group: platform::ProcessGroup,
}

impl Drop for Started {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.group.terminate(&mut self.child);
        }
    }
}

/// The texts of a cold source, read by its plugin. One process answers until this is dropped, until
/// `limit` has passed since its start, or until the cancel flag of the plugin is set; every text after
/// that is unavailable.
pub struct PluginTexts<'a> {
    plugin: ProcessPlugin<'a>,
    limit: Duration,
    state: Reading<'a>,
}

enum Reading<'a> {
    Idle,
    Running(Running<'a>),
    /// The plugin did not start, broke the contract, took too long or was cancelled.
    Ended,
}

struct Running<'a> {
    cancel: Option<Cancel<'a>>,
    child: std::process::Child,
    group: platform::ProcessGroup,
    /// What a thread of its own writes to the plugin - one that does not read must not block the
    /// query past the deadline. None once it is closed, which ends the plugin.
    input: Option<mpsc::Sender<Vec<u8>>>,
    lines: mpsc::Receiver<std::result::Result<Option<String>, String>>,
    deadline: Instant,
}

impl<'a> PluginTexts<'a> {
    fn begin(&self) -> Result<Running<'a>> {
        if cancelled(self.plugin.cancel_flag()) {
            return Err(Error::Cancelled);
        }
        let mut request = serde_json::to_vec(&Request {
            protocol: PROTOCOL_VERSION,
            op: Op::Read,
            source: self.plugin.source.clone(),
            cursor: None,
            state_dir: self.plugin.state_dir.clone(),
            config: self.plugin.config.clone(),
            reference: None,
            hashes: Vec::new(),
            secrets: self.plugin.secrets(Op::Read)?,
        })
        .expect("a request has only string keys");
        request.push(b'\n');
        let (mut child, group) = self.plugin.start()?;
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let mut stdout = BufReader::new(child.stdout.take().expect("stdout is piped"));
        let (sender, lines) = mpsc::sync_channel(1);
        // Ends with the output of the plugin, or when the receiver is gone.
        std::thread::spawn(move || {
            loop {
                let line = read_line(&mut stdout, MAX_LINE_BYTES);
                let last = !matches!(line, Ok(Some(_)));
                if sender.send(line).is_err() || last {
                    break;
                }
            }
        });
        let (input, written) = mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            while let Ok(bytes) = written.recv() {
                if stdin.write_all(&bytes).is_err() {
                    break;
                }
            }
        });
        let _ = input.send(request);
        Ok(Running {
            cancel: self.plugin.cancel.clone(),
            child,
            group,
            input: Some(input),
            lines,
            deadline: Instant::now() + self.limit,
        })
    }
}

impl Running<'_> {
    fn ask(&mut self, reference: &str) -> std::result::Result<TextLine, String> {
        let mut line = serde_json::to_vec(&TextRef {
            reference: reference.to_string(),
        })
        .expect("a ref serializes");
        line.push(b'\n');
        // A failure to write shows as an answer that does not come.
        let _ = self.input.as_ref().expect("open until the drop").send(line);
        loop {
            if cancelled(self.cancel.as_ref().map(Cancel::flag)) {
                return Err("cancelled".to_string());
            }
            let left = self.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("the plugin took too long".to_string());
            }
            match self.lines.recv_timeout(left.min(CANCEL_POLL)) {
                Ok(Ok(Some(line))) => {
                    return serde_json::from_str(&line).map_err(|e| e.to_string());
                }
                Ok(Ok(None)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("the plugin ended before it answered".to_string());
                }
                Ok(Err(reason)) => return Err(reason),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.input = None;
        // A plugin that answered everything ends with its input; a cancelled one is ended at once.
        let deadline = Instant::now() + Duration::from_secs(1);
        let cancel = self.cancel.as_ref().map(Cancel::flag);
        if wait_until(&mut self.child, Some(deadline), cancel).is_none() {
            self.group.terminate(&mut self.child);
        }
    }
}

impl crate::cold::Texts for PluginTexts<'_> {
    fn text(&mut self, reference: &str) -> Option<String> {
        if matches!(self.state, Reading::Idle) {
            self.state = match self.begin() {
                Ok(running) => Reading::Running(running),
                Err(error) => {
                    self.plugin.note(&format!("[error] read: {error}"));
                    Reading::Ended
                }
            };
        }
        let Reading::Running(running) = &mut self.state else {
            return None;
        };
        match running.ask(reference) {
            Ok(TextLine::Text { text }) => Some(text),
            Ok(TextLine::Error { .. }) => None,
            Err(reason) => {
                self.plugin.note(&format!("[error] read: {reason}"));
                self.state = Reading::Ended;
                None
            }
        }
    }
}

/// Refuses a line that names `labels`, as protocol 1 called restrictions - ignoring the field as an
/// unknown one would show the items it hides.
fn refuse_labels(number: u64, line: &str) -> Result<()> {
    let named = line.contains("\"labels\"")
        && serde_json::from_str::<Value>(line).is_ok_and(|value| value.get("labels").is_some());
    if named {
        let reason = "the field labels is called restrictions since protocol 2".to_string();
        return Err(Error::Plugin(PluginError::Line { number, reason }));
    }
    Ok(())
}

/// How often a call that waits for the plugin looks at the cancel flag.
const CANCEL_POLL: Duration = Duration::from_millis(100);

fn cancelled(flag: Option<&AtomicBool>) -> bool {
    flag.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
}

/// Waits for the child to exit. None when it is still running at the deadline or once `cancel` is
/// set; no deadline waits for as long as it takes.
fn wait_until(
    child: &mut std::process::Child,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> Option<ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None)
                if deadline.is_none_or(|deadline| Instant::now() < deadline)
                    && !cancelled(cancel) =>
            {
                std::thread::sleep(Duration::from_millis(5))
            }
            _ => return None,
        }
    }
}

/// Reads one line without its line ending (LF or CRLF). None at the end of the input.
/// The error text names the rule that the line breaks.
fn read_line(
    reader: &mut impl BufRead,
    max_bytes: usize,
) -> std::result::Result<Option<String>, String> {
    let mut line = Vec::new();
    let mut ended = false;
    while !ended {
        let available = reader.fill_buf().map_err(|e| format!("read failed: {e}"))?;
        if available.is_empty() {
            if line.is_empty() {
                return Ok(None);
            }
            break;
        }
        let taken = match available.iter().position(|&byte| byte == b'\n') {
            Some(newline) => {
                ended = true;
                line.extend_from_slice(&available[..newline]);
                newline + 1
            }
            None => {
                line.extend_from_slice(available);
                available.len()
            }
        };
        reader.consume(taken);
        // One byte of slack for the CR of a CRLF ending that is still to be removed.
        if line.len() > max_bytes + 1 {
            return Err(format!("the line is longer than {max_bytes} bytes"));
        }
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    if line.len() > max_bytes {
        return Err(format!("the line is longer than {max_bytes} bytes"));
    }
    String::from_utf8(line)
        .map(Some)
        .map_err(|_| "the line is not valid UTF-8".to_string())
}

impl Plugin for ProcessPlugin<'_> {
    fn describe(&self) -> Result<Describe> {
        let mut answer = None;
        self.exchange(Op::Describe, None, None, &[], &mut |number, line| {
            if answer.is_some() {
                let reason = "describe is answered with one line".to_string();
                return Err(Error::Plugin(PluginError::Line { number, reason }));
            }
            refuse_labels(number, line)?;
            let parsed: Describe = serde_json::from_str(line).map_err(|e| {
                Error::Plugin(PluginError::Line {
                    number,
                    reason: e.to_string(),
                })
            })?;
            answer = Some(parsed);
            Ok(())
        })?;
        let answer =
            answer.ok_or_else(|| Error::Plugin(PluginError::Describe("no answer".to_string())))?;
        if answer.protocol != PROTOCOL_VERSION {
            let reason = format!("protocol {} is not supported", answer.protocol);
            return Err(Error::Plugin(PluginError::Describe(reason)));
        }
        Ok(answer)
    }

    fn fetch(
        &self,
        cursor: Option<&Value>,
        sink: &mut dyn FnMut(Record) -> Result<()>,
    ) -> Result<()> {
        let mut done = false;
        self.exchange(Op::Fetch, cursor, None, &[], &mut |number, line| {
            if done {
                return Err(Error::Plugin(PluginError::AfterDone));
            }
            refuse_labels(number, line)?;
            let record: Record = serde_json::from_str(line).map_err(|e| {
                Error::Plugin(PluginError::Line {
                    number,
                    reason: e.to_string(),
                })
            })?;
            match record {
                Record::Done => done = true,
                record => {
                    if let Record::Log { level, msg } = &record {
                        self.note(&format!("[{level}] {msg}"));
                    }
                    sink(record)?
                }
            }
            Ok(())
        })?;
        if done {
            Ok(())
        } else {
            Err(Error::Plugin(PluginError::NoDone))
        }
    }

    fn attachment(
        &self,
        reference: &str,
        sink: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<Option<(Missing, String)>> {
        // None while the answer goes on; then how it ended.
        let mut end: Option<Option<(Missing, String)>> = None;
        self.exchange(
            Op::Attachment,
            None,
            Some(reference),
            &[],
            &mut |number, line| {
                let broken = |reason: String| Error::Plugin(PluginError::Line { number, reason });
                if end.is_some() {
                    return Err(Error::Plugin(PluginError::AfterDone));
                }
                match serde_json::from_str(line).map_err(|e| broken(e.to_string()))? {
                    Part::Data { base64 } => {
                        let bytes = base64::engine::general_purpose::STANDARD
                            .decode(base64)
                            .map_err(|e| broken(format!("base64: {e}")))?;
                        sink(&bytes)?;
                    }
                    Part::Error { code, msg } => end = Some(Some((code, msg))),
                    Part::Done => end = Some(None),
                }
                Ok(())
            },
        )?;
        end.ok_or(Error::Plugin(PluginError::NoDone))
    }

    fn discard(&self, hashes: &[String]) -> Result<u64> {
        let mut answer = None;
        self.exchange(Op::Discard, None, None, hashes, &mut |number, line| {
            let broken = |reason: String| Error::Plugin(PluginError::Line { number, reason });
            if answer.is_some() {
                return Err(broken("discard is answered with one line".to_string()));
            }
            let parsed: msgarc_protocol::Discarded =
                serde_json::from_str(line).map_err(|e| broken(e.to_string()))?;
            answer = Some(parsed.bytes);
            Ok(())
        })?;
        answer.ok_or_else(|| Error::Plugin(PluginError::Attachment("no answer to discard".into())))
    }

    fn annotate(&self, items: &[Item]) -> Result<Vec<Annotated>> {
        let mut input = Vec::new();
        for item in items {
            serde_json::to_writer(&mut input, &Record::Item(Box::new(item.clone())))
                .expect("an item has only string keys");
            input.push(b'\n');
        }
        let mut answers = Vec::with_capacity(items.len());
        let mut done = false;
        self.exchange_with(Op::Annotate, None, None, &[], input, &mut |number, line| {
            let broken = |reason: String| Error::Plugin(PluginError::Line { number, reason });
            if done {
                return Err(Error::Plugin(PluginError::AfterDone));
            }
            match serde_json::from_str(line).map_err(|e| broken(e.to_string()))? {
                Annotation::Done => done = true,
                Annotation::Category {
                    id,
                    category,
                    aliases,
                } => {
                    let asked = items.get(answers.len()).ok_or_else(|| {
                        broken("an answer for an item that was not asked about".to_string())
                    })?;
                    if asked.id != id {
                        return Err(broken(format!(
                            "the answers are not in the order of the items: {id:?} where {:?} is due",
                            asked.id
                        )));
                    }
                    answers.push(Annotated { category, aliases });
                }
            }
            Ok(())
        })?;
        if !done {
            return Err(Error::Plugin(PluginError::NoDone));
        }
        Ok(answers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(input: &[u8], max: usize) -> Vec<std::result::Result<Option<String>, String>> {
        let mut reader = std::io::Cursor::new(input);
        let mut out = Vec::new();
        loop {
            let line = read_line(&mut reader, max);
            let last = !matches!(line, Ok(Some(_)));
            out.push(line);
            if last {
                return out;
            }
        }
    }

    fn ok(text: &str) -> std::result::Result<Option<String>, String> {
        Ok(Some(text.to_string()))
    }

    #[test]
    fn lines_end_with_lf_or_crlf() {
        assert_eq!(
            lines(b"one\ntwo\r\nthree\n", 100),
            [ok("one"), ok("two"), ok("three"), Ok(None)]
        );
        assert_eq!(lines(b"", 100), [Ok(None)]);
        assert_eq!(lines(b"\n", 100), [ok(""), Ok(None)]);
        assert_eq!(
            lines("한글 줄\n".as_bytes(), 100),
            [ok("한글 줄"), Ok(None)]
        );
    }

    #[test]
    fn a_last_line_without_a_line_ending_is_a_line() {
        assert_eq!(lines(b"one\ntail", 100), [ok("one"), ok("tail"), Ok(None)]);
    }

    #[test]
    fn the_size_limit_counts_the_line_without_its_ending() {
        assert_eq!(lines(b"12345\n", 5), [ok("12345"), Ok(None)]);
        assert_eq!(lines(b"12345\r\n", 5), [ok("12345"), Ok(None)]);
        let too_long = lines(b"123456\nnext\n", 5);
        assert_eq!(too_long.len(), 1);
        assert!(
            too_long[0]
                .as_ref()
                .is_err_and(|reason| reason.contains("longer than")),
            "{too_long:?}"
        );
        assert!(
            lines(&[b'x'; 10_000], 5)[0].is_err(),
            "a line that never ends is cut off at the limit"
        );
    }

    #[test]
    fn a_line_that_is_not_utf8_is_an_error() {
        let cp949 = lines(b"ok\n\xC1\xD6\xB0\xA3\n", 100);
        assert_eq!(cp949[0], ok("ok"));
        assert!(
            cp949[1]
                .as_ref()
                .is_err_and(|reason| reason.contains("UTF-8")),
            "{cp949:?}"
        );
    }

    #[test]
    fn a_long_line_spans_reader_buffers() {
        let line = "가".repeat(40_000);
        let input = format!("{line}\nshort\n");
        let mut reader = BufReader::with_capacity(16, input.as_bytes());
        assert_eq!(read_line(&mut reader, MAX_LINE_BYTES), ok(&line));
        assert_eq!(read_line(&mut reader, MAX_LINE_BYTES), ok("short"));
    }
}
