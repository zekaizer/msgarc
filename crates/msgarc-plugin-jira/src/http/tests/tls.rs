//! A TLS server on a loopback port, so that a test meets the errors of rustls itself. Its
//! certificate is made when the test runs: the repository holds no key.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::thread::JoinHandle;

use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

const ECDSA_WITH_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
const EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const PRIME256V1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];
const SUBJECT_ALT_NAME: &[u8] = &[0x55, 0x1d, 0x11];
const BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x13];

/// A self-signed X.509 v3 certificate of the IP address 127.0.0.1 with an ECDSA P-256 key, valid
/// from 2020 to 9999.
pub(super) struct Certificate {
    pub der: Vec<u8>,
    /// PKCS #8.
    key: Vec<u8>,
}

impl Certificate {
    /// `ca` marks the certificate as a CA, in a critical basic constraints extension.
    pub(super) fn new(ca: bool) -> Certificate {
        let rng = SystemRandom::new();
        let key = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
        let pair =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, key.as_ref(), &rng).unwrap();
        let algorithm = der(0x30, &der(0x06, ECDSA_WITH_SHA256));
        let attribute = [der(0x06, COMMON_NAME), der(0x0c, b"msgarc test")].concat();
        let name = der(0x30, &der(0x31, &der(0x30, &attribute)));
        let validity = [der(0x17, b"200101000000Z"), der(0x18, b"99991231235959Z")].concat();
        let curve = [der(0x06, EC_PUBLIC_KEY), der(0x06, PRIME256V1)].concat();
        let public = [&[0][..], pair.public_key().as_ref()].concat();
        let spki = [der(0x30, &curve), der(0x03, &public)].concat();
        // An iPAddress of the subject alternative name.
        let mut extensions = extension(
            SUBJECT_ALT_NAME,
            false,
            &der(0x30, &der(0x87, &[127, 0, 0, 1])),
        );
        if ca {
            extensions.extend(extension(
                BASIC_CONSTRAINTS,
                true,
                &der(0x30, &der(0x01, &[0xff])),
            ));
        }
        let tbs = der(
            0x30,
            &[
                der(0xa0, &der(0x02, &[2])),
                der(0x02, &[1]),
                algorithm.clone(),
                name.clone(),
                der(0x30, &validity),
                name,
                der(0x30, &spki),
                der(0xa3, &der(0x30, &extensions)),
            ]
            .concat(),
        );
        let signature = pair.sign(&rng, &tbs).unwrap();
        let signature = [&[0][..], signature.as_ref()].concat();
        Certificate {
            der: der(0x30, &[tbs, algorithm, der(0x03, &signature)].concat()),
            key: key.as_ref().to_vec(),
        }
    }

    /// The certificate as `ca_file` holds it.
    pub(super) fn pem(&self) -> String {
        const DIGITS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut text = String::new();
        for group in self.der.chunks(3) {
            let bits = group.iter().enumerate().fold(0u32, |bits, (at, byte)| {
                bits | (u32::from(*byte) << (16 - 8 * at))
            });
            for at in 0..4 {
                text.push(if at <= group.len() {
                    char::from(DIGITS[((bits >> (18 - 6 * at)) & 0x3f) as usize])
                } else {
                    '='
                });
            }
        }
        let lines: Vec<&str> = text
            .as_bytes()
            .chunks(64)
            .map(|line| std::str::from_utf8(line).unwrap())
            .collect();
        format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            lines.join("\n")
        )
    }
}

fn extension(oid: &[u8], critical: bool, value: &[u8]) -> Vec<u8> {
    let critical = if critical { der(0x01, &[0xff]) } else { vec![] };
    der(0x30, &[der(0x06, oid), critical, der(0x04, value)].concat())
}

/// One DER element: `tag`, the length of `content` and `content`.
fn der(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    if content.len() < 0x80 {
        out.push(content.len() as u8);
    } else {
        let length = content.len().to_be_bytes();
        let skip = length.iter().take_while(|byte| **byte == 0).count();
        out.push(0x80 | (length.len() - skip) as u8);
        out.extend_from_slice(&length[skip..]);
    }
    out.extend_from_slice(content);
    out
}

/// A server on a loopback port that shows `certificate`, reads one request, writes `answer`
/// through TLS, then `after` as it is onto the connection, and closes. A handshake that the
/// client refuses ends it.
pub(super) fn serve(
    certificate: &Certificate,
    answer: Vec<u8>,
    after: Vec<u8>,
) -> (SocketAddr, JoinHandle<()>) {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(certificate.der.clone())],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(certificate.key.clone())),
        )
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (tcp, _) = listener.accept().unwrap();
        let connection = rustls::ServerConnection::new(Arc::new(config)).unwrap();
        let mut tls = rustls::StreamOwned::new(connection, tcp);
        let mut head = vec![];
        let mut byte = [0];
        while !head.ends_with(b"\r\n\r\n") {
            match tls.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                _ => return,
            }
        }
        if tls.write_all(&answer).and_then(|()| tls.flush()).is_ok() {
            let _ = tls.sock.write_all(&after);
        }
    });
    (address, server)
}
