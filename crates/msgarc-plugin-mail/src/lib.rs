//! What the mail plugins `msgarc-plugin-imap` and `msgarc-plugin-pop3` share (ADR 0005): the
//! answers to every op but the fetch itself, the mapping of a mail to an item, the connection to the
//! server, and the originals of attachments. `docs/design/plugins.md`, "Mail plugins", describes
//! their configuration.

pub mod category;
pub mod mail;

use std::io::{Read, Write};
use std::net::{IpAddr, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use category::{Rule, Rules};
use msgarc_protocol::{
    Annotation, Capabilities, DATA_BYTES, Describe, Discarded, Missing, Op, PROTOCOL_VERSION, Part,
    Record, SecretError, Secrets, request, write,
};
use serde::de::DeserializeOwned;
use serde_json::Value;

/// A cursor follows at most this many mails.
pub const CURSOR_EVERY: usize = 100;

/// The bytes of one mail that a plugin holds; a larger mail is passed over.
pub const MAX_MAIL_BYTES: usize = 256 * 1024 * 1024;

pub trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

/// Where the server is and how to reach it, as `[source.config]` gives it.
pub struct Server<'a> {
    pub host: &'a str,
    pub port: u16,
    pub tls: bool,
    pub ca_file: Option<&'a str>,
    pub timeout: Duration,
}

/// What a plugin that reads mail from a server has of its own: its `[source.config]`, its cursor and
/// its fetch. [`run`] answers every op with it.
pub trait Plugin: DeserializeOwned {
    /// The `name` that `describe` answers; the program is `msgarc-plugin-<NAME>`.
    const NAME: &'static str;
    /// The `v` of the cursor that this version writes. A cursor with another `v` fails a fetch.
    const CURSOR_VERSION: u32;
    type Cursor: Default + DeserializeOwned;

    fn keys(&self) -> Keys<'_>;

    /// Writes the items after `cursor` and the cursors, but not `done`. `originals` is None when
    /// the configuration keeps no originals.
    fn fetch(
        &self,
        secrets: &Secrets,
        cursor: Self::Cursor,
        originals: Option<&Originals>,
        rules: &Rules,
        out: &mut impl Write,
    ) -> Result<(), String>;
}

/// The keys of `[source.config]` that [`run`] reads.
pub struct Keys<'a> {
    pub restrictions: &'a [String],
    pub attachments: bool,
    pub attachment_max_bytes: Option<u64>,
    pub categories: &'a [Rule],
    pub default_categories: bool,
}

/// The `main` of the plugin `P`: answers the request, and on a failure writes it to stderr and
/// exits with code 1.
pub fn run<P: Plugin>() {
    if let Err(message) = answer::<P>() {
        eprintln!("msgarc-plugin-{}: {message}", P::NAME);
        std::process::exit(1);
    }
}

fn answer<P: Plugin>() -> Result<(), String> {
    let request = request()?;
    let config: P = serde_json::from_value(request.config)
        .map_err(|e| format!("[source.config] is not valid: {e}"))?;
    let keys = config.keys();
    let rules = Rules::new(keys.categories.to_vec(), keys.default_categories)
        .map_err(|e| format!("[source.config] is not valid: {e}"))?;
    let mut out = std::io::stdout().lock();
    let originals = Originals::new(&request.state_dir, keys.attachment_max_bytes);
    match request.op {
        Op::Describe => {
            let describe = Describe {
                protocol: PROTOCOL_VERSION,
                name: P::NAME.to_string(),
                kind: "email".to_string(),
                restrictions: keys.restrictions.to_vec(),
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
                None | Some(Value::Null) => P::Cursor::default(),
                Some(value) => (value["v"] == P::CURSOR_VERSION)
                    .then(|| serde_json::from_value(value).ok())
                    .flatten()
                    .ok_or(
                        "the cursor is not one this plugin wrote; run a full re-ingest (--full)",
                    )?,
            };
            let keep = keys.attachments.then_some(&originals);
            config.fetch(&request.secrets, cursor, keep, &rules, &mut out)?;
            write(&mut out, &Record::<Value>::Done)
        }
        Op::Attachment => originals.answer(request.reference.as_deref(), &mut out),
        Op::Discard => write(&mut out, &originals.discard(&request.hashes)?),
        Op::Annotate => annotate(&rules, &mut out),
        Op::Read => Err("this plugin reads no text again".to_string()),
    }
}

