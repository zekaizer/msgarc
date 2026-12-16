//! The POP3 source plugin (R20, ADR 0005): reads the mail of an account's maildrop over POP3 and
//! writes it as items of protocol v2. The keys of `[source.config]` and the cursor are described in
//! `docs/design/plugins.md`, "Mail plugins".

use std::io::{BufRead, BufReader, Write};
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

    fn line(&mut self) -> Result<Vec<u8>, String> {
        let mut line = Vec::new();
        match self.stream.read_until(b'\n', &mut line) {
            Ok(0) => Err("the server closed the connection".to_string()),
            Ok(_) => Ok(line),
            Err(e) => Err(format!("reading from the server: {e}")),
        }
    }

    /// The text after `+OK`, or the server's `-ERR` line as the error.
    fn status(&mut self) -> Result<String, String> {
        let line = self.line()?;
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

    /// The lines of a multi-line answer up to its terminating `.`, byte-stuffing undone.
    fn lines(&mut self) -> Result<Vec<u8>, String> {
        let mut body = Vec::new();
        loop {
            let line = self.line()?;
            let content = line
                .strip_suffix(b"\r\n")
                .or_else(|| line.strip_suffix(b"\n"));
            let content = content.unwrap_or(&line);
            if content == b"." {
                return Ok(body);
            }
            body.extend_from_slice(content.strip_prefix(b".").unwrap_or(content));
            body.extend_from_slice(b"\r\n");
        }
    }

    /// The maildrop as message numbers and `UIDL` values, in the server's order.
    fn uidl(&mut self) -> Result<Vec<(u32, String)>, String> {
        self.command("UIDL")
            .map_err(|e| format!("UIDL failed: {e}"))?;
        let listing = self.lines()?;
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

    /// The message `number`; None when the server refuses it with `-ERR`.
    fn retr(&mut self, number: u32) -> Result<Option<Vec<u8>>, String> {
        self.send(&format!("RETR {number}"))?;
        if !self.line()?.starts_with(b"+OK") {
            return Ok(None);
        }
        self.lines().map(Some)
    }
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
            // The cursor passes a message the server refuses, so that it stops no later run.
            let Some(raw) = session.retr(*number)? else {
                log(
                    out,
                    "warn",
                    &format!("the server refuses to send UIDL {uidl}; passed over"),
                )?;
                cursor.recent.push(uidl.clone());
                continue;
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
