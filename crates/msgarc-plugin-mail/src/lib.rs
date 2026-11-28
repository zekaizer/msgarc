//! What the mail plugins `msgarc-plugin-imap` and `msgarc-plugin-pop3` share (ADR 0005): the
//! mapping of a mail to an item, the connection to the server, and the request and record lines of
//! protocol v1. `docs/design/plugins.md`, "Mail plugins", describes their configuration.

pub mod mail;

use std::io::{Read, Write};
use std::net::{IpAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use msgarc_protocol::{PROTOCOL_VERSION, Record, Request};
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
