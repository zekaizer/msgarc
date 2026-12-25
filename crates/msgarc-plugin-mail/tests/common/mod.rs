//! Fake IMAP and POP3 servers, runners for the two plugin binaries, and the mails they read.
//!
//! The server speaks the part of IMAP4rev1 the plugin uses: `CAPABILITY`, `LOGIN`, `LIST`,
//! `EXAMINE`, `SELECT`, `UID SEARCH UID <n>:*`, `UID FETCH <set> (...)` (the whole message when the
//! items name a body, else its `RFC822.SIZE`) and `LOGOUT`, over plain TCP on loopback. Its
//! mailboxes can change between runs, and it records every command it received.

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

pub const USER: &str = "tester@example.com";
pub const PASSWORD: &str = "s3cret pass";
pub const PASSWORD_ENV: &str = "MSGARC_TEST_IMAP_PASSWORD";

pub struct Mailbox {
    pub name: String,
    pub attributes: Vec<String>,
    pub uidvalidity: u32,
    /// UID and raw message, in UID order.
    pub mails: Vec<(u32, String)>,
    /// A fetch of messages whose set holds one of these UIDs gets the answer `NO` or `BAD`, or with
    /// `DROP` the connection ends.
    pub refused: Vec<(u32, &'static str)>,
    /// Every fetch of `RFC822.SIZE` gets the answer `NO`.
    pub refuse_sizes: bool,
    /// UIDs whose `RFC822.SIZE` the answer leaves out, as for a mail expunged meanwhile.
    pub sizeless: Vec<u32>,
    /// UIDs whose `RFC822.SIZE` the answer gives as this number in place of the length of the mail.
    pub claimed: Vec<(u32, u64)>,
    /// UIDs whose body the answer leaves out, as for a mail expunged meanwhile.
    pub bodiless: Vec<u32>,
    /// UIDs whose `FLAGS` every fetch of bodies is answered with as well, asked for or not, as a
    /// server tells of flags another client changed.
    pub flagged: Vec<u32>,
}

#[derive(Default)]
pub struct State {
    pub mailboxes: Vec<Mailbox>,
    pub commands: Vec<String>,
    /// The server has the capability `SPECIAL-USE` and marks `\Sent` only in a `LIST` that asks
    /// with `RETURN (SPECIAL-USE)`, as RFC 6154 lets it.
    pub special_use: bool,
}

pub struct FakeImap {
    pub port: u16,
    pub state: Arc<Mutex<State>>,
}

impl FakeImap {
    pub fn start() -> FakeImap {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let shared = shared.clone();
                std::thread::spawn(move || serve(stream, &shared));
            }
        });
        FakeImap { port, state }
    }

    pub fn mailbox(&self, name: &str, attributes: &[&str], uidvalidity: u32) {
        self.state.lock().unwrap().mailboxes.push(Mailbox {
            name: name.to_string(),
            attributes: attributes.iter().map(|a| a.to_string()).collect(),
            uidvalidity,
            mails: Vec::new(),
            refused: Vec::new(),
            refuse_sizes: false,
            sizeless: Vec::new(),
            claimed: Vec::new(),
            bodiless: Vec::new(),
            flagged: Vec::new(),
        });
    }

    /// A fetch of the message `uid` gets `answer`: `NO`, `BAD` or `DROP` (see `Mailbox::refused`).
    pub fn refuse(&self, mailbox: &str, uid: u32, answer: &'static str) {
        let mut state = self.state.lock().unwrap();
        let mailbox = state
            .mailboxes
            .iter_mut()
            .find(|m| m.name == mailbox)
            .unwrap();
        mailbox.refused.push((uid, answer));
    }

    /// Adds a mail with the next UID of the mailbox.
    pub fn add(&self, mailbox: &str, raw: &str) -> u32 {
        let mut state = self.state.lock().unwrap();
        let mailbox = state
            .mailboxes
            .iter_mut()
            .find(|m| m.name == mailbox)
            .unwrap();
        let uid = mailbox.mails.last().map_or(1, |(uid, _)| uid + 1);
        mailbox.mails.push((uid, raw.replace('\n', "\r\n")));
        uid
    }

    /// The server renumbers the mailbox: another UIDVALIDITY, UIDs from 1 again.
    pub fn renumber(&self, mailbox: &str, uidvalidity: u32) {
        let mut state = self.state.lock().unwrap();
        let mailbox = state
            .mailboxes
            .iter_mut()
            .find(|m| m.name == mailbox)
            .unwrap();
        mailbox.uidvalidity = uidvalidity;
        for (i, mail) in mailbox.mails.iter_mut().enumerate() {
            mail.0 = i as u32 + 1;
        }
    }

    pub fn commands(&self) -> Vec<String> {
        self.state.lock().unwrap().commands.clone()
    }

    /// A `[source.config]` for this server.
    pub fn config(&self) -> Value {
        json!({"host": "127.0.0.1", "port": self.port, "tls": false, "user": USER, "password_env": PASSWORD_ENV})
    }
}

