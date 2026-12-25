//! The POP3 source plugin (R20, ADR 0005): reads the mail of an account's maildrop over POP3 and
//! writes it as items of protocol v2. The keys of `[source.config]` and the cursor are described in
//! `docs/design/plugins.md`, "Mail plugins".

use std::io::{BufRead, BufReader, Read, Write};
use std::time::Duration;

use msgarc_plugin_mail::category::{Rule, Rules};
use msgarc_plugin_mail::{CURSOR_EVERY, Originals, Server, Stream, connect, mail, password};
use msgarc_protocol::{
    Capabilities, Describe, Op, PROTOCOL_VERSION, Record, Secrets, log, request, write,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const CURSOR_VERSION: u32 = 1;

/// The `UIDL` values the cursor keeps: enough to find the place after the newest few went away.
const RECENT: usize = 50;

/// The bytes of a status line of the server that are read.
const MAX_STATUS_BYTES: usize = 64 * 1024;

/// The bytes of a multi-line answer, such as one mail, that are held.
const MAX_ANSWER_BYTES: usize = 256 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    host: String,
    #[serde(default = "default_port")]
    port: u16,
    #[serde(default = "yes")]
    tls: bool,
    ca_file: Option<String>,
    user: String,
    password_env: String,
    #[serde(default)]
    restrictions: Vec<String>,
    #[serde(default = "default_timeout")]
    timeout_seconds: u64,
    /// Whether the originals of attachments are kept in the state folder.
    #[serde(default = "yes")]
    attachments: bool,
    /// An attachment larger than this is described and not kept. Without the key, none is.
    attachment_max_bytes: Option<u64>,
    /// Rules that give a mail its category; they come before the built-in ones.
    #[serde(default)]
    categories: Vec<Rule>,
    /// Whether the built-in rules apply to a mail that no rule of `categories` matches.
    #[serde(default = "yes")]
    default_categories: bool,
}

fn default_port() -> u16 {
    995
}

fn yes() -> bool {
    true
}

fn default_timeout() -> u64 {
    60
}

/// The last `UIDL` values written, newest last.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    v: u32,
    recent: Vec<String>,
}

