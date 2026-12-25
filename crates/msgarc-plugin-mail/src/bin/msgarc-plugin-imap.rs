//! The IMAP source plugin (R20, ADR 0004): reads the mail of an account's mailboxes over IMAP and
//! writes it as items of protocol v2. The keys of `[source.config]`, the mapping of a mail to an item
//! and the cursor are described in `docs/design/plugins.md`, "IMAP plugin".

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::time::Duration;

use msgarc_plugin_mail::category::{Rule, Rules};
use msgarc_plugin_mail::{CURSOR_EVERY, Originals, Server, Stream, connect, mail, password};
use msgarc_protocol::{
    Capabilities, Describe, Op, PROTOCOL_VERSION, Record, Secrets, log, request, write,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const CURSOR_VERSION: u32 = 1;

/// The bytes of mail one `UID FETCH` asks for, unless one mail alone is larger. The imap crate holds
/// a whole answer in memory, and nothing is written while it arrives: 8 MiB arrive within the host's
/// default no-output timeout of 10 minutes over 128 kbit/s.
const BATCH_BYTES: u64 = 8 * 1024 * 1024;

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
    mailboxes: Option<Vec<String>>,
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
    993
}

fn yes() -> bool {
    true
}

fn default_timeout() -> u64 {
    60
}

/// For each mailbox, its UIDVALIDITY and the highest UID written.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct Cursor {
    v: u32,
    mailboxes: BTreeMap<String, Position>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Position {
    uidvalidity: u32,
    uid: u32,
}

type Session = imap::Session<Box<dyn Stream>>;

fn main() {
    if let Err(message) = run() {
        eprintln!("msgarc-plugin-imap: {message}");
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
                name: "imap".to_string(),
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
            let mut session = login(&config, &request.secrets)?;
            let keep = config.attachments.then_some(&originals);
            let result = fetch(&mut session, &config, cursor, keep, &rules, &mut out);
            let _ = session.logout();
            result?;
            write(&mut out, &Record::<Value>::Done)
        }
        Op::Attachment => originals.answer(request.reference.as_deref(), &mut out),
        Op::Discard => write(&mut out, &originals.discard(&request.hashes)?),
        Op::Annotate => msgarc_plugin_mail::annotate(&rules, &mut out),
        Op::Read => Err("this plugin reads no text again".to_string()),
    }
}

fn login(config: &Config, secrets: &Secrets) -> Result<Session, String> {
    let password = password(&config.user, &config.password_env, secrets)?;
    let stream = connect(&Server {
        host: &config.host,
        port: config.port,
        tls: config.tls,
        ca_file: config.ca_file.as_deref(),
        timeout: Duration::from_secs(config.timeout_seconds.max(1)),
    })?;
    let mut client = imap::Client::new(stream);
    client
        .read_greeting()
        .map_err(|e| format!("reading the server greeting: {e}"))?;
    client
        .login(&config.user, &password)
        .map_err(|(e, _)| format!("login as {} failed: {e}", config.user))
}

/// The mailboxes to read: those of the configuration, or `INBOX` and every mailbox marked `\Sent`,
/// with a warning when none is. Each is the name as the server spells it (modified UTF-7) and as
/// people read it.
fn mailboxes(
    session: &mut Session,
    config: &Config,
    out: &mut impl Write,
) -> Result<Vec<(String, String)>, String> {
    if let Some(names) = &config.mailboxes {
        return Ok(names
            .iter()
            .map(|name| (utf7::encode(name), name.clone()))
            .collect());
    }
    let mut names = vec![("INBOX".to_string(), "INBOX".to_string())];
    for name in sent_mailboxes(session)? {
        if !names.iter().any(|(wire, _)| *wire == name) {
            let readable = utf7::decode(&name);
            names.push((name, readable));
        }
    }
    if names.len() == 1 {
        log(
            out,
            "warn",
            "the server marks no mailbox \\Sent, so no sent mail is read; name the mailboxes to read in `mailboxes` of [source.config]",
        )?;
    }
    Ok(names)
}

/// The names of the mailboxes the server marks `\Sent`, as it spells them. A server with the
/// capability `SPECIAL-USE` gives the marks when the `LIST` asks for them (RFC 6154); another may
/// give them in a plain `LIST`.
fn sent_mailboxes(session: &mut Session) -> Result<Vec<String>, String> {
    let capabilities = session
        .capabilities()
        .map_err(|e| format!("asking for the capabilities of the server: {e}"))?;
    let special_use = capabilities.iter().any(|c| match c {
        imap_proto::Capability::Atom(atom) => atom.eq_ignore_ascii_case("SPECIAL-USE"),
        _ => false,
    });
    let command = match special_use {
        true => "LIST \"\" \"*\" RETURN (SPECIAL-USE)",
        false => "LIST \"\" \"*\"",
    };
    let answer = session
        .run_command_and_read_response(command)
        .map_err(|e| format!("listing the mailboxes: {e}"))?;
    let mut rest = answer.as_slice();
    let mut sent = Vec::new();
    while !rest.is_empty() {
        let (next, response) = imap_proto::parser::parse_response(rest)
            .map_err(|_| "the server's list of mailboxes cannot be read".to_string())?;
        if let imap_proto::Response::MailboxData(imap_proto::MailboxDatum::List {
            name_attributes,
            name,
            ..
        }) = response
            && name_attributes.contains(&imap_proto::NameAttribute::Sent)
        {
            sent.push(name.into_owned());
        }
        rest = next;
    }
    Ok(sent)
}