/// Splits a command's arguments, keeping quoted strings and parenthesized lists whole.
fn words(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c == ' ' {
            chars.next();
        } else if c == '"' {
            chars.next();
            let mut word = String::new();
            while let Some(c) = chars.next() {
                match c {
                    '\\' => word.extend(chars.next()),
                    '"' => break,
                    c => word.push(c),
                }
            }
            out.push(word);
        } else if c == '(' {
            let mut word = String::new();
            let mut depth = 0;
            for c in chars.by_ref() {
                word.push(c);
                match c {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            out.push(word);
        } else {
            let mut word = String::new();
            while let Some(&c) = chars.peek() {
                if c == ' ' {
                    break;
                }
                word.push(c);
                chars.next();
            }
            out.push(word);
        }
    }
    out
}

/// The UIDs of `set` (`1,3:5`, `7:*`) among `uids`. `n:*` holds the highest UID even when `n` is
/// above it, as RFC 3501 says.
fn in_set(set: &str, uids: &[u32]) -> Vec<u32> {
    let max = uids.iter().copied().max().unwrap_or(0);
    let mut out: Vec<u32> = Vec::new();
    for part in set.split(',') {
        let (low, high) = match part.split_once(':') {
            Some((a, b)) => {
                let value = |s: &str| if s == "*" { max } else { s.parse().unwrap() };
                let (a, b) = (value(a), value(b));
                (a.min(b), a.max(b))
            }
            None => {
                let uid = part.parse().unwrap();
                (uid, uid)
            }
        };
        out.extend(uids.iter().filter(|uid| (low..=high).contains(*uid)));
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn serve(stream: TcpStream, state: &Mutex<State>) {
    let mut out = stream.try_clone().unwrap();
    let mut lines = BufReader::new(stream);
    let mut selected: Option<String> = None;
    let _ = out.write_all(b"* OK [CAPABILITY IMAP4rev1] fake ready\r\n");
    loop {
        let mut line = String::new();
        if lines.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let line = line.trim_end().to_string();
        let (tag, rest) = line.split_once(' ').unwrap_or((&line, ""));
        let args = words(rest);
        let command = args
            .first()
            .map(|c| c.to_ascii_uppercase())
            .unwrap_or_default();
        {
            // The password is not kept in the record of commands.
            let recorded = if command == "LOGIN" {
                format!("LOGIN {}", args.get(1).cloned().unwrap_or_default())
            } else {
                rest.to_string()
            };
            state.lock().unwrap().commands.push(recorded);
        }
        let mut reply = String::new();
        match command.as_str() {
            "CAPABILITY" => reply.push_str(match state.lock().unwrap().special_use {
                true => "* CAPABILITY IMAP4rev1 SPECIAL-USE\r\n",
                false => "* CAPABILITY IMAP4rev1\r\n",
            }),
            "LOGIN" => {
                if args.get(1).map(String::as_str) != Some(USER)
                    || args.get(2).map(String::as_str) != Some(PASSWORD)
                {
                    let _ = out
                        .write_all(format!("{tag} NO [AUTHENTICATIONFAILED] wrong\r\n").as_bytes());
                    continue;
                }
            }
            "LIST" => {
                let state = state.lock().unwrap();
                let marks = !state.special_use
                    || args.iter().any(|a| a.eq_ignore_ascii_case("(SPECIAL-USE)"));
                for mailbox in &state.mailboxes {
                    let attributes: Vec<&str> = mailbox
                        .attributes
                        .iter()
                        .map(String::as_str)
                        .filter(|a| marks || *a != "\\Sent")
                        .collect();
                    reply.push_str(&format!(
                        "* LIST ({}) \"/\" \"{}\"\r\n",
                        attributes.join(" "),
                        mailbox.name
                    ));
                }
            }
            "EXAMINE" | "SELECT" => {
                let state = state.lock().unwrap();
                let Some(mailbox) = state
                    .mailboxes
                    .iter()
                    .find(|m| Some(&m.name) == args.get(1))
                else {
                    let _ = out.write_all(format!("{tag} NO no such mailbox\r\n").as_bytes());
                    continue;
                };
                let next = mailbox.mails.last().map_or(1, |(uid, _)| uid + 1);
                reply.push_str(&format!(
                    "* {} EXISTS\r\n* 0 RECENT\r\n* OK [UIDVALIDITY {}] ok\r\n* OK [UIDNEXT {next}] ok\r\n",
                    mailbox.mails.len(),
                    mailbox.uidvalidity
                ));
                selected = Some(mailbox.name.clone());
            }
            "UID" => {
                let state = state.lock().unwrap();
                let mailbox = state
                    .mailboxes
                    .iter()
                    .find(|m| Some(&m.name) == selected.as_ref())
                    .unwrap();
                let uids: Vec<u32> = mailbox.mails.iter().map(|(uid, _)| *uid).collect();
                match args.get(1).map(|a| a.to_ascii_uppercase()).as_deref() {
                    Some("SEARCH") => {
                        // `UID SEARCH UID <set>` or `UID SEARCH ALL`.
                        let found = match args.get(2).map(|a| a.to_ascii_uppercase()).as_deref() {
                            Some("UID") => in_set(&args[3], &uids),
                            _ => uids.clone(),
                        };
                        let list: Vec<String> = found.iter().map(u32::to_string).collect();
                        reply.push_str(
                            &format!("* SEARCH {}\r\n", list.join(" "))
                                .replace("SEARCH \r", "SEARCH\r"),
                        );
                    }
                    Some("FETCH") => {
                        let body = args[3].to_ascii_uppercase().contains("BODY");
                        let set = in_set(&args[2], &uids);
                        let refusal = match body {
                            true => mailbox
                                .refused
                                .iter()
                                .find(|(uid, _)| set.contains(uid))
                                .map(|(_, answer)| *answer),
                            false => mailbox.refuse_sizes.then_some("NO"),
                        };
                        match refusal {
                            Some("DROP") => return,
                            Some(answer) => {
                                let _ = out.write_all(
                                    format!("{tag} {answer} cannot fetch\r\n").as_bytes(),
                                );
                                continue;
                            }
                            None => {}
                        }
                        if body {
                            for uid in &mailbox.flagged {
                                let seq = uids.iter().position(|u| u == uid).unwrap() + 1;
                                reply.push_str(&format!(
                                    "* {seq} FETCH (UID {uid} FLAGS (\\Seen))\r\n"
                                ));
                            }
                        }
                        for uid in set {
                            let seq = uids.iter().position(|u| *u == uid).unwrap() + 1;
                            let raw = &mailbox.mails[seq - 1].1;
                            if body && mailbox.bodiless.contains(&uid) {
                                continue;
                            }
                            if body {
                                reply.push_str(&format!(
                                    "* {seq} FETCH (UID {uid} INTERNALDATE \"28-Nov-2026 09:00:00 +0900\" BODY[] {{{}}}\r\n{raw})\r\n",
                                    raw.len()
                                ));
                            } else if !mailbox.sizeless.contains(&uid) {
                                let size = mailbox
                                    .claimed
                                    .iter()
                                    .find(|(claimed, _)| *claimed == uid)
                                    .map_or(raw.len() as u64, |(_, size)| *size);
                                reply.push_str(&format!(
                                    "* {seq} FETCH (UID {uid} RFC822.SIZE {size})\r\n"
                                ));
                            }
                        }
                    }
                    other => panic!("unexpected UID command {other:?}"),
                }
            }
            "LOGOUT" => {
                let _ = out.write_all(format!("* BYE bye\r\n{tag} OK done\r\n").as_bytes());
                return;
            }
            other => {
                let _ = out.write_all(format!("{tag} BAD unknown {other}\r\n").as_bytes());
                continue;
            }
        }
        reply.push_str(&format!("{tag} OK done\r\n"));
        if out.write_all(reply.as_bytes()).is_err() {
            return;
        }
    }
}

#[derive(Default)]
pub struct Pop3State {
    /// UIDL and raw message, oldest first, as a maildrop lists them.
    pub mails: Vec<(String, String)>,
    pub commands: Vec<String>,
    added: usize,
    /// The connection ends at this RETR, counted over the server's life.
    pub drop_at_retr: Option<usize>,
    retrieved: usize,
    /// A RETR of a message with one of these UIDLs gets `-ERR`.
    pub refused: Vec<String>,
}

/// A POP3 server: `USER`, `PASS`, `STAT`, `UIDL`, `RETR`, `DELE`, `QUIT`, in plain text on loopback.
pub struct FakePop3 {
    pub port: u16,
    pub state: Arc<Mutex<Pop3State>>,
}

impl FakePop3 {
    pub fn start() -> FakePop3 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(Pop3State::default()));
        let shared = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let shared = shared.clone();
                std::thread::spawn(move || serve_pop3(stream, &shared));
            }
        });
        FakePop3 { port, state }
    }

    /// Adds a mail at the end of the maildrop; its UIDL is `u<n>`, n counting every mail added.
    pub fn add(&self, raw: &str) -> String {
        let mut state = self.state.lock().unwrap();
        state.added += 1;
        let uidl = format!("u{}", state.added);
        state.mails.push((uidl.clone(), raw.replace('\n', "\r\n")));
        uidl
    }

    /// The server lets the mail go, as a retention rule or another client does.
    pub fn remove(&self, uidl: &str) {
        self.state.lock().unwrap().mails.retain(|(u, _)| u != uidl);
    }

    pub fn commands(&self) -> Vec<String> {
        self.state.lock().unwrap().commands.clone()
    }

    pub fn config(&self) -> Value {
        json!({"host": "127.0.0.1", "port": self.port, "tls": false, "user": USER, "password_env": PASSWORD_ENV})
    }
}