/// The originals of attachments that the plugin owns (ADR 0008): one file per content under
/// `<state_dir>/attachments`, named by the BLAKE3 hash of its bytes.
pub struct Originals {
    dir: PathBuf,
    /// `attachment_max_bytes` of the configuration; None keeps an original of any size.
    max_bytes: Option<u64>,
}

impl Originals {
    pub fn new(state_dir: &str, max_bytes: Option<u64>) -> Originals {
        Originals {
            dir: PathBuf::from(state_dir).join("attachments"),
            max_bytes,
        }
    }

    fn path(&self, hash: &str) -> PathBuf {
        self.dir.join(&hash[..2]).join(hash)
    }

    /// Stores `bytes` and returns their hash, which is also their `ref`. None when they are larger
    /// than the configuration allows.
    pub fn keep(&self, bytes: &[u8]) -> Result<Option<String>, String> {
        if self.max_bytes.is_some_and(|max| bytes.len() as u64 > max) {
            return Ok(None);
        }
        let hash = blake3::hash(bytes).to_hex().to_string();
        let path = self.path(&hash);
        // A copy of another length is damaged, and is written again.
        if std::fs::metadata(&path)
            .is_ok_and(|meta| meta.is_file() && meta.len() == bytes.len() as u64)
        {
            return Ok(Some(hash));
        }
        let folder = path.parent().expect("the path has a folder");
        let failed = |what: &str, e: std::io::Error| format!("{what} {}: {e}", path.display());
        std::fs::create_dir_all(folder).map_err(|e| failed("creating the folder of", e))?;
        // Renamed into place once whole - a reader never sees half a file.
        let partial = folder.join(format!("{hash}.{}.partial", std::process::id()));
        std::fs::File::create(&partial)
            .and_then(|mut file| {
                file.write_all(bytes)?;
                file.sync_all()
            })
            .and_then(|()| std::fs::rename(&partial, &path))
            .map_err(|e| {
                let _ = std::fs::remove_file(&partial);
                failed("storing the attachment", e)
            })?;
        Ok(Some(hash))
    }

    /// Deletes the copies with these hashes and returns the bytes that freed. A copy that is not
    /// there counts as none, so that the host may ask twice.
    pub fn discard(&self, hashes: &[String]) -> Result<Discarded, String> {
        let mut bytes = 0;
        for hash in hashes {
            if !msgarc_protocol::is_hash(hash) {
                return Err("the request names a hash that this plugin did not write".to_string());
            }
            let path = self.path(hash);
            let size = match std::fs::metadata(&path) {
                Ok(meta) => meta.len(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("{}: {e}", path.display())),
            };
            match std::fs::remove_file(&path) {
                Ok(()) => bytes += size,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("deleting {}: {e}", path.display())),
            }
        }
        Ok(Discarded { bytes })
    }

    /// Answers `attachment`: the bytes of `reference` as `data` lines and `done`, or an `error` line.
    pub fn answer(&self, reference: Option<&str>, out: &mut impl Write) -> Result<(), String> {
        let hash = reference
            .filter(|reference| msgarc_protocol::is_hash(reference))
            .ok_or("the request has no ref that this plugin wrote")?;
        let mut file = match std::fs::File::open(self.path(hash)) {
            Ok(file) => file,
            Err(e) => {
                let code = if e.kind() == std::io::ErrorKind::NotFound {
                    Missing::Gone
                } else {
                    Missing::Unavailable
                };
                let msg = format!("the stored original: {e}");
                return write(out, &Part::Error { code, msg });
            }
        };
        send(&mut file, out)
    }
}

/// Writes what `source` holds as `data` lines, then `done`.
pub fn send(source: &mut impl Read, out: &mut impl Write) -> Result<(), String> {
    let mut buffer = vec![0; DATA_BYTES];
    loop {
        let mut filled = 0;
        while filled < buffer.len() {
            match source.read(&mut buffer[filled..]) {
                Ok(0) => break,
                Ok(read) => filled += read,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(format!("reading the original: {e}")),
            }
        }
        if filled == 0 {
            return write(out, &Part::Done);
        }
        let base64 = base64::engine::general_purpose::STANDARD.encode(&buffer[..filled]);
        write(out, &Part::Data { base64 })?;
    }
}