/// Mailbox names in the modified UTF-7 of RFC 3501, section 5.1.3.
mod utf7 {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+,";

    pub fn encode(name: &str) -> String {
        let mut out = String::new();
        let mut run: Vec<u16> = Vec::new();
        for c in name.chars().chain(std::iter::once('\u{0}')) {
            let printable = (' '..='~').contains(&c);
            if !printable && c != '\u{0}' {
                run.extend(c.encode_utf16(&mut [0; 2]).iter());
                continue;
            }
            if !run.is_empty() {
                out.push('&');
                let bytes: Vec<u8> = run.iter().flat_map(|unit| unit.to_be_bytes()).collect();
                for chunk in bytes.chunks(3) {
                    let n = chunk.iter().fold(0u32, |n, b| n << 8 | u32::from(*b))
                        << (8 * (3 - chunk.len()));
                    for i in 0..=chunk.len() {
                        out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
                    }
                }
                out.push('-');
                run.clear();
            }
            match c {
                '&' => out.push_str("&-"),
                '\u{0}' => {}
                c => out.push(c),
            }
        }
        out
    }

    /// `name` as people read it; a name that is not valid modified UTF-7 stays as it is.
    pub fn decode(name: &str) -> String {
        decoded(name).unwrap_or_else(|| name.to_string())
    }

    fn decoded(name: &str) -> Option<String> {
        let mut out = String::new();
        let mut rest = name;
        while let Some(at) = rest.find('&') {
            out.push_str(&rest[..at]);
            let end = rest[at..].find('-')? + at;
            let encoded = &rest[at + 1..end];
            if encoded.is_empty() {
                out.push('&');
            } else {
                let mut bits = 0u32;
                let mut count = 0;
                let mut bytes = Vec::new();
                for b in encoded.bytes() {
                    let value = ALPHABET.iter().position(|a| *a == b)? as u32;
                    bits = bits << 6 | value;
                    count += 6;
                    if count >= 8 {
                        count -= 8;
                        bytes.push((bits >> count) as u8);
                        bits &= (1 << count) - 1;
                    }
                }
                let units: Vec<u16> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| u16::from_be_bytes(*pair))
                    .collect();
                out.push_str(&String::from_utf16(&units).ok()?);
            }
            rest = &rest[end + 1..];
        }
        out.push_str(rest);
        Some(out)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_examples_of_rfc_3501_and_korean_names() {
            for (name, wire) in [
                ("~peter/mail/台北/日本語", "~peter/mail/&U,BTFw-/&ZeVnLIqe-"),
                ("보낸편지함", "&vPSwuNO4ycDVaA-"),
                ("받은메일/2026", "&vBvHQLpUx3w-/2026"),
                ("Sent & Drafts", "Sent &- Drafts"),
                ("INBOX", "INBOX"),
            ] {
                assert_eq!(encode(name), wire, "{name}");
                assert_eq!(decode(wire), name, "{wire}");
            }
            assert_eq!(decode("&bad"), "&bad", "not modified UTF-7: as it is");
        }
    }
}

