//! The exchange of one request with a plugin started for it, and the ops that use it.

use std::io::{BufReader, Write};
use std::sync::mpsc;
use std::time::Instant;

use base64::Engine;
use msgarc_protocol::{Annotation, MAX_LINE_BYTES, Op, PROTOCOL_VERSION, Part, Request};

use super::process::{CANCEL_POLL, Started, cancelled, wait_until};
use super::{
    Annotated, Describe, Item, Missing, Plugin, PluginError, ProcessPlugin, Record, Value,
    read_line,
};
use crate::{Error, Result};

impl ProcessPlugin<'_> {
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