fn serve_pop3(stream: TcpStream, state: &Mutex<Pop3State>) {
    let mut out = stream.try_clone().unwrap();
    let mut lines = BufReader::new(stream);
    let mut user = None;
    let mut authenticated = false;
    let _ = out.write_all(b"+OK fake POP3 ready\r\n");
    loop {
        let mut line = String::new();
        if lines.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let line = line.trim_end().to_string();
        let (command, argument) = line.split_once(' ').unwrap_or((&line, ""));
        let command = command.to_ascii_uppercase();
        // The password is not kept in the record of commands.
        let recorded = if command == "PASS" {
            "PASS".to_string()
        } else {
            line.clone()
        };
        state.lock().unwrap().commands.push(recorded);
        let reply = match command.as_str() {
            "USER" => {
                user = Some(argument.to_string());
                "+OK\r\n".to_string()
            }
            "PASS" => {
                if user.as_deref() == Some(USER) && argument == PASSWORD {
                    authenticated = true;
                    "+OK logged in\r\n".to_string()
                } else {
                    "-ERR [AUTH] wrong\r\n".to_string()
                }
            }
            _ if !authenticated && command != "QUIT" => "-ERR log in first\r\n".to_string(),
            "STAT" => {
                let state = state.lock().unwrap();
                let size: usize = state.mails.iter().map(|(_, raw)| raw.len()).sum();
                format!("+OK {} {size}\r\n", state.mails.len())
            }
            "UIDL" => {
                let state = state.lock().unwrap();
                let mut reply = "+OK\r\n".to_string();
                for (i, (uidl, _)) in state.mails.iter().enumerate() {
                    reply.push_str(&format!("{} {uidl}\r\n", i + 1));
                }
                reply + ".\r\n"
            }
            "RETR" => {
                let mut state = state.lock().unwrap();
                state.retrieved += 1;
                if state.drop_at_retr == Some(state.retrieved) {
                    return;
                }
                match argument
                    .parse::<usize>()
                    .ok()
                    .and_then(|n| state.mails.get(n.wrapping_sub(1)))
                {
                    Some((uidl, _)) if state.refused.contains(uidl) => {
                        "-ERR cannot read the message\r\n".to_string()
                    }
                    Some((_, raw)) => {
                        let mut reply = format!("+OK {} octets\r\n", raw.len());
                        for line in raw.trim_end_matches("\r\n").split("\r\n") {
                            // Byte-stuffing, RFC 1939 section 3.
                            if line.starts_with('.') {
                                reply.push('.');
                            }
                            reply.push_str(line);
                            reply.push_str("\r\n");
                        }
                        reply + ".\r\n"
                    }
                    None => "-ERR no such message\r\n".to_string(),
                }
            }
            "DELE" => "+OK marked\r\n".to_string(),
            "QUIT" => {
                let _ = out.write_all(b"+OK bye\r\n");
                return;
            }
            _ => "-ERR unknown\r\n".to_string(),
        };
        if out.write_all(reply.as_bytes()).is_err() {
            return;
        }
    }
}