fn main() {
    if let Err(message) = run() {
        eprintln!("msgarc-plugin-pop3: {message}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let request = request()?;
    let config: Config = serde_json::from_value(request.config)
        .map_err(|e| format!("[source.config] is not valid: {e}"))?;
    let rules = Rules::new(config.categories.clone(), config.default_categories)
        .map_err(|e| format!("[source.config] is not valid: {e}"))?;
    let mut out = std::io::stdout().lock();
    let originals = Originals::new(&request.state_dir, config.attachment_max_bytes);
    match request.op {
        Op::Describe => {
            let describe = Describe {
                protocol: PROTOCOL_VERSION,
                name: "pop3".to_string(),
                kind: "email".to_string(),
                restrictions: config.restrictions,
                capabilities: Capabilities {
                    incremental: true,
                    deletes: false,
                    // Also with `attachments = false`: the originals kept before are still read.
                    attachments: true,
                    discard: true,
                    annotate: true,
                    read: false,
                },
                annotator: Some(rules.annotator()),
            };
            write(&mut out, &describe)
        }
        Op::Fetch => {
            let cursor = match request.cursor {
                None | Some(Value::Null) => Cursor::default(),
                Some(value) => serde_json::from_value::<Cursor>(value)
                    .ok()
                    .filter(|cursor| cursor.v == CURSOR_VERSION)
                    .ok_or(
                        "the cursor is not one this plugin wrote; run a full re-ingest (--full)",
                    )?,
            };
            let mut session = Pop3::login(&config, &request.secrets)?;
            let keep = config.attachments.then_some(&originals);
            let result = fetch(&mut session, cursor, keep, &rules, &mut out);
            let _ = session.command("QUIT");
            result?;
            write(&mut out, &Record::<Value>::Done)
        }
        Op::Attachment => originals.answer(request.reference.as_deref(), &mut out),
        Op::Discard => write(&mut out, &originals.discard(&request.hashes)?),
        Op::Annotate => msgarc_plugin_mail::annotate(&rules, &mut out),
        Op::Read => Err("this plugin reads no text again".to_string()),
    }
}

/// A POP3 session in the TRANSACTION state (RFC 1939).
struct Pop3 {
    stream: BufReader<Box<dyn Stream>>,
    /// The bytes of a multi-line answer that are held: `MAX_ANSWER_BYTES` but in tests.
    max_answer: usize,
}

impl Pop3 {
    fn login(config: &Config, secrets: &Secrets) -> Result<Pop3, String> {
        let password = password(&config.user, &config.password_env, secrets)?;
        let stream = connect(&Server {
            host: &config.host,
            port: config.port,
            tls: config.tls,
            ca_file: config.ca_file.as_deref(),
            timeout: Duration::from_secs(config.timeout_seconds.max(1)),
        })?;
        let mut session = Pop3 {
            stream: BufReader::new(stream),
            max_answer: MAX_ANSWER_BYTES,
        };
        session
            .status()
            .map_err(|e| format!("reading the server greeting: {e}"))?;
        let login = |e: String| format!("login as {} failed: {e}", config.user);
        session
            .command(&format!("USER {}", config.user))
            .map_err(login)?;
        session
            .command(&format!("PASS {password}"))
            .map_err(login)?;
        Ok(session)
    }

    /// A line of at most `max` bytes, and whether it is whole: of a longer line the first `max`
    /// bytes, and the rest is read and dropped.
    fn line(&mut self, max: usize) -> Result<(Vec<u8>, bool), String> {
        let read = |e: std::io::Error| format!("reading from the server: {e}");
        let mut line = Vec::new();
        (&mut self.stream)
            .take(max as u64)
            .read_until(b'\n', &mut line)
            .map_err(read)?;
        if line.is_empty() {
            return Err("the server closed the connection".to_string());
        }
        if line.ends_with(b"\n") || line.len() < max {
            return Ok((line, true));
        }
        self.stream.skip_until(b'\n').map_err(read)?;
        Ok((line, false))
    }

    /// The text after `+OK`, or the server's `-ERR` line as the error.
    fn status(&mut self) -> Result<String, String> {
        let (line, whole) = self.line(MAX_STATUS_BYTES)?;
        if !whole {
            return Err(format!(
                "the server sent a status line longer than {MAX_STATUS_BYTES} bytes"
            ));
        }
        let line = String::from_utf8_lossy(&line).trim_end().to_string();
        match line.strip_prefix("+OK") {
            Some(rest) => Ok(rest.trim().to_string()),
            None => Err(line),
        }
    }

    fn command(&mut self, command: &str) -> Result<String, String> {
        self.send(command)?;
        self.status()
    }

    fn send(&mut self, command: &str) -> Result<(), String> {
        let stream = self.stream.get_mut();
        stream
            .write_all(format!("{command}\r\n").as_bytes())
            .and_then(|()| stream.flush())
            .map_err(|e| format!("writing to the server: {e}"))
    }

    /// The lines of a multi-line answer up to its terminating `.`, byte-stuffing undone. None when
    /// they hold more than `max_answer` bytes: the answer is then read to its end and dropped.
    fn lines(&mut self) -> Result<Option<Vec<u8>>, String> {
        let mut body = Some(Vec::new());
        loop {
            // Three bytes beyond the room left, so that the terminating `.` is always told.
            let room = body.as_ref().map_or(0, |body| self.max_answer - body.len());
            let (line, whole) = self.line(room + 3)?;
            let content = line
                .strip_suffix(b"\r\n")
                .or_else(|| line.strip_suffix(b"\n"));
            let content = content.unwrap_or(&line);
            if whole && content == b"." {
                return Ok(body);
            }
            let content = content.strip_prefix(b".").unwrap_or(content);
            body = body.filter(|body| whole && body.len() + content.len() + 2 <= self.max_answer);
            if let Some(body) = &mut body {
                body.extend_from_slice(content);
                body.extend_from_slice(b"\r\n");
            }
        }
    }

    /// The maildrop as message numbers and `UIDL` values, in the server's order.
    fn uidl(&mut self) -> Result<Vec<(u32, String)>, String> {
        self.command("UIDL")
            .map_err(|e| format!("UIDL failed: {e}"))?;
        let listing = self.lines()?.ok_or_else(|| {
            format!(
                "the server's UIDL listing is longer than {} bytes",
                self.max_answer
            )
        })?;
        String::from_utf8_lossy(&listing)
            .lines()
            .map(|line| {
                let (number, uidl) = line
                    .split_once(' ')
                    .ok_or_else(|| format!("a UIDL line is not valid: {line}"))?;
                let number = number
                    .parse()
                    .map_err(|_| format!("a UIDL line is not valid: {line}"))?;
                Ok((number, uidl.trim().to_string()))
            })
            .collect()
    }

    /// The message `number`, or why it is passed over.
    fn retr(&mut self, number: u32) -> Result<Retrieved, String> {
        self.send(&format!("RETR {number}"))?;
        if !self.line(MAX_STATUS_BYTES)?.0.starts_with(b"+OK") {
            return Ok(Retrieved::Refused);
        }
        Ok(self.lines()?.map_or(Retrieved::TooLarge, Retrieved::Mail))
    }
}

enum Retrieved {
    Mail(Vec<u8>),
    /// The server answered `-ERR`.
    Refused,
    /// The mail holds more than `max_answer` bytes; it was read and dropped.
    TooLarge,
}

fn fetch(
    session: &mut Pop3,
    mut cursor: Cursor,
    originals: Option<&Originals>,
    rules: &Rules,
    out: &mut impl Write,
) -> Result<(), String> {
    cursor.v = CURSOR_VERSION;
    let listing = session.uidl()?;
    // The place is after the newest recent UIDL the server still has; without one, the start.
    let start = cursor
        .recent
        .iter()
        .rev()
        .find_map(|seen| listing.iter().position(|(_, uidl)| uidl == seen))
        .map_or(0, |at| at + 1);
    let new = &listing[start..];
    for batch in new.chunks(CURSOR_EVERY) {
        for (number, uidl) in batch {
            // The cursor passes a message that is not read, so that it stops no later run.
            let raw = match session.retr(*number)? {
                Retrieved::Mail(raw) => raw,
                Retrieved::Refused => {
                    log(
                        out,
                        "warn",
                        &format!("the server refuses to send UIDL {uidl}; passed over"),
                    )?;
                    cursor.recent.push(uidl.clone());
                    continue;
                }
                Retrieved::TooLarge => {
                    log(
                        out,
                        "warn",
                        &format!(
                            "UIDL {uidl} is larger than {} bytes; passed over",
                            session.max_answer
                        ),
                    )?;
                    cursor.recent.push(uidl.clone());
                    continue;
                }
            };
            match mail::item(&raw, "INBOX", None, originals)? {
                Some((mut item, cut)) => {
                    if cut {
                        log(
                            out,
                            "warn",
                            &format!(
                                "the body of UIDL {uidl} was cut at {} characters",
                                mail::MAX_TEXT_CHARS
                            ),
                        )?;
                    }
                    item.category = rules.category(&item);
                    write(out, &Record::Item(Box::new(item)))?;
                }
                None => log(
                    out,
                    "warn",
                    &format!("UIDL {uidl} is not a readable mail; skipped"),
                )?,
            }
            cursor.recent.push(uidl.clone());
        }
        let excess = cursor.recent.len().saturating_sub(RECENT);
        cursor.recent.drain(..excess);
        write(out, &json!({"type": "cursor", "value": cursor}))?;
    }
    if new.is_empty() {
        write(out, &json!({"type": "cursor", "value": cursor}))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server whose answers are all written before the plugin asks; what the plugin sends is
    /// dropped.
    struct Scripted(std::io::Cursor<Vec<u8>>);

    impl Read for Scripted {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(buf)
        }
    }

    impl Write for Scripted {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn session(answers: &str, max_answer: usize) -> Pop3 {
        let answers = Scripted(std::io::Cursor::new(answers.as_bytes().to_vec()));
        Pop3 {
            stream: BufReader::new(Box::new(answers)),
            max_answer,
        }
    }

    fn mail(id: &str, body: &str) -> String {
        format!(
            "+OK\r\nMessage-ID: <{id}>\r\nFrom: a@example.com\r\nDate: Fri, 27 Nov 2026 09:00:00 +0900\r\n\r\n{body}\r\n.\r\n"
        )
    }

    fn records(out: &[u8]) -> Vec<Value> {
        out.split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect()
    }

    #[test]
    fn a_mail_over_the_size_limit_is_read_to_its_end_and_passed_over() {
        let lines = format!("{}\r\n", "x".repeat(80)).repeat(5);
        let answers = [
            "+OK\r\n1 u1\r\n2 u2\r\n3 u3\r\n4 u4\r\n.\r\n".to_string(),
            mail("m1@example.com", "short"),
            mail("m2@example.com", &lines),
            mail("m3@example.com", &"y".repeat(400)),
            mail("m4@example.com", "short"),
        ]
        .concat();
        let mut pop3 = session(&answers, 300);
        let rules = Rules::new(Vec::new(), true).unwrap();
        let mut out = Vec::new();
        fetch(&mut pop3, Cursor::default(), None, &rules, &mut out).unwrap();
        let records = records(&out);
        let ids: Vec<&str> = records
            .iter()
            .filter(|r| r["type"] == "item")
            .map(|r| r["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["m1@example.com", "m4@example.com"]);
        let warnings: Vec<&str> = records
            .iter()
            .filter(|r| r["type"] == "log")
            .map(|r| r["msg"].as_str().unwrap())
            .collect();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].contains("UIDL u2"), "{warnings:?}");
        assert!(warnings[1].contains("UIDL u3"), "{warnings:?}");
        let cursor = records
            .iter()
            .rev()
            .find(|r| r["type"] == "cursor")
            .unwrap();
        assert_eq!(cursor["value"]["recent"], json!(["u1", "u2", "u3", "u4"]));
    }

    #[test]
    fn a_listing_over_the_size_limit_fails_the_run() {
        let listing = (1..=40)
            .map(|n| format!("{n} uidl-{n}\r\n"))
            .collect::<String>();
        let mut pop3 = session(&format!("+OK\r\n{listing}.\r\n"), 300);
        assert!(pop3.uidl().is_err());
    }

    #[test]
    fn a_status_line_over_its_size_limit_fails_the_run() {
        let long = format!("+OK {}\r\n", "x".repeat(MAX_STATUS_BYTES));
        assert!(session(&long, MAX_ANSWER_BYTES).status().is_err());
        let fits = format!("+OK {}\r\n", "x".repeat(MAX_STATUS_BYTES - 6));
        assert!(session(&fits, MAX_ANSWER_BYTES).status().is_ok());
    }
}