fn fetch(
    session: &mut Session,
    config: &Config,
    mut cursor: Cursor,
    originals: Option<&Originals>,
    rules: &Rules,
    out: &mut impl Write,
) -> Result<(), String> {
    cursor.v = CURSOR_VERSION;
    for (wire, name) in mailboxes(session, config, out)? {
        let mailbox = session
            .examine(&wire)
            .map_err(|e| format!("opening mailbox {name}: {e}"))?;
        let uidvalidity = mailbox
            .uid_validity
            .ok_or_else(|| format!("mailbox {name} has no UIDVALIDITY"))?;
        // Another UIDVALIDITY means the UIDs were renumbered: read the mailbox from the start.
        let after = cursor
            .mailboxes
            .get(&name)
            .filter(|position| position.uidvalidity == uidvalidity)
            .map_or(0, |position| position.uid);
        let mut uids: Vec<u32> = session
            .uid_search(format!("UID {}:*", after + 1))
            .map_err(|e| format!("searching mailbox {name}: {e}"))?
            .into_iter()
            .filter(|uid| *uid > after)
            .collect();
        uids.sort_unstable();
        for chunk in uids.chunks(CURSOR_EVERY) {
            let batches = match session.uid_fetch(set(chunk), "(UID RFC822.SIZE)") {
                Ok(fetches) => {
                    let sizes: HashMap<u32, u64> = fetches
                        .iter()
                        .filter_map(|f| Some((f.uid?, u64::from(f.size?))))
                        .collect();
                    batches(chunk, &sizes)
                }
                // Without sizes, a batch of one mail is as small as a batch gets.
                Err(e) if refused(&e) => chunk.chunks(1).collect(),
                Err(e) => return Err(format!("fetching sizes from mailbox {name}: {e}")),
            };
            for batch in batches {
                if !read(session, batch, &name, originals, rules, out)? {
                    // Each mail is asked for alone, and one refused alone is passed over, so that
                    // the cursor gets past it.
                    for uid in batch {
                        let alone = std::slice::from_ref(uid);
                        if batch.len() > 1 && read(session, alone, &name, originals, rules, out)? {
                            continue;
                        }
                        log(
                            out,
                            "warn",
                            &format!("the server refuses to send {name} UID {uid}; passed over"),
                        )?;
                    }
                }
                let last = *batch.last().expect("batches are not empty");
                cursor.mailboxes.insert(
                    name.clone(),
                    Position {
                        uidvalidity,
                        uid: last,
                    },
                );
                write(out, &json!({"type": "cursor", "value": cursor}))?;
            }
        }
        if uids.is_empty() {
            cursor.mailboxes.insert(
                name.clone(),
                Position {
                    uidvalidity,
                    uid: after,
                },
            );
            write(out, &json!({"type": "cursor", "value": cursor}))?;
        }
    }
    Ok(())
}

/// Writes the items of the mails `uids` of the open mailbox `name`. False when the server refuses
/// to send them; a failure of the connection is an error.
fn read(
    session: &mut Session,
    uids: &[u32],
    name: &str,
    originals: Option<&Originals>,
    rules: &Rules,
    out: &mut impl Write,
) -> Result<bool, String> {
    let fetches = match session.uid_fetch(set(uids), "(UID INTERNALDATE BODY.PEEK[])") {
        Ok(fetches) => fetches,
        Err(e) if refused(&e) => return Ok(false),
        Err(e) => return Err(format!("fetching from mailbox {name}: {e}")),
    };
    // A server may add FETCH answers that were not asked for, such as the flags of a mail that
    // another client changed, whether the batch holds that mail or not.
    let mut bodies: HashMap<u32, (&[u8], Option<String>)> = HashMap::new();
    for fetch in fetches.iter() {
        if let (Some(uid), Some(raw)) = (fetch.uid, fetch.body())
            && uids.contains(&uid)
        {
            let internal = fetch.internal_date().map(|date| date.to_rfc3339());
            bodies.entry(uid).or_insert((raw, internal));
        }
    }
    for uid in uids {
        let Some((raw, internal)) = bodies.get(uid) else {
            log(
                out,
                "warn",
                &format!("the server sent no body of {name} UID {uid}; passed over"),
            )?;
            continue;
        };
        let item = mail::item(raw, name, internal.as_deref(), originals)?;
        match item {
            Some((mut item, cut)) => {
                if cut {
                    log(
                        out,
                        "warn",
                        &format!(
                            "the body of {name} UID {uid} was cut at {} characters",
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
                &format!("{name} UID {uid} is not a readable mail; skipped"),
            )?,
        }
    }
    Ok(true)
}

/// Whether the server answered `NO` or `BAD`: it refuses the command, and the connection is fine.
fn refused(e: &imap::Error) -> bool {
    matches!(e, imap::Error::No(_) | imap::Error::Bad(_))
}

/// `uids` as an IMAP sequence set.
fn set(uids: &[u32]) -> String {
    let uids: Vec<String> = uids.iter().map(u32::to_string).collect();
    uids.join(",")
}

/// `uids` in batches of at most `BATCH_BYTES` by their `sizes`, in their order; a mail larger than
/// that is a batch of its own. A UID without a size counts as empty.
fn batches<'a>(uids: &'a [u32], sizes: &HashMap<u32, u64>) -> Vec<&'a [u32]> {
    let mut out = Vec::new();
    let (mut start, mut bytes) = (0, 0);
    for (at, uid) in uids.iter().enumerate() {
        let size = sizes.get(uid).copied().unwrap_or(0);
        if at > start && bytes + size > BATCH_BYTES {
            out.push(&uids[start..at]);
            (start, bytes) = (at, 0);
        }
        bytes += size;
    }
    if start < uids.len() {
        out.push(&uids[start..]);
    }
    out
}