/// What the plugin wrote, and how it ended.
pub struct Run {
    pub records: Vec<Value>,
    pub stderr: String,
    pub success: bool,
}

impl Run {
    pub fn items(&self) -> Vec<&Value> {
        self.records
            .iter()
            .filter(|r| r["type"] == "item")
            .collect()
    }

    pub fn ids(&self) -> Vec<&str> {
        self.items()
            .iter()
            .map(|r| r["id"].as_str().unwrap())
            .collect()
    }

    pub fn last_cursor(&self) -> Value {
        self.records
            .iter()
            .rev()
            .find(|r| r["type"] == "cursor")
            .map(|r| r["value"].clone())
            .unwrap_or(Value::Null)
    }
}

/// Runs the plugin once with `op`, `config` and `cursor`, with the password in the request's
/// secrets.
pub fn plugin(op: &str, config: &Value, cursor: &Value) -> Run {
    plugin_with(op, config, cursor, &[(PASSWORD_ENV, PASSWORD)], &[])
}

/// Runs the plugin with `secrets` in the request and `env` as variables of its environment.
pub fn plugin_with(
    op: &str,
    config: &Value,
    cursor: &Value,
    secrets: &[(&str, &str)],
    env: &[(&str, &str)],
) -> Run {
    spawn(
        env!("CARGO_BIN_EXE_msgarc-plugin-imap"),
        op,
        config,
        cursor,
        secrets,
        env,
    )
}

