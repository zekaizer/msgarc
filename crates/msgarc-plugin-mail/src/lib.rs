//! What the mail plugins `msgarc-plugin-imap` and `msgarc-plugin-pop3` share (ADR 0005): the
//! mapping of a mail to an item, the connection to the server, and the request and record lines of
//! protocol v2. `docs/design/plugins.md`, "Mail plugins", describes their configuration.

pub mod category;
pub mod mail;

use std::io::{Read, Write};
use std::net::{IpAddr, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use msgarc_protocol::{Annotation, Discarded, Missing, PROTOCOL_VERSION, Part, Record, Request};
use serde::Serialize;
use serde_json::Value;

/// A cursor follows at most this many mails.
pub const CURSOR_EVERY: usize = 100;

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

/// The bytes of one `data` line: 64 KiB of base64. The host holds a few lines at a time, so the
/// line is what bounds its memory. A multiple of three, so that only the last line is padded.
const DATA_BYTES: usize = 48 * 1024;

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

/// Answers `annotate`: the category of every stored item that follows the request line on stdin, by
/// `rules`, in the order of the items, then `done`.
pub fn annotate(rules: &category::Rules, out: &mut impl Write) -> Result<(), String> {
    for line in std::io::stdin().lines() {
        let line = line.map_err(|e| format!("reading the stored items: {e}"))?;
        let record: Record<Value> =
            serde_json::from_str(&line).map_err(|e| format!("a stored item is not valid: {e}"))?;
        let Record::Item(item) = record else {
            return Err("annotate takes item lines only".to_string());
        };
        let category = rules.category(&item);
        write(
            out,
            &Annotation::Category {
                id: item.id,
                category,
            },
        )?;
    }
    write(out, &Annotation::Done)
}

/// The request line on stdin.
pub fn request() -> Result<Request<Value>, String> {
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| format!("reading the request: {e}"))?;
    let request: Request<Value> =
        serde_json::from_str(&line).map_err(|e| format!("the request is not valid: {e}"))?;
    if request.protocol != PROTOCOL_VERSION {
        return Err(format!("protocol {} is not supported", request.protocol));
    }
    Ok(request)
}

/// The password from the variable `password_env`, which the source's `env` list must name. Both
/// the password and `user` go into a command line, so neither may hold a line break.
pub fn password(user: &str, password_env: &str) -> Result<String, String> {
    let password = std::env::var(password_env).map_err(|_| {
        format!("the password variable {password_env} is not set; name it in the source's env list")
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

/// Writes one line; a failed write ends the plugin, since the host has given up on the run.
pub fn write(out: &mut impl Write, value: &impl Serialize) -> Result<(), String> {
    let line = serde_json::to_string(value).expect("records serialize");
    writeln!(out, "{line}")
        .and_then(|()| out.flush())
        .map_err(|e| format!("writing to stdout: {e}"))
}

pub fn log(out: &mut impl Write, level: &str, msg: &str) -> Result<(), String> {
    write(
        out,
        &Record::<Value>::Log {
            level: level.to_string(),
            msg: msg.to_string(),
        },
    )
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
