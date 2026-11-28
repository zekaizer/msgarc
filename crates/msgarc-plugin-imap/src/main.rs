//! The IMAP source plugin (R20, ADR 0004): reads the mail of an account's mailboxes over IMAP and
//! writes it as items of protocol v1. The keys of `[source.config]`, the mapping of a mail to an item
//! and the cursor are described in `docs/design/plugins.md`, "IMAP plugin".

mod mail;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{IpAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use msgarc_protocol::{Capabilities, Describe, Op, PROTOCOL_VERSION, Record, Request};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// A cursor follows at most this many mails.
const CURSOR_EVERY: usize = 100;

const CURSOR_VERSION: u32 = 1;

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
    labels: Vec<String>,
    #[serde(default = "default_timeout")]
    timeout_seconds: u64,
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

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

type Session = imap::Session<Box<dyn Stream>>;

fn main() {
    if let Err(message) = run() {
        eprintln!("msgarc-plugin-imap: {message}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| format!("reading the request: {e}"))?;
    let request: Request<Value> =
        serde_json::from_str(&line).map_err(|e| format!("the request is not valid: {e}"))?;
    if request.protocol != PROTOCOL_VERSION {
        return Err(format!("protocol {} is not supported", request.protocol));
    }
    let config: Config = serde_json::from_value(request.config)
        .map_err(|e| format!("[source.config] is not valid: {e}"))?;
    let mut out = std::io::stdout().lock();
    match request.op {
        Op::Describe => {
            let describe = Describe {
                protocol: PROTOCOL_VERSION,
                name: "imap".to_string(),
                kind: "email".to_string(),
                labels: config.labels,
                capabilities: Capabilities {
                    incremental: true,
                    deletes: false,
                },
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
            let mut session = connect(&config)?;
            let result = fetch(&mut session, &config, cursor, &mut out);
            let _ = session.logout();
            result?;
            write(&mut out, &Record::<Value>::Done)
        }
    }
}

/// Writes one line; a failed write ends the plugin, since the host has given up on the run.
fn write(out: &mut impl Write, value: &impl Serialize) -> Result<(), String> {
    let line = serde_json::to_string(value).expect("records serialize");
    writeln!(out, "{line}")
        .and_then(|()| out.flush())
        .map_err(|e| format!("writing to stdout: {e}"))
}

fn connect(config: &Config) -> Result<Session, String> {
    let password = std::env::var(&config.password_env).map_err(|_| {
        format!(
            "the password variable {} is not set; name it in the source's env list",
            config.password_env
        )
    })?;
    if !config.tls && !is_loopback(&config.host) {
        return Err(format!(
            "tls = false is accepted for a loopback host only, not {}",
            config.host
        ));
    }
    let address = (config.host.as_str(), config.port)
        .to_socket_addrs()
        .map_err(|e| format!("resolving {}: {e}", config.host))?
        .next()
        .ok_or_else(|| format!("{} has no address", config.host))?;
    let timeout = Duration::from_secs(config.timeout_seconds.max(1));
    let tcp = TcpStream::connect_timeout(&address, timeout)
        .map_err(|e| format!("connecting to {}:{}: {e}", config.host, config.port))?;
    tcp.set_read_timeout(Some(timeout))
        .and_then(|()| tcp.set_write_timeout(Some(timeout)))
        .map_err(|e| format!("setting the timeouts: {e}"))?;
    let stream: Box<dyn Stream> = if config.tls {
        Box::new(tls(config, tcp)?)
    } else {
        Box::new(tcp)
    };
    let mut client = imap::Client::new(stream);
    client
        .read_greeting()
        .map_err(|e| format!("reading the server greeting: {e}"))?;
    client
        .login(&config.user, &password)
        .map_err(|(e, _)| format!("login as {} failed: {e}", config.user))
}

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn tls(
    config: &Config,
    tcp: TcpStream,
) -> Result<rustls::StreamOwned<rustls::ClientConnection, TcpStream>, String> {
    let mut roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    if let Some(file) = &config.ca_file {
        use rustls::pki_types::{CertificateDer, pem::PemObject};
        for cert in
            CertificateDer::pem_file_iter(file).map_err(|e| format!("reading {file}: {e}"))?
        {
            let cert = cert.map_err(|e| format!("reading {file}: {e}"))?;
            roots
                .add(cert)
                .map_err(|e| format!("a certificate of {file}: {e}"))?;
        }
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(config.host.clone())
        .map_err(|e| format!("{} as a TLS name: {e}", config.host))?;
    let connection =
        rustls::ClientConnection::new(Arc::new(tls), name).map_err(|e| format!("TLS: {e}"))?;
    Ok(rustls::StreamOwned::new(connection, tcp))
}

/// The mailboxes to read: those of the configuration, or `INBOX` and every mailbox marked `\Sent`.
fn mailboxes(session: &mut Session, config: &Config) -> Result<Vec<String>, String> {
    if let Some(names) = &config.mailboxes {
        return Ok(names.clone());
    }
    let listed = session
        .list(None, Some("*"))
        .map_err(|e| format!("listing the mailboxes: {e}"))?;
    let mut names = vec!["INBOX".to_string()];
    for name in listed.iter() {
        let sent = name
            .attributes()
            .iter()
            .any(|a| matches!(a, imap_proto::NameAttribute::Sent));
        if sent && !names.iter().any(|n| n == name.name()) {
            names.push(name.name().to_string());
        }
    }
    Ok(names)
}

fn fetch(
    session: &mut Session,
    config: &Config,
    mut cursor: Cursor,
    out: &mut impl Write,
) -> Result<(), String> {
    cursor.v = CURSOR_VERSION;
    for name in mailboxes(session, config)? {
        let mailbox = session
            .examine(&name)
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
        for batch in uids.chunks(CURSOR_EVERY) {
            let set: Vec<String> = batch.iter().map(u32::to_string).collect();
            let fetches = session
                .uid_fetch(set.join(","), "(UID INTERNALDATE BODY.PEEK[])")
                .map_err(|e| format!("fetching from mailbox {name}: {e}"))?;
            let mut fetched: Vec<_> = fetches.iter().filter(|f| f.uid.is_some()).collect();
            fetched.sort_by_key(|f| f.uid);
            for message in fetched {
                let uid = message.uid.expect("filtered above");
                let internal = message.internal_date().map(|date| date.to_rfc3339());
                match message
                    .body()
                    .and_then(|raw| mail::item(raw, &name, internal.as_deref()))
                {
                    Some((item, cut)) => {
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
                        write(out, &Record::Item(Box::new(item)))?;
                    }
                    None => log(
                        out,
                        "warn",
                        &format!("{name} UID {uid} is not a readable mail; skipped"),
                    )?,
                }
            }
            let last = *batch.last().expect("chunks are not empty");
            cursor.mailboxes.insert(
                name.clone(),
                Position {
                    uidvalidity,
                    uid: last,
                },
            );
            write(out, &json!({"type": "cursor", "value": cursor}))?;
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

fn log(out: &mut impl Write, level: &str, msg: &str) -> Result<(), String> {
    write(
        out,
        &Record::<Value>::Log {
            level: level.to_string(),
            msg: msg.to_string(),
        },
    )
}