/// Runs the PST plugin once, as `plugin` runs the IMAP one.
pub fn pst(op: &str, config: &Value, cursor: &Value) -> Run {
    spawn(
        env!("CARGO_BIN_EXE_msgarc-plugin-pst"),
        op,
        config,
        cursor,
        &[],
        &[],
    )
}

/// The lines of the PST plugin's answer to `read` for `refs`.
pub fn pst_read(config: &Value, refs: &[&str]) -> Vec<Value> {
    let state = tempfile::tempdir().unwrap();
    let mut request = json!({"protocol": 2, "op": "read", "source": "mail", "cursor": null, "state_dir": state.path(), "config": config}).to_string();
    for reference in refs {
        request += &format!("\n{}", json!({"ref": reference}));
    }
    let run = run(
        Command::new(env!("CARGO_BIN_EXE_msgarc-plugin-pst")),
        &request,
    );
    assert!(run.success, "{}", run.stderr);
    run.records
}

/// The PST plugin's answer to `attachment` for `reference`.
pub fn pst_attachment(config: &Value, reference: &str) -> Run {
    let state = tempfile::tempdir().unwrap();
    let exe = env!("CARGO_BIN_EXE_msgarc-plugin-pst");
    spawn_in(
        exe,
        state.path(),
        "attachment",
        config,
        &Value::Null,
        Some(reference),
        &[],
        &[],
    )
}