/// Answers `annotate`: the category by `rules` and the aliases of every stored item that follows
/// the request line on stdin, in the order of the items, then `done`.
pub fn annotate(rules: &category::Rules, out: &mut impl Write) -> Result<(), String> {
    for line in std::io::stdin().lines() {
        let line = line.map_err(|e| format!("reading the stored items: {e}"))?;
        let record: Record<Value> =
            serde_json::from_str(&line).map_err(|e| format!("a stored item is not valid: {e}"))?;
        let Record::Item(item) = record else {
            return Err("annotate takes item lines only".to_string());
        };
        let category = rules.category(&item);
        let aliases = mail::stored_aliases(&item);
        write(
            out,
            &Annotation::Category {
                id: item.id,
                aliases,
                category,
            },
        )?;
    }
    write(out, &Annotation::Done)
}

/// The password of the variable `password_env`, from the request's secrets or, under a host that
/// sends none, the environment. Both the password and `user` go into a command line, so neither
/// may hold a line break.
pub fn password(user: &str, password_env: &str, secrets: &Secrets) -> Result<String, String> {
    // A message names the variable only once it is found: password_env may hold the password.
    let password = secrets.var(password_env).map_err(|e| match e {
        SecretError::NotSet(_) if is_variable_name(password_env) => "the variable that password_env names is set neither in the request's secrets nor in the environment; list it in the source's secrets".to_string(),
        SecretError::NotSet(_) => "the variable that password_env names is set neither in the request's secrets nor in the environment, and password_env is not a variable name (letters, digits and _): it holds the name of the variable, not the password".to_string(),
        SecretError::NotUnicode(_) => format!("the password variable {e}"),
    })?;
    let breaks = |text: &str| text.contains(['\r', '\n', '\0']);
    if breaks(user) {
        return Err("user holds a line break".to_string());
    }
    if breaks(&password) {
        return Err(format!("the password in {password_env} holds a line break"));
    }
    Ok(password)
}

/// Whether `name` has the form of a variable name: letters, digits and `_`, not starting with a
/// digit.
fn is_variable_name(name: &str) -> bool {
    name.starts_with(|c: char| !c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// A connection to `server`: TLS from the first byte, or plain text to a loopback host only. Reads
/// and writes time out after `server.timeout`.
pub fn connect(server: &Server) -> Result<Box<dyn Stream>, String> {
    if !server.tls && !is_loopback(server.host) {
        return Err(format!(
            "tls = false is accepted for a loopback host only, not {}",
            server.host
        ));
    }
    let address = (server.host, server.port)
        .to_socket_addrs()
        .map_err(|e| format!("resolving {}: {e}", server.host))?
        .next()
        .ok_or_else(|| format!("{} has no address", server.host))?;
    let tcp = TcpStream::connect_timeout(&address, server.timeout)
        .map_err(|e| format!("connecting to {}:{}: {e}", server.host, server.port))?;
    tcp.set_read_timeout(Some(server.timeout))
        .and_then(|()| tcp.set_write_timeout(Some(server.timeout)))
        .map_err(|e| format!("setting the timeouts: {e}"))?;
    if server.tls {
        Ok(Box::new(tls(server, tcp)?))
    } else {
        Ok(Box::new(tcp))
    }
}

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn tls(
    server: &Server,
    tcp: TcpStream,
) -> Result<rustls::StreamOwned<rustls::ClientConnection, TcpStream>, String> {
    let mut roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    if let Some(file) = server.ca_file {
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
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from(server.host.to_string())
        .map_err(|e| format!("{} as a TLS name: {e}", server.host))?;
    let connection =
        rustls::ClientConnection::new(Arc::new(config), name).map_err(|e| format!("TLS: {e}"))?;
    Ok(rustls::StreamOwned::new(connection, tcp))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_original_of_any_size_is_kept_unless_the_configuration_sets_a_limit() {
        let state = tempfile::tempdir().unwrap();
        let dir = state.path().to_str().unwrap();
        // Larger than any limit a default would plausibly set.
        let large = vec![7u8; 64 * 1024 * 1024 + 1];
        let hash = Originals::new(dir, None)
            .keep(&large)
            .unwrap()
            .expect("no limit without the key");
        let kept = state
            .path()
            .join("attachments")
            .join(&hash[..2])
            .join(&hash);
        assert_eq!(std::fs::metadata(kept).unwrap().len(), large.len() as u64);

        let limited = Originals::new(dir, Some(8));
        assert_eq!(limited.keep(b"123456789").unwrap(), None);
        assert!(limited.keep(b"12345678").unwrap().is_some());
    }
}
