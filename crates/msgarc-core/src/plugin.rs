//! Running a source plugin and checking what it writes (`docs/design/plugins.md`).

mod exchange;
mod process;
mod texts;

use std::env::VarError;
use std::fmt;
use std::io::{BufRead, ErrorKind, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use msgarc_protocol::{Op, Secrets};

use crate::config::{Config, SourceConfig};
use crate::{Error, Result, platform};

pub use msgarc_protocol::{Describe, Missing};
pub use texts::PluginTexts;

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

    /// Why only `fetch` needs every secret: ADR 0018. A message names a secret by its position in
    /// `secrets`, counted from 1: a value written in place of a name must reach no message.
    fn secrets(&self, op: Op) -> Result<Secrets> {
        let read = |(at, name): (usize, &String)| {
            let refused = |kind: ErrorKind, problem: &str| {
                Error::Plugin(PluginError::Start(std::io::Error::new(
                    kind,
                    format!(
                        "name {} in secrets of source {:?} {problem}",
                        at + 1,
                        self.source
                    ),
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
            Op::Fetch => self.secrets.iter().enumerate().map(read).collect(),
            Op::Attachment | Op::Discard | Op::Annotate | Op::Read => Ok(self
                .secrets
                .iter()
                .enumerate()
                .filter_map(|secret| read(secret).ok())
                .collect()),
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

#[cfg(test)]
mod tests {
    use std::io::BufReader;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    use msgarc_protocol::MAX_LINE_BYTES;

    use super::process::{Lines, WAITING_BYTES};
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

    /// An output of `lines` lines of `len` bytes each, the line ending included. `given` counts the
    /// bytes it gave out, and `dropped` is set once it is dropped.
    struct Output {
        len: usize,
        lines: usize,
        given: Arc<AtomicUsize>,
        dropped: Arc<AtomicBool>,
    }

    impl Output {
        fn new(len: usize, lines: usize) -> Output {
            Output {
                len,
                lines,
                given: Arc::new(AtomicUsize::new(0)),
                dropped: Arc::new(AtomicBool::new(false)),
            }
        }
    }

    impl Drop for Output {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl std::io::Read for Output {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let at = self.given.load(Ordering::SeqCst);
            let n = buf.len().min(self.len * self.lines - at);
            buf[..n].fill(b'x');
            let first_end = self.len - 1 - at % self.len;
            for end in (first_end..n).step_by(self.len) {
                buf[end] = b'\n';
            }
            self.given.store(at + n, Ordering::SeqCst);
            Ok(n)
        }
    }

    /// The bytes that `BufReader` may hold of a line not yet read whole.
    const BUFFER: usize = 4096;

    #[test]
    fn the_lines_that_wait_to_be_taken_hold_at_most_waiting_bytes() {
        // Ten lines of 4 MB, where 64 lines may wait: only the bytes bound them.
        let len = 4 * 1024 * 1024;
        let output = Output::new(len, 10);
        let given = output.given.clone();
        let lines = Lines::read(BufReader::with_capacity(BUFFER, output), 64);
        let read = || given.load(Ordering::SeqCst);
        // The reader stops at the end of the output, or where a line of the largest size no longer
        // fits beside what waits.
        let deadline = Instant::now() + Duration::from_secs(60);
        while read() < 10 * len && lines.held() + MAX_LINE_BYTES <= WAITING_BYTES {
            assert!(Instant::now() < deadline, "the reader went on reading");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            read() <= WAITING_BYTES + BUFFER,
            "{} bytes were read ahead",
            read()
        );
        assert!(
            read() <= lines.held() + BUFFER,
            "{} {}",
            read(),
            lines.held()
        );
        for _ in 0..10 {
            let line = lines.recv_timeout(Duration::from_secs(60)).unwrap();
            assert_eq!(
                line.map(|line| line.map(|line| line.len())),
                Ok(Some(len - 1))
            );
            assert!(lines.held() <= WAITING_BYTES, "{}", lines.held());
        }
        assert_eq!(lines.recv_timeout(Duration::from_secs(60)), Ok(Ok(None)));
    }

    #[test]
    fn a_reader_that_waits_for_room_ends_once_its_lines_are_dropped() {
        let len = 4 * 1024 * 1024;
        let output = Output::new(len, 10);
        let (given, dropped) = (output.given.clone(), output.dropped.clone());
        let lines = Lines::read(BufReader::with_capacity(BUFFER, output), 64);
        let deadline = Instant::now() + Duration::from_secs(60);
        while lines.held() + MAX_LINE_BYTES <= WAITING_BYTES {
            assert!(
                Instant::now() < deadline,
                "the reader did not fill its room"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let waiting = given.load(Ordering::SeqCst);
        drop(lines);
        while !dropped.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "the reader still waits");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(
            given.load(Ordering::SeqCst),
            waiting,
            "and it read no further"
        );
    }
}