/// Runs `msgarc-plugin-pst` with `args` and no request: its own command line, such as `--stats`.
pub fn pst_command(args: &[&std::path::Path]) -> (bool, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_msgarc-plugin-pst"))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (
        output.status.success(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// Writes a PST file at `path` whose folders hold `mails`, through pstsmith's EML conversion.
/// A folder named `Inbox`, `Sent Items` or `Deleted Items` is the store's own folder of that name.
pub fn pst_file(path: &std::path::Path, folders: &[(&str, &[&str])]) {
    let source = tempfile::tempdir().unwrap();
    for (folder, mails) in folders {
        let dir = source.path().join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        for (i, mail) in mails.iter().enumerate() {
            std::fs::write(dir.join(format!("{i:04}.eml")), mail.replace('\n', "\r\n")).unwrap();
        }
    }
    let _ = std::fs::remove_file(path);
    let mut converter = pstsmith::convert::mail::Converter::create(
        pstsmith::convert::Output::File(path.to_path_buf()),
        &pstsmith::convert::ManifestOptions::default(),
    )
    .unwrap();
    for (folder, _) in folders {
        converter.add_path(&source.path().join(folder)).unwrap();
    }
    converter.finish().unwrap();
}

/// Runs the POP3 plugin once, as `plugin` runs the IMAP one.
pub fn pop3(op: &str, config: &Value, cursor: &Value) -> Run {
    pop3_with(op, config, cursor, &[(PASSWORD_ENV, PASSWORD)], &[])
}

/// Runs the POP3 plugin as `plugin_with` runs the IMAP one.
pub fn pop3_with(
    op: &str,
    config: &Value,
    cursor: &Value,
    secrets: &[(&str, &str)],
    env: &[(&str, &str)],
) -> Run {
    spawn(
        env!("CARGO_BIN_EXE_msgarc-plugin-pop3"),
        op,
        config,
        cursor,
        secrets,
        env,
    )
}

/// Runs the IMAP plugin with `state` as its state folder, which holds the originals it keeps.
/// `reference` is the `ref` of an `attachment` request.
pub fn plugin_in(
    state: &std::path::Path,
    op: &str,
    config: &Value,
    cursor: &Value,
    reference: Option<&str>,
) -> Run {
    let exe = env!("CARGO_BIN_EXE_msgarc-plugin-imap");
    let secrets = [(PASSWORD_ENV, PASSWORD)];
    spawn_in(exe, state, op, config, cursor, reference, &secrets, &[])
}

/// Runs the POP3 plugin as `plugin_in` runs the IMAP one.
pub fn pop3_in(
    state: &std::path::Path,
    op: &str,
    config: &Value,
    cursor: &Value,
    reference: Option<&str>,
) -> Run {
    let exe = env!("CARGO_BIN_EXE_msgarc-plugin-pop3");
    let secrets = [(PASSWORD_ENV, PASSWORD)];
    spawn_in(exe, state, op, config, cursor, reference, &secrets, &[])
}

/// The bytes that the `data` records of an `attachment` answer carry.
pub fn data(run: &Run) -> Vec<u8> {
    use base64::Engine;
    run.records
        .iter()
        .filter(|record| record["type"] == "data")
        .flat_map(|record| {
            base64::engine::general_purpose::STANDARD
                .decode(record["base64"].as_str().unwrap())
                .unwrap()
        })
        .collect()
}

fn spawn(
    exe: &str,
    op: &str,
    config: &Value,
    cursor: &Value,
    secrets: &[(&str, &str)],
    env: &[(&str, &str)],
) -> Run {
    let state = tempfile::tempdir().unwrap();
    spawn_in(exe, state.path(), op, config, cursor, None, secrets, env)
}

#[allow(clippy::too_many_arguments)]
fn spawn_in(
    exe: &str,
    state: &std::path::Path,
    op: &str,
    config: &Value,
    cursor: &Value,
    reference: Option<&str>,
    secrets: &[(&str, &str)],
    env: &[(&str, &str)],
) -> Run {
    let mut request = json!({"protocol": 2, "op": op, "source": "mail", "cursor": cursor, "state_dir": state, "config": config});
    if let Some(reference) = reference {
        // `discard` takes hashes, separated by commas here; `attachment` takes one ref.
        if op == "discard" {
            request["hashes"] = json!(reference.split(',').collect::<Vec<_>>());
        } else {
            request["ref"] = json!(reference);
        }
    }
    if !secrets.is_empty() {
        request["secrets"] = secrets
            .iter()
            .map(|(name, value)| (name.to_string(), json!(value)))
            .collect::<serde_json::Map<_, _>>()
            .into();
    }
    let mut command = Command::new(exe);
    command.env_remove(PASSWORD_ENV);
    for (name, value) in env {
        command.env(name, value);
    }
    run(command, &request.to_string())
}

/// Runs `command` with `input` and a line ending on stdin.
fn run(mut command: Command, input: &str) -> Run {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    writeln!(child.stdin.take().unwrap(), "{input}").unwrap();
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8(output.stdout).expect("stdout is UTF-8");
    Run {
        records: stdout
            .lines()
            .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}")))
            .collect(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        success: output.status.success(),
    }
}

/// Runs the plugin `name` (`imap`, `pop3` or `pst`) with the request `annotate` and `items` as the
/// stored items that follow the request line. It needs no server and no password.
pub fn annotate(name: &str, config: &Value, items: &[Value]) -> Run {
    let exe = match name {
        "imap" => env!("CARGO_BIN_EXE_msgarc-plugin-imap"),
        "pop3" => env!("CARGO_BIN_EXE_msgarc-plugin-pop3"),
        "pst" => env!("CARGO_BIN_EXE_msgarc-plugin-pst"),
        other => panic!("no plugin {other}"),
    };
    let state = tempfile::tempdir().unwrap();
    let request = json!({"protocol": 2, "op": "annotate", "source": "mail", "cursor": null, "state_dir": state.path(), "config": config});
    let mut child = Command::new(exe)
        .env_remove(PASSWORD_ENV)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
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
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        success: output.status.success(),
    }
}

/// A stored mail as the host hands it to `annotate`, with `headers` in `extra`.
pub fn stored(id: &str, headers: &str) -> Value {
    json!({"type": "item", "id": id, "container": {"id": id}, "sender": {"id": "a@example.com", "name": "A"},
           "ts": "2026-11-27T01:00:00Z", "text": "본문", "title": "제목", "folder": "INBOX",
           "extra": {"headers": headers}})
}

// Synthetic mails that both plugins read.

/// A notice of a review system.
pub const REVIEW: &str = "Message-ID: <g1@example.com>
From: Kim (Code Review) <review@example.com>
To: tester@example.com
Subject: Change in msgarc[main]: fix the scheduler
Date: Thu, 26 Nov 2026 11:00:00 +0900
X-Gerrit-MessageType: newpatchset
Content-Type: text/plain; charset=utf-8

Kim has uploaded patch set 2.
";

pub const FIRST: &str = "Message-ID: <t1@example.com>
From: 홍길동 <Hong@example.com>
To: tester@example.com
Subject: 주간 회의 일정
Date: Thu, 26 Nov 2026 10:00:00 +0900
Content-Type: text/plain; charset=utf-8

이번 주 회의는 목요일 3시입니다.
";

pub const REPLY: &str = "Message-ID: <t2@example.com>
From: Tester <tester@example.com>
To: 홍길동 <hong@example.com>
Cc: kim@example.com
Subject: Re: 주간 회의 일정
In-Reply-To: <t1@example.com>
References: <t1@example.com>
Date: Thu, 26 Nov 2026 10:30:00 +0900
Content-Type: text/plain; charset=utf-8

참석하겠습니다.

2026년 11월 26일 (목) 오전 10:00, 홍길동 <hong@example.com>님이 작성:
> 이번 주 회의는 목요일 3시입니다.
";

pub const SECOND_REPLY: &str = "Message-ID: <t3@example.com>
From: 홍길동 <hong@example.com>
To: tester@example.com
Subject: RE: Re: 주간 회의 일정
In-Reply-To: <t2@example.com>
References: <t1@example.com> <t2@example.com>
Date: Thu, 26 Nov 2026 11:00:00 +0900
Content-Type: text/plain; charset=utf-8

감사합니다.

-----Original Message-----
From: Tester
참석하겠습니다.
";

/// An Outlook forward: the mail it forwards follows a quote header.
pub const FORWARD: &str = "Message-ID: <f1@example.com>
From: Tester <tester@example.com>
To: lee@example.com
Subject: FW: 주간 회의 일정
Date: Thu, 26 Nov 2026 12:00:00 +0900
Content-Type: text/plain; charset=utf-8

참고하세요.

-----Original Message-----
From: 홍길동
이번 주 회의는 목요일 3시입니다.
";

/// EUC-KR in the subject (an RFC 2047 encoded word) and in the body (base64).
pub const LEGACY: &str = "Message-ID: <k1@example.com>
From: =?EUC-KR?B?utCx4iCw+MH2?= <notice@example.com>
To: tester@example.com
Subject: =?EUC-KR?B?utCx4iCw+MH2?=
Date: Fri, 27 Nov 2026 09:00:00 +0900
Content-Type: text/plain; charset=euc-kr
Content-Transfer-Encoding: base64

vsiz58fPvLy/5C4gtNnAvSDB1iC/+b/kwM/AuiDI3rmrwNS0z7TZLg==
";

/// ISO-2022-KR (RFC 1557) in a B encoded word (the subject), a Q encoded word (the sender's name)
/// and an encoded file name, and in body parts as they are, in base64 and in quoted-printable HTML.
pub const ISO_2022_KR: &str = "Message-ID: <k2@example.com>
From: =?ISO-2022-KR?Q?=1B=24=29C=0ECQ9=2BF=40=0F?= <notice@example.com>
To: tester@example.com
Subject: =?ISO-2022-KR?B?GyQpQw46UDFiDyAOMHhBdg8=?=
Date: Fri, 27 Nov 2026 10:00:00 +0900
Content-Type: multipart/mixed; boundary=\"b1\"

--b1
Content-Type: text/plain; charset=ISO-2022-KR

\x1b$)C\x0e>H3gGO<<?d\x0f.
--b1
Content-Type: text/plain; charset=iso-2022-kr
Content-Transfer-Encoding: base64

