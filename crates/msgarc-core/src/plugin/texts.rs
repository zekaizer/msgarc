//! The op `read`: one plugin process that answers for the texts of a cold source.

use std::io::{BufReader, Write};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use msgarc_protocol::{MAX_LINE_BYTES, Op, PROTOCOL_VERSION, Request, TextLine, TextRef};

use super::process::{CANCEL_POLL, cancelled, wait_until};
use super::{Cancel, ProcessPlugin, read_line};
use crate::{Error, Result, platform};

impl<'a> ProcessPlugin<'a> {
    /// What reads texts of the source through the op `read`. The plugin starts with the first text.
    pub fn texts(self, limit: Duration) -> PluginTexts<'a> {
        PluginTexts {
            plugin: self,
            limit,
            state: Reading::Idle,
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
