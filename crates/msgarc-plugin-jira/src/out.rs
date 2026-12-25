//! The plugin's stdout, and the token hidden from its `log` records and its error message.

use std::io::Write;

use msgarc_protocol::Record;
use serde::Serialize;
use serde_json::Value;

/// The plugin's stdout. It writes a line before a blocking operation that would otherwise follow
/// another without one, so that the host's no-output timeout does not end a run that waits.
pub(crate) struct Out<W: Write> {
    w: W,
    lines: u64,
    /// `lines` when the previous blocking operation began.
    mark: Option<u64>,
    /// The token: a server may send it back, and no `log` record may hold it.
    secret: Option<String>,
}

impl<W: Write> Out<W> {
    pub(crate) fn new(w: W) -> Out<W> {
        Out {
            w,
            lines: 0,
            mark: None,
            secret: None,
        }
    }

    pub(crate) fn hiding(self, secret: Option<String>) -> Out<W> {
        Out { secret, ..self }
    }

    /// `message` without the secret, for a text that leaves the plugin another way than `log`.
    pub(crate) fn hide(&self, message: &str) -> String {
        match self.secret.as_deref() {
            Some(secret) if !secret.is_empty() => hide(message, secret),
            _ => message.to_string(),
        }
    }

    pub(crate) fn record(&mut self, value: &impl Serialize) -> Result<(), String> {
        msgarc_protocol::write(&mut self.w, value)?;
        self.lines += 1;
        Ok(())
    }

    pub(crate) fn log(&mut self, level: &str, msg: &str) -> Result<(), String> {
        self.record(&Record::<Value>::Log {
            level: level.to_string(),
            msg: self.hide(msg),
        })
    }

    /// Call right before a request or a piece of a pause; `doing` names it.
    pub(crate) fn before_blocking(&mut self, doing: impl FnOnce() -> String) -> Result<(), String> {
        if self.mark == Some(self.lines) {
            self.log("info", &format!("still working: {}", doing()))?;
        }
        self.mark = Some(self.lines);
        Ok(())
    }
}

/// The shortest start of a secret that is hidden: a text cut for a message may end inside it.
const HIDDEN_START_CHARS: usize = 6;

/// `message` with `***` for each `secret` in it and for each start of `secret` of at least
/// `HIDDEN_START_CHARS` characters.
fn hide(message: &str, secret: &str) -> String {
    let whole = secret.chars().count();
    let mut out = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(first) = rest.chars().next() {
        let same = rest
            .chars()
            .zip(secret.chars())
            .take_while(|(here, there)| here == there);
        let (chars, bytes) = same.fold((0, 0), |(chars, bytes), (c, _)| {
            (chars + 1, bytes + c.len_utf8())
        });
        if chars == whole || chars >= HIDDEN_START_CHARS {
            out.push_str("***");
            rest = &rest[bytes..];
        } else {
            out.push(first);
            rest = &rest[first.len_utf8()..];
        }
    }
    out
}

#[cfg(test)]
mod tests;