GyQpQw40WUA9DyAOQVYPIA4/eT9kQE9AOg8gDkheOStAVDRPNFkPLg==
--b1
Content-Type: text/html; charset=\"iso-2022-kr\"
Content-Transfer-Encoding: quoted-printable

<p>=1B$)C=0E0(;gGU4O4Y=0F.</p>
--b1
Content-Type: text/plain; charset=utf-8
Content-Disposition: attachment; filename=\"=?ISO-2022-KR?B?GyQpQw46ODBtPC0PLnR4dA==?=\"

attached
--b1--
";

/// HTML only, an attachment, and no Message-ID.
pub const HTML: &str = "From: lunch@example.com
To: tester@example.com
Subject: 점심 투표
Date: Fri, 27 Nov 2026 11:30:00 +0900
Content-Type: multipart/mixed; boundary=\"b1\"

--b1
Content-Type: text/html; charset=utf-8

<html><body><p>점심 <b>메뉴</b> 투표</p></body></html>
--b1
Content-Type: application/pdf; name=\"menu.pdf\"
Content-Disposition: attachment; filename=\"menu.pdf\"
Content-Transfer-Encoding: base64

JVBERi0xLjQK
--b1--
";

/// An image shown in the body and the file of `HTML` once more.
pub const INLINE: &str = "Message-ID: <i1@example.com>
From: lunch@example.com
To: tester@example.com
Subject: 메뉴판
Date: Fri, 27 Nov 2026 12:00:00 +0900
Content-Type: multipart/mixed; boundary=\"b1\"

--b1
Content-Type: multipart/related; boundary=\"b2\"

--b2
Content-Type: text/html; charset=utf-8

<html><body><p>메뉴판입니다</p><img src=\"cid:logo@example.com\"></body></html>
--b2
Content-Type: image/png; name=\"logo.png\"
Content-Disposition: inline; filename=\"logo.png\"
Content-ID: <logo@example.com>
Content-Transfer-Encoding: base64

iVBORw==
--b2--
--b1
Content-Type: application/pdf; name=\"menu.pdf\"
Content-Disposition: attachment; filename=\"menu.pdf\"
Content-Transfer-Encoding: base64

JVBERi0xLjQK
--b1--
";
