//! Jira's REST API over HTTP: the `Source` of a real run. It speaks to `base_url` only.

use std::io::Read;
use std::time::Duration;

use msgarc_protocol::SecretError;

use crate::config::{BaseUrl, Config};
use crate::fetch::{Failure, Query, Source};
use crate::jira::{
    CommentPage, IssueId, Page, ServerInfo, http_date, parse_comments, parse_search,
    parse_server_info, shown,
};

/// A request, its body included, ends within this.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// One search page; ureq's own limit, 10 MiB, is below a page of 1,000 issues with changelogs.
const MAX_BODY: u64 = 128 << 20;
/// How much is read of an answer that is not Jira's: an error answer of Jira is far shorter.
const MAX_PAGE: u64 = 1 << 20;
const COMMENT_PAGE: u32 = 1000;
const FIELDS: &str = "summary,description,creator,created,updated,comment,security";
const SEARCH: &str = "/rest/api/2/search";

pub(crate) struct Http {
    agent: ureq::Agent,
    base: BaseUrl,
    auth: Auth,
    route: Route,
    max_body: u64,
}

/// How the requests travel, for the message of one that got no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Route {
    /// Whether `base_url` is an https address.
    tls: bool,
    via: Via,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Via {
    Direct,
    /// The proxy that the environment names, with an `http://` address.
    Proxy,
    /// That proxy with an `https://` address: the connection to it is TLS.
    TlsProxy,
}

impl Route {
    fn way(self) -> &'static str {
        match self.via {
            Via::Direct => ", without a proxy",
            Via::Proxy | Via::TlsProxy => ", through the proxy that the environment names",
        }
    }

    /// `proxy` is the one the agent takes from the environment; `NO_PROXY` may except the host.
    /// A SOCKS proxy on the way fails: ureq takes its address but, built without `socks-proxy`,
    /// connects past it.
    fn of(base: &BaseUrl, proxy: Option<&ureq::Proxy>) -> Result<Route, String> {
        use ureq::ProxyProtocol::{Socks4, Socks4A, Socks5, Socks5h};
        let uri = base
            .endpoint("")
            .parse::<ureq::http::Uri>()
            .map_err(|e| format!("base_url is not an address: {e}"))?;
        let proxy = proxy.filter(|proxy| !proxy.is_no_proxy(&uri));
        if proxy
            .is_some_and(|proxy| matches!(proxy.protocol(), Socks4 | Socks4A | Socks5 | Socks5h))
        {
            return Err(
                "the proxy that the environment names is a SOCKS proxy; this plugin speaks through http:// and https:// proxies only"
                    .to_string(),
            );
        }
        Ok(Route {
            tls: base.is_tls(),
            via: match proxy.map(ureq::Proxy::protocol) {
                None => Via::Direct,
                Some(ureq::ProxyProtocol::Https) => Via::TlsProxy,
                Some(_) => Via::Proxy,
            },
        })
    }
}

#[derive(Debug)]
pub(crate) enum Auth {
    Anonymous,
    Bearer { env: String, token: Secret },
}

/// A token; its `Debug` does not show it.
pub(crate) struct Secret(String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// What a status means besides itself.
#[derive(Debug, Default)]
pub(crate) struct Hints {
    retry_after: Option<Duration>,
    location: Option<String>,
    login_reason: Option<String>,
    content_type: Option<String>,
}

impl Hints {
    fn is_json(&self) -> bool {
        self.content_type
            .as_deref()
            .is_some_and(|kind| kind.to_ascii_lowercase().contains("json"))
    }
}

impl Http {
    /// The only place a token or a CA file is read. `secret` looks a variable up as
    /// `Secrets::var` does, and `proxy` is the one that the environment names.
    pub(crate) fn connect(
        config: &Config,
        secret: impl Fn(&str) -> Result<String, SecretError>,
        proxy: Option<ureq::Proxy>,
    ) -> Result<Http, String> {
        let auth = match &config.token_env {
            None => Auth::Anonymous,
            Some(name) => {
                // A message names the variable only once it is found: token_env may hold the
                // token itself.
                let looks_like_a_name = name.starts_with(|c: char| !c.is_ascii_digit())
                    && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                let value = secret(name).map_err(|e| match e {
                    SecretError::NotSet(_) if looks_like_a_name => "the variable that token_env names is set neither in the request's secrets nor in the environment: start the daemon with it set, and list it in the source's secrets".to_string(),
                    SecretError::NotSet(_) => "the variable that token_env names is set neither in the request's secrets nor in the environment, and its name does not look like one of letters, digits and _: token_env holds the name of the variable, not the token".to_string(),
                    SecretError::NotUnicode(_) => format!("the token variable {e}"),
                })?;
                let token = value.trim();
                if token.is_empty() {
                    return Err(format!("the token variable {name} is empty"));
                }
                if let Some((first, _)) = token.split_once(char::is_whitespace) {
                    return Err(if first.eq_ignore_ascii_case("bearer") {
                        format!(
                            "the token in {name} starts with the word Bearer; give the token alone"
                        )
                    } else {
                        format!("the token in {name} holds whitespace; a token is one word")
                    });
                }
                if !token.bytes().all(|b| b.is_ascii_graphic()) {
                    return Err(format!(
                        "the token in {name} holds a character a header cannot carry"
                    ));
                }
                Auth::Bearer {
                    env: name.clone(),
                    token: Secret(token.to_string()),
                }
            }
        };
        let mut tls = ureq::tls::TlsConfig::builder();
        if let Some(path) = &config.ca_file {
            let pem = std::fs::read(path).map_err(|e| {
                // Which folder that is depends on the source: its state folder, the data folder
                // with an explicit `state_dir`, the home of the remote user over SSH.
                let relative = if path.is_relative() {
                    "; a relative path is read from the folder the plugin runs in: give an absolute path"
                } else {
                    ""
                };
                format!("reading ca_file {}: {e}{relative}", path.display())
            })?;
            // An editor on Windows may write a UTF-8 byte order mark before the first line.
            let pem = pem.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&pem);
            let certificates: Vec<_> = ureq::tls::parse_pem(pem)
                .filter_map(|item| match item {
                    Ok(ureq::tls::PemItem::Certificate(certificate)) => Some(certificate),
                    _ => None,
                })
                .collect();
            if certificates.is_empty() {
                return Err(format!(
                    "ca_file {} holds no certificate; it must be PEM, with a -----BEGIN CERTIFICATE----- line",
                    path.display()
                ));
            }
            // Replaces the public roots: ureq cannot add to them.
            tls = tls.root_certs(ureq::tls::RootCerts::Specific(std::sync::Arc::new(
                certificates,
            )));
        }
        // A loopback server is reached directly, whatever proxy the environment names.
        let proxy = proxy.filter(|_| !config.base_url.is_loopback());
        let route = Route::of(&config.base_url, proxy.as_ref())?;
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            // ureq drops the token on a redirect; the run would go on anonymously.
            .max_redirects(0)
            .proxy(proxy)
            .tls_config(tls.build())
            .timeout_global(Some(REQUEST_TIMEOUT))
            .user_agent(format!("msgarc-plugin-jira/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        Ok(Http {
            agent,
            base: config.base_url.clone(),
            auth,
            route,
            max_body: MAX_BODY,
        })
    }

    /// The token, for the one place that keeps it out of what the plugin writes.
    pub(crate) fn token(&self) -> Option<String> {
        match &self.auth {
            Auth::Anonymous => None,
            Auth::Bearer { token, .. } => Some(token.0.clone()),
        }
    }

    /// The body of a 2xx answer to `GET path`, and its `Date` header.
    fn get(
        &self,
        path: &str,
        query: &[(&str, String)],
        issues: Option<u32>,
    ) -> Result<(String, Option<String>), Failure> {
        let answer = self.send(path, query, issues)?;
        answer.judge(&self.auth)?;
        Ok((answer.body, answer.date))
    }

    /// `issues` is how many issues a search asks for at most, None for another request.
    fn send(
        &self,
        path: &str,
        query: &[(&str, String)],
        issues: Option<u32>,
    ) -> Result<Answer, Failure> {
        let what = format!("GET {path}");
        let mut request = self
            .agent
            .get(self.base.endpoint(path))
            .header("Accept", "application/json");
        for (name, value) in query {
            request = request.query(*name, value);
        }
        if let Auth::Bearer { token, .. } = &self.auth {
            request = request.header("Authorization", &format!("Bearer {}", token.0));
        }
        let mut response = request
            .call()
            .map_err(|e| failed(e, &what, self.route, issues))?;
        let status = response.status().as_u16();
        let hints = hints(response.headers(), jiff::Timestamp::now());
        let date = response
            .headers()
            .get("date")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        // Only Jira's answer is read whole and as it is. Any other answer may be the page of a
        // gateway or a login, of any length and in another encoding: its status and its content
        // type decide, and a message shows no more than its start.
        let jiras = (200..300).contains(&status) && hints.is_json();
        let mut bytes = vec![];
        let read = response
            .body_mut()
            .with_config()
            .limit(self.max_body)
            .reader()
            .take(if jiras { u64::MAX } else { MAX_PAGE })
            .read_to_end(&mut bytes);
        if let Err(e) = read {
            let e = ureq::Error::from(e);
            match e {
                // A search of several issues can ask for fewer. A search of one cannot, and no
                // cursor passes that issue.
                ureq::Error::BodyExceedsLimit(limit) => {
                    let mib = limit >> 20;
                    return Err(match issues {
                        Some(1) => Failure::Fatal(format!(
                            "{what}: the answer for one issue is larger than {mib} MiB; the source cannot pass that issue until jql excludes it, and a changed jql starts the source from the beginning"
                        )),
                        Some(_) => {
                            Failure::Fewer(format!("{what}: the answer is larger than {mib} MiB"))
                        }
                        None => {
                            Failure::Fatal(format!("{what}: the answer is larger than {mib} MiB"))
                        }
                    });
                }
                // The status and the headers arrived: they decide, with the part of the body
                // that was read. Only Jira's answer is nothing without its body.
                _ if !jiras => {}
                // rustls gives each of its faults as InvalidData. The handshake was over when the
                // status arrived, so a fault now is one of the connection, as a reset is, and not
                // a certificate or a peer that speaks no TLS.
                ureq::Error::Io(ref io) if io.kind() == std::io::ErrorKind::InvalidData => {
                    return Err(Failure::Transient(format!(
                        "{what}: {}",
                        shown(&e.to_string())
                    )));
                }
                e => return Err(failed(e, &what, self.route, issues)),
            }
        }
        let body = if jiras {
            // serde_json refuses a UTF-8 byte order mark, which a gateway may write before the
            // JSON it passes on.
            if bytes.starts_with(b"\xef\xbb\xbf") {
                bytes.drain(..3);
            }
            String::from_utf8(bytes)
                .map_err(|_| Failure::Fatal(format!("{what}: the answer is not UTF-8")))?
        } else {
            String::from_utf8_lossy(&bytes).into_owned()
        };
        Ok(Answer {
            what,
            status,
            hints,
            body,
            date,
        })
    }
}

struct Answer {
    what: String,
    status: u16,
    hints: Hints,
    body: String,
    date: Option<String>,
}

impl Answer {
    fn judge(&self, auth: &Auth) -> Result<(), Failure> {
        judge(self.status, &self.hints, &self.body, auth, &self.what)
    }
}

impl Source for Http {
    fn server_info(&mut self) -> Result<ServerInfo, Failure> {
        let (body, date) = self.get("/rest/api/2/serverInfo", &[], None)?;
        parse_server_info(&body, date.as_deref()).map_err(Failure::Fatal)
    }

    fn search(&mut self, query: &Query) -> Result<Page, Failure> {
        let (body, _) = self.get(
            SEARCH,
            &[
                ("jql", query.text()),
                ("fields", FIELDS.to_string()),
                ("expand", "changelog".to_string()),
                ("maxResults", query.max_results.to_string()),
                ("startAt", query.start_at.to_string()),
            ],
            Some(query.max_results),
        )?;
        parse_search(&body).map_err(Failure::Fatal)
    }

    /// The search showed the issue, so a 404 or a 403 here means it was deleted, or hidden from
    /// this account, since.
    fn comments(&mut self, issue: IssueId, start_at: u32) -> Result<Option<CommentPage>, Failure> {
        let answer = self.send(
            &format!("/rest/api/2/issue/{}/comment", issue.0),
            &[
                ("startAt", start_at.to_string()),
                ("maxResults", COMMENT_PAGE.to_string()),
            ],
            None,
        )?;
        if matches!(answer.status, 403 | 404) {
            return Ok(None);
        }
        answer.judge(&self.auth)?;
        parse_comments(&answer.body)
            .map(Some)
            .map_err(Failure::Fatal)
    }
}

/// `transport` for a request that asked for `issues` issues, None for one that is no search. A
/// page of many issues with long changelogs may take longer than the timeout: a search of more
/// than one issue that timed out asks for fewer.
fn failed(error: ureq::Error, what: &str, route: Route, issues: Option<u32>) -> Failure {
    let late = matches!(error, ureq::Error::Timeout(_));
    match transport(error, what, route) {
        Failure::Transient(message) if late && issues.is_some_and(|issues| issues > 1) => {
            Failure::Fewer(message)
        }
        failure => failure,
    }
}

/// What `transport` tells the faults of the libraries by. ureq passes on the errors of rustls and
/// of the lookup of std as io errors and exports no type of rustls, so their text and the code of
/// the system are what there is to match. A test meets each as the library gives it.
mod probe {
    /// rustls, of a record that is no TLS. Test:
    /// `a_server_that_answers_tls_with_plain_http_is_asked_about_base_url`.
    pub(super) const NOT_TLS: &str = "InvalidContentType";
    /// rustls, of a certificate whose issuer no root names. Test:
    /// `a_certificate_that_rustls_refuses_gets_its_advice`.
    pub(super) const UNKNOWN_ISSUER: &str = "invalid peer certificate: UnknownIssuer";
    /// webpki through rustls, of a server's certificate marked as a CA. Test: the one above.
    pub(super) const CA_AS_SERVER: &str = "CaUsedAsEndEntity";
    /// std on Unix, of a lookup that failed. Test:
    /// `a_name_that_the_system_cannot_look_up_is_told_apart`.
    pub(super) const LOOKUP_FAILED: &str = "failed to lookup address information";
    /// The socket errors of a lookup that failed on Windows, WSAHOST_NOT_FOUND to WSANO_DATA,
    /// which std passes on as they are. Test: the one above, run on Windows.
    pub(super) const LOOKUP_FAILED_CODES: std::ops::RangeInclusive<i32> = 11001..=11004;
    /// ureq, before the status of the proxy's answer to `CONNECT`. Tests: those of a fake proxy
    /// in `tests/jira.rs`, such as
    /// `a_proxy_that_fails_is_tried_again_and_one_that_wants_credentials_is_named`.
    pub(super) const PROXY_ANSWERED: &str = "proxy server responded ";
}

/// A request that got no status, or an answer of Jira whose body broke: a lookup, a connection or
/// an answer that broke may pass, a certificate does not.
fn transport(error: ureq::Error, what: &str, route: Route) -> Failure {
    use std::io::ErrorKind;
    let text = match error {
        // The only timeout the agent sets, over a request and the whole of its answer; ureq
        // calls it `timeout: global`.
        ureq::Error::Timeout(_) => format!(
            "the answer did not arrive within {} s",
            REQUEST_TIMEOUT.as_secs()
        ),
        _ => shown(&error.to_string()),
    };
    // A lookup that gave no address, or one that failed: ureq passes on the io error of std. On
    // Unix it has a text and a kind that only std can name, on Windows the socket error of the
    // lookup, which no Unix has.
    let name_not_found = match error {
        ureq::Error::HostNotFound => true,
        ureq::Error::Io(ref io) => {
            text.contains(probe::LOOKUP_FAILED)
                || io
                    .raw_os_error()
                    .is_some_and(|code| probe::LOOKUP_FAILED_CODES.contains(&code))
        }
        _ => false,
    };
    match error {
        // What rustls says of a first record that is no TLS: a peer that speaks plain HTTP. The
        // first TLS of a request through an `https://` proxy is the proxy's own; the server
        // behind it speaks TLS too when `base_url` is an https address, and ureq gives the fault
        // of either handshake as the same error.
        ureq::Error::Io(ref io)
            if (route.tls || route.via == Via::TlsProxy)
                && io.kind() == ErrorKind::InvalidData
                && text.contains(probe::NOT_TLS) =>
        {
            let who = match (route.via, route.tls) {
                (Via::TlsProxy, true) => {
                    "the proxy or the server behind it did not answer with TLS: is the proxy's address or base_url an http address?"
                }
                (Via::TlsProxy, false) => {
                    "the proxy did not answer with TLS: is the proxy's address an http address?"
                }
                (Via::Proxy, _) => {
                    "the peer behind the proxy that the environment names did not answer with TLS"
                }
                (Via::Direct, _) => {
                    "the server did not answer with TLS: is base_url an http address?"
                }
            };
            Failure::Fatal(format!("{what}: {text}; {who}"))
        }
        // rustls reports a certificate it does not trust as InvalidData.
        ureq::Error::Io(ref io) if io.kind() == ErrorKind::InvalidData => {
            let advice = if text.contains(probe::UNKNOWN_ISSUER) {
                "; set ca_file to the PEM certificate of the CA that signed the server's certificate, with the intermediate certificates if the server does not send them"
            } else if text.contains(probe::CA_AS_SERVER) {
                "; the server's certificate is marked as a CA, and rustls refuses such a certificate as a server certificate"
            } else {
                ""
            };
            // ureq does not say whose certificate it was either.
            let whose = if !advice.is_empty() && route.via == Via::TlsProxy {
                "; the certificate may be the proxy's: the CA that signed the proxy's certificate goes in the same ca_file"
            } else {
                ""
            };
            Failure::Fatal(format!("{what}: {text}{advice}{whose}"))
        }
        // No connection was made: a dead proxy and a dead Jira fail alike, so the message says
        // which way the request went.
        _ if name_not_found => {
            let whose = match route.via {
                Via::Direct => "",
                Via::Proxy | Via::TlsProxy => "; the name that was not found may be the proxy's",
            };
            Failure::Transient(format!("{what}: {text}{}{whose}", route.way()))
        }
        ureq::Error::ConnectionFailed => {
            Failure::Transient(format!("{what}: {text}{}", route.way()))
        }
        ureq::Error::Io(ref io)
            if matches!(
                io.kind(),
                ErrorKind::ConnectionRefused
                    | ErrorKind::HostUnreachable
                    | ErrorKind::NetworkUnreachable
            ) =>
        {
            Failure::Transient(format!("{what}: {text}{}", route.way()))
        }
        ureq::Error::Timeout(_)
        | ureq::Error::Io(_)
        | ureq::Error::Protocol(_)
        | ureq::Error::BodyStalled => Failure::Transient(format!("{what}: {text}")),
        ureq::Error::ConnectProxyFailed(ref reason) => {
            // ureq gives the proxy's answer to `CONNECT` as this text only.
            let status = reason
                .strip_prefix(probe::PROXY_ANSWERED)
                .and_then(|answer| answer.split('/').next()?.parse::<u16>().ok());
            const PROXY: &str = "the proxy that the environment names";
            match status {
                Some(status @ 502..=504) => {
                    Failure::Transient(format!("{what}: {PROXY} answered {status} to CONNECT"))
                }
                Some(407) => Failure::Fatal(format!(
                    "{what}: {PROXY} wants credentials (407); they go in the proxy's address in the environment, as http://user:password@host:port"
                )),
                Some(status) => Failure::Fatal(format!(
                    "{what}: {PROXY} refused the connection to the host of base_url ({status})"
                )),
                // No answer to `CONNECT`: the proxy closed the connection, as a server may.
                None => Failure::Transient(format!("{what}: {text}{}", route.way())),
            }
        }
        _ => Failure::Fatal(format!("{what}: {text}")),
    }
}

/// Pure: what a status means. A message names the path, never the query, the token or the body
/// of a 2xx.
pub(crate) fn judge(
    status: u16,
    hints: &Hints,
    body: &str,
    auth: &Auth,
    path: &str,
) -> Result<(), Failure> {
    let fatal = |message: String| Err(Failure::Fatal(format!("{path}: {message}")));
    match status {
        200..=299 if hints.is_json() => Ok(()),
        200..=299 => fatal(format!(
            "the answer is not Jira's JSON (content-type {}); base_url may lead to a login page or a proxy",
            shown(hints.content_type.as_deref().unwrap_or("none"))
        )),
        300..=399 => {
            let target = hints.location.as_deref().unwrap_or("nowhere");
            let target = shown(target.split(['?', '#']).next().unwrap_or_default());
            fatal(format!(
                "the server redirects to {target}; set base_url to the final address (a redirect would drop the token, so the plugin does not follow it)"
            ))
        }
        401 => match auth {
            Auth::Bearer { env, .. } => {
                fatal(format!("401: the server refused the token in {env}"))
            }
            Auth::Anonymous => fatal("401: the server wants a token; set token_env".to_string()),
        },
        403 => fatal(format!(
            "403: no permission, or the server demands a login{}{}",
            hints
                .login_reason
                .as_deref()
                .map(|reason| format!(" ({})", shown(reason)))
                .unwrap_or_default(),
            jira_message(body)
        )),
        404 => fatal(format!(
            "404: base_url may lack Jira's context path, such as https://host/jira{}",
            jira_message(body)
        )),
        400 => fatal(format!("400{}", jira_message(body))),
        414 | 431 => fatal(format!(
            "{status}: the request is longer than the server accepts; jql is the part of it that grows"
        )),
        429 => Err(Failure::Throttled(hints.retry_after)),
        503 if hints.retry_after.is_some() => Err(Failure::Throttled(hints.retry_after)),
        // The request did not arrive in time: RFC 9110 lets the client send it again.
        408 | 500..=599 => Err(Failure::Transient(format!(
            "{path}: the server answered {status}"
        ))),
        _ => fatal(format!("unexpected status {status}")),
    }
}

/// `: ` and the messages of a Jira error answer, or nothing when the body is not one.
fn jira_message(body: &str) -> String {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Errors {
        #[serde(default)]
        error_messages: Vec<String>,
        #[serde(default)]
        errors: std::collections::BTreeMap<String, String>,
    }
    let Ok(errors) = serde_json::from_str::<Errors>(body) else {
        return String::new();
    };
    let messages: Vec<String> = errors
        .error_messages
        .into_iter()
        .chain(
            errors
                .errors
                .into_iter()
                .map(|(field, message)| format!("{field}: {message}")),
        )
        .collect();
    if messages.is_empty() {
        return String::new();
    }
    format!(": {}", shown(&messages.join("; ")))
}

/// `now` is the local clock, which counts a dated `Retry-After` when the answer has no `Date`.
fn hints(headers: &ureq::http::HeaderMap, now: jiff::Timestamp) -> Hints {
    let text = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.trim().to_string())
    };
    // The server's own clock, when it gives one, so that a skewed local clock does not count.
    let answered = text("date")
        .and_then(|date| http_date(&date).ok())
        .unwrap_or(now);
    let retry_after = text("retry-after").and_then(|value| match value.parse::<u64>() {
        Ok(seconds) => Some(Duration::from_secs(seconds)),
        Err(_) => http_date(&value).ok().map(|at| {
            let seconds = at.as_second().saturating_sub(answered.as_second());
            Duration::from_secs(seconds.max(0) as u64)
        }),
    });
    Hints {
        retry_after,
        location: text("location"),
        login_reason: text("x-seraph-loginreason"),
        content_type: text("content-type"),
    }
}

#[cfg(test)]
mod tests {
    mod tls;

    use std::io::{BufRead, BufReader, Write};

    use serde_json::json;

    use super::*;

    fn bearer() -> Auth {
        Auth::Bearer {
            env: "JIRA_TOKEN".to_string(),
            token: Secret("t0ken-value".to_string()),
        }
    }

    fn fatal(result: Result<(), Failure>) -> String {
        match result {
            Err(Failure::Fatal(message)) => message,
            other => panic!("{other:?}"),
        }
    }

    const PATH: &str = "GET /rest/api/2/search";

    fn json_hints() -> Hints {
        Hints {
            content_type: Some("application/json;charset=UTF-8".to_string()),
            ..Hints::default()
        }
    }

    #[test]
    fn each_status_has_its_meaning() {
        assert_eq!(judge(200, &json_hints(), "{}", &bearer(), PATH), Ok(()));

        let html = Hints {
            content_type: Some("text/html".to_string()),
            ..Hints::default()
        };
        let error = fatal(judge(200, &html, "<html>log in</html>", &bearer(), PATH));
        assert!(
            error.contains("not Jira's JSON") && error.contains("text/html"),
            "{error}"
        );
        assert!(!error.contains("log in"), "{error}");
        assert!(fatal(judge(200, &Hints::default(), "{}", &bearer(), PATH)).contains("JSON"));

        let moved = Hints {
            location: Some("https://sso.example.com/login?next=%2Fjira&ticket=x".to_string()),
            ..Hints::default()
        };
        let error = fatal(judge(302, &moved, "", &bearer(), PATH));
        assert!(error.contains("https://sso.example.com/login"), "{error}");
        assert!(!error.contains("ticket"), "{error}");
        assert!(error.contains("base_url"), "{error}");

        let error = fatal(judge(401, &json_hints(), "{}", &bearer(), PATH));
        assert!(
            error.contains("401") && error.contains("JIRA_TOKEN"),
            "{error}"
        );
        assert!(!error.contains("t0ken-value"), "{error}");
        let error = fatal(judge(401, &json_hints(), "{}", &Auth::Anonymous, PATH));
        assert!(error.contains("token_env"), "{error}");

        let denied = Hints {
            login_reason: Some("AUTHENTICATION_DENIED".to_string()),
            ..json_hints()
        };
        let error = fatal(judge(403, &denied, "{}", &bearer(), PATH));
        assert!(
            error.contains("403") && error.contains("AUTHENTICATION_DENIED"),
            "{error}"
        );

        let error = fatal(judge(404, &json_hints(), "", &bearer(), PATH));
        assert!(error.contains("context path"), "{error}");

        let jql = json!({"errorMessages": ["The value 'NOPE' does not exist for the field 'project'."], "errors": {}});
        let error = fatal(judge(400, &json_hints(), &jql.to_string(), &bearer(), PATH));
        assert!(error.contains("The value 'NOPE' does not exist"), "{error}");

        let wait = |seconds: Option<u64>| Hints {
            retry_after: seconds.map(Duration::from_secs),
            ..Hints::default()
        };
        assert_eq!(
            judge(429, &wait(Some(120)), "", &bearer(), PATH),
            Err(Failure::Throttled(Some(Duration::from_secs(120))))
        );
        assert_eq!(
            judge(429, &wait(None), "", &bearer(), PATH),
            Err(Failure::Throttled(None))
        );
        assert_eq!(
            judge(503, &wait(Some(0)), "", &bearer(), PATH),
            Err(Failure::Throttled(Some(Duration::ZERO)))
        );
        for status in [408, 500, 502, 503, 504] {
            assert_eq!(
                judge(status, &wait(None), "", &bearer(), PATH),
                Err(Failure::Transient(format!(
                    "{PATH}: the server answered {status}"
                ))),
                "{status}"
            );
        }
        for status in [414, 431] {
            assert_eq!(
                fatal(judge(status, &Hints::default(), "", &bearer(), PATH)),
                format!(
                    "{PATH}: {status}: the request is longer than the server accepts; jql is the part of it that grows"
                )
            );
        }
        assert!(fatal(judge(418, &Hints::default(), "", &bearer(), PATH)).contains("418"));
    }

    #[test]
    fn a_long_text_of_the_server_is_cut_in_the_message() {
        let huge = "K".repeat(5_000_000);
        let short = |result: Result<(), Failure>| {
            let message = fatal(result);
            assert!(message.len() < 800, "{} bytes", message.len());
            assert!(message.contains(&"K".repeat(200)) && !message.contains(&"K".repeat(301)));
        };
        let html = Hints {
            content_type: Some(huge.clone()),
            ..Hints::default()
        };
        short(judge(200, &html, "", &bearer(), PATH));
        let moved = Hints {
            location: Some(huge.clone()),
            ..Hints::default()
        };
        short(judge(302, &moved, "", &bearer(), PATH));
        let denied = Hints {
            login_reason: Some(huge.clone()),
            ..json_hints()
        };
        short(judge(403, &denied, "{}", &bearer(), PATH));
        let errors = json!({"errorMessages": [huge]}).to_string();
        for status in [400, 403, 404] {
            short(judge(status, &json_hints(), &errors, &bearer(), PATH));
        }
    }

    #[test]
    fn retry_after_is_seconds_or_an_http_date() {
        let now: jiff::Timestamp = "2026-12-01T03:00:00Z".parse().unwrap();
        let parse = |pairs: &[(&'static str, &str)]| {
            let mut headers = ureq::http::HeaderMap::new();
            for (name, value) in pairs {
                headers.insert(*name, value.parse().unwrap());
            }
            hints(&headers, now).retry_after
        };
        let seconds = |n: u64| Some(Duration::from_secs(n));
        assert_eq!(parse(&[("retry-after", "120")]), seconds(120));
        assert_eq!(parse(&[("retry-after", " 0 ")]), seconds(0));
        for date in [
            "Tue, 01 Dec 2026 03:02:00 GMT",
            "Tuesday, 01-Dec-26 03:02:00 GMT",
            "Tue Dec  1 03:02:00 2026",
        ] {
            assert_eq!(parse(&[("retry-after", date)]), seconds(120), "{date}");
            let answered = ("date", "Tue, 01 Dec 2026 03:01:00 GMT");
            assert_eq!(
                parse(&[("retry-after", date), answered]),
                seconds(60),
                "{date}: counted from the answer's Date"
            );
        }
        assert_eq!(
            parse(&[("retry-after", "Tue, 01 Dec 2026 02:00:00 GMT")]),
            seconds(0),
            "a date gone by"
        );
        assert_eq!(parse(&[("retry-after", "soon")]), None);
        let mut headers = ureq::http::HeaderMap::new();
        headers.insert("location", "https://jira.example.com/x".parse().unwrap());
        headers.insert("x-seraph-loginreason", "OUT".parse().unwrap());
        headers.insert("content-type", "application/json".parse().unwrap());
        let found = hints(&headers, now);
        assert_eq!(found.retry_after, None);
        assert_eq!(
            found.location.as_deref(),
            Some("https://jira.example.com/x")
        );
        assert_eq!(found.login_reason.as_deref(), Some("OUT"));
        assert_eq!(found.content_type.as_deref(), Some("application/json"));
    }

    fn config(extra: serde_json::Value) -> Config {
        let mut value = json!({"base_url": "https://jira.example.com", "jql": "project = DEMO"});
        for (key, field) in extra.as_object().unwrap() {
            value[key] = field.clone();
        }
        Config::parse(value).unwrap()
    }

    fn connect(extra: serde_json::Value, token: Option<&str>) -> Result<Http, String> {
        let token = token.map(str::to_string);
        let secret = move |name: &str| {
            (name == "JIRA_TOKEN")
                .then(|| token.clone())
                .flatten()
                .ok_or(SecretError::NotSet(name.to_string()))
        };
        Http::connect(&config(extra), secret, None)
    }

    #[test]
    fn the_token_comes_from_its_variable_and_never_shows() {
        let http = connect(json!({"token_env": "JIRA_TOKEN"}), Some(" t0ken-value\n")).unwrap();
        assert!(matches!(&http.auth, Auth::Bearer { token, .. } if token.0 == "t0ken-value"));
        assert!(!format!("{:?}", http.auth).contains("t0ken-value"));
        let error = connect(json!({"token_env": "JIRA_TOKEN"}), None)
            .err()
            .unwrap();
        assert!(
            error.contains("token_env") && error.contains("secrets"),
            "{error}"
        );
        for bad in ["", "  ", "a\nb", "a\rb", "a\0b", "a b", "tokén", "a\u{7f}"] {
            let error = connect(json!({"token_env": "JIRA_TOKEN"}), Some(bad))
                .err()
                .unwrap();
            assert!(error.contains("JIRA_TOKEN"), "{bad:?}: {error}");
            assert!(bad.trim().is_empty() || !error.contains(bad), "{error}");
        }
        assert!(matches!(
            connect(json!({}), Some("unused")).unwrap().auth,
            Auth::Anonymous
        ));
    }

    #[test]
    fn a_token_that_cannot_be_sent_says_what_is_wrong_with_it() {
        let refused = |token: Option<&str>| {
            let error = connect(json!({"token_env": "JIRA_TOKEN"}), token)
                .err()
                .unwrap_or_else(|| panic!("{token:?} is accepted"));
            assert!(!error.contains("t0ken"), "{error}");
            error
        };
        assert_eq!(
            refused(None),
            "the variable that token_env names is set neither in the request's secrets nor in the environment: start the daemon with it set, and list it in the source's secrets"
        );
        for token in [
            "Bearer t0ken-value",
            "bearer t0ken-value",
            " BEARER\tt0ken-value\n",
        ] {
            assert_eq!(
                refused(Some(token)),
                "the token in JIRA_TOKEN starts with the word Bearer; give the token alone",
                "{token:?}"
            );
        }
        for token in [
            "t0ken value",
            "t0ken\tvalue",
            "t0ken\nvalue",
            "Bearert0ken value",
        ] {
            assert_eq!(
                refused(Some(token)),
                "the token in JIRA_TOKEN holds whitespace; a token is one word",
                "{token:?}"
            );
        }
        for token in ["t0kén", "t0ken\u{7f}", "t0ken\0value"] {
            assert_eq!(
                refused(Some(token)),
                "the token in JIRA_TOKEN holds a character a header cannot carry",
                "{token:?}"
            );
        }
        for token in ["", "  "] {
            assert_eq!(
                refused(Some(token)),
                "the token variable JIRA_TOKEN is empty"
            );
        }
        // A variable that is set to a value that is no UTF-8 is not one that is missing.
        let not_unicode = Http::connect(
            &config(json!({"token_env": "JIRA_TOKEN"})),
            |name| Err(SecretError::NotUnicode(name.to_string())),
            None,
        );
        assert_eq!(
            not_unicode.err().unwrap(),
            "the token variable JIRA_TOKEN is set in the environment, but its value is not UTF-8"
        );
    }

    #[test]
    fn a_token_written_in_token_env_is_in_no_message() {
        let missing = |token_env: &str| {
            Http::connect(
                &config(json!({"token_env": token_env})),
                |name| Err(SecretError::NotSet(name.to_string())),
                None,
            )
            .err()
            .unwrap()
        };
        // Made-up tokens in the form of a personal access token of Jira: 44 characters of base64,
        // one without + and / and so in the form of a variable name.
        // Each is written in two pieces, which secret scanners do not take for a token.
        for token in [
            concat!("NzE3OTk0NDcx", "MjM2OkZha2VUb2tlbkZvclRlc3RzQUJD"),
            concat!("MTIzNDU2Nzg5", "MDEyOkZha2U+VG9rZW4/Rm9yVGVzdHNY"),
        ] {
            let error = missing(token);
            assert!(!error.contains(&token[..6]), "{error}");
        }
        assert_eq!(
            missing(concat!("NzE3OTk0NDcx", "MjM2OkZha2VUb2tlbkZvclRlc3RzQUJD")),
            missing("JIRA_TOKEN")
        );
        for token_env in [
            concat!("MTIzNDU2Nzg5", "MDEyOkZha2U+VG9rZW4/Rm9yVGVzdHNY"),
            "9TOKEN",
            "JIRA-TOKEN",
        ] {
            assert_eq!(
                missing(token_env),
                "the variable that token_env names is set neither in the request's secrets nor in the environment, and its name does not look like one of letters, digits and _: token_env holds the name of the variable, not the token",
                "{token_env}"
            );
        }
    }

    #[test]
    fn ca_file_must_hold_a_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let certificate = dir.path().join("root.crt");
        // A PEM block of made-up bytes: parsing checks the armor, the handshake checks the rest.
        std::fs::write(
            &certificate,
            "-----BEGIN CERTIFICATE-----\nAAECAwQFBgcICQoLDA0ODw==\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        assert!(connect(json!({"ca_file": certificate}), None).is_ok());

        // What an editor on Windows writes before the first line.
        let marked = dir.path().join("marked.crt");
        let pem = std::fs::read_to_string(&certificate).unwrap();
        std::fs::write(&marked, format!("\u{feff}{pem}")).unwrap();
        assert!(connect(json!({"ca_file": marked}), None).is_ok());

        let empty = dir.path().join("empty.crt");
        std::fs::write(&empty, "no certificate here\n").unwrap();
        let error = connect(json!({"ca_file": empty}), None).err().unwrap();
        assert!(
            error.ends_with(
                "empty.crt holds no certificate; it must be PEM, with a -----BEGIN CERTIFICATE----- line"
            ),
            "{error}"
        );

        let missing = dir.path().join("missing.crt");
        let error = connect(json!({"ca_file": missing}), None).err().unwrap();
        assert!(error.contains("missing.crt"), "{error}");
        assert!(!error.contains("relative"), "{error}");

        let error = connect(json!({"ca_file": "certs/missing-ca.crt"}), None)
            .err()
            .unwrap();
        assert!(
            error.starts_with("reading ca_file certs/missing-ca.crt: ")
                && error.ends_with(
                    "; a relative path is read from the folder the plugin runs in: give an absolute path"
                ),
            "{error}"
        );
    }

    fn search_of(config: &Config, max_results: u32) -> Query<'_> {
        Query {
            jql: &config.jql,
            from: None,
            until: crate::jira::Ms(1),
            start_at: 0,
            max_results,
        }
    }

    /// A server on a loopback port that reads one request, writes `raw` and closes. What `ask`
    /// got from it through a client that takes bodies up to `max_body`.
    fn answered_with<T>(
        raw: Vec<u8>,
        max_body: u64,
        ask: impl FnOnce(&mut Http, &Config) -> T,
    ) -> T {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 2 {
                line.clear();
            }
            // The client may close before it has read the whole of a long page.
            let _ = reader.into_inner().write_all(&raw);
        });
        let config = config(json!({"base_url": format!("http://{address}")}));
        let mut http = Http::connect(
            &config,
            |name| Err(SecretError::NotSet(name.to_string())),
            None,
        )
        .unwrap();
        http.max_body = max_body;
        let result = ask(&mut http, &config);
        server.join().unwrap();
        result
    }

    fn search_answered_with(raw: Vec<u8>, max_body: u64) -> Result<Page, Failure> {
        answered_with(raw, max_body, |http, config| {
            http.search(&search_of(config, 100))
        })
    }

    fn json_answer(head: &str, body: &[u8]) -> Vec<u8> {
        let mut raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n{head}\r\n"
        )
        .into_bytes();
        raw.extend_from_slice(body);
        raw
    }

    #[test]
    fn an_answer_over_the_limit_says_what_its_request_can_do() {
        const LIMIT: u64 = 1 << 20;
        let over = || {
            let body = format!(
                "{{\"total\":0,\"issues\":[],\"pad\":\"{}\"}}",
                "x".repeat(LIMIT as usize)
            );
            json_answer(
                &format!("Content-Length: {}\r\n", body.len()),
                body.as_bytes(),
            )
        };
        let fatal = |failure: Option<Failure>| match failure {
            Some(Failure::Fatal(message)) => message,
            other => panic!("{other:?}"),
        };
        let search = |issues: u32| {
            answered_with(over(), LIMIT, |http, config| {
                http.search(&search_of(config, issues))
            })
            .err()
        };
        for issues in [2, 100, 1000] {
            assert_eq!(
                search(issues),
                Some(Failure::Fewer(
                    "GET /rest/api/2/search: the answer is larger than 1 MiB".to_string()
                ))
            );
        }
        assert_eq!(
            fatal(search(1)),
            "GET /rest/api/2/search: the answer for one issue is larger than 1 MiB; the source cannot pass that issue until jql excludes it, and a changed jql starts the source from the beginning"
        );
        assert_eq!(
            fatal(answered_with(over(), LIMIT, |http, _| http.server_info()).err()),
            "GET /rest/api/2/serverInfo: the answer is larger than 1 MiB"
        );
        assert_eq!(
            fatal(answered_with(over(), LIMIT, |http, _| http.comments(IssueId(7), 0)).err()),
            "GET /rest/api/2/issue/7/comment: the answer is larger than 1 MiB"
        );
    }

    #[test]
    fn a_page_over_the_limit_that_is_not_jiras_answer_is_judged_by_its_status() {
        const LIMIT: u64 = 1 << 20;
        let page = |status: &str, kind: &str| {
            let body = "x".repeat(2 * LIMIT as usize);
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        };
        let search_of_one = |raw: Vec<u8>| {
            answered_with(raw, LIMIT, |http, config| {
                http.search(&search_of(config, 1))
            })
            .err()
        };
        assert_eq!(
            search_of_one(page("503 Service Unavailable", "text/html")),
            Some(Failure::Transient(format!(
                "{PATH}: the server answered 503"
            )))
        );
        assert_eq!(
            search_of_one(page("404 Not Found", "application/json")),
            Some(Failure::Fatal(format!(
                "{PATH}: 404: base_url may lack Jira's context path, such as https://host/jira"
            )))
        );
        assert_eq!(
            search_of_one(page("200 OK", "text/html")),
            Some(Failure::Fatal(format!(
                "{PATH}: the answer is not Jira's JSON (content-type text/html); base_url may lead to a login page or a proxy"
            )))
        );
    }

    #[test]
    fn a_broken_answer_is_tried_again_and_a_body_that_is_not_utf8_is_not() {
        let whole = br#"{"total":0,"issues":[]}"#;
        let cut = "Transfer-Encoding: chunked\r\n";
        let chunked = json_answer(cut, b"40\r\n{\"total\":0,");
        let short = json_answer("Content-Length: 100\r\n", whole);
        let garbled = json_answer(cut, b"zz\r\n{\"total\":0,");
        for (why, raw) in [
            ("a cut chunk", chunked),
            ("a short body", short),
            ("a chunk size that is not one", garbled),
        ] {
            let result = search_answered_with(raw, MAX_BODY);
            assert!(
                matches!(result, Err(Failure::Transient(_))),
                "{why}: {result:?}"
            );
        }
        let latin1 = b"{\"total\":0,\"x\":\"\xe9\"}";
        let head = format!("Content-Length: {}\r\n", latin1.len());
        let result = search_answered_with(json_answer(&head, latin1), MAX_BODY);
        assert_eq!(
            result.err(),
            Some(Failure::Fatal(format!("{PATH}: the answer is not UTF-8")))
        );
        let ok = json_answer(&format!("Content-Length: {}\r\n", whole.len()), whole);
        assert!(search_answered_with(ok, MAX_BODY).is_ok());
    }

    #[test]
    fn a_byte_order_mark_before_jiras_json_is_passed_over() {
        let marked = b"\xef\xbb\xbf{\"total\":3,\"issues\":[]}";
        let head = format!("Content-Length: {}\r\n", marked.len());
        let page = search_answered_with(json_answer(&head, marked), MAX_BODY);
        assert_eq!(page.map(|page| page.total), Ok(3));
    }

    #[test]
    fn an_answer_that_is_not_2xx_keeps_the_meaning_of_its_status_when_its_body_breaks() {
        let cut = |status: &str, head: &str| {
            format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: 1000\r\nConnection: close\r\n{head}\r\n{{\"errorMe")
                .into_bytes()
        };
        let garbled = |status: &str, head: &str| {
            format!("HTTP/1.1 {status}\r\nContent-Type: text/html\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n{head}\r\nzz\r\n<html>")
                .into_bytes()
        };
        let search = |raw: Vec<u8>| search_answered_with(raw, MAX_BODY).err();
        let wait = Some(Failure::Throttled(Some(Duration::from_secs(30))));
        assert_eq!(
            search(cut("429 Too Many Requests", "Retry-After: 30\r\n")),
            wait
        );
        assert_eq!(
            search(garbled("429 Too Many Requests", "Retry-After: 30\r\n")),
            wait
        );
        assert_eq!(
            search(cut("503 Service Unavailable", "Retry-After: 30\r\n")),
            wait
        );
        for raw in [
            cut("503 Service Unavailable", ""),
            garbled("503 Service Unavailable", ""),
        ] {
            assert_eq!(
                search(raw),
                Some(Failure::Transient(format!(
                    "{PATH}: the server answered 503"
                )))
            );
        }
        assert_eq!(
            search(cut("401 Unauthorized", "")),
            Some(Failure::Fatal(format!(
                "{PATH}: 401: the server wants a token; set token_env"
            )))
        );
        assert_eq!(
            search(cut(
                "403 Forbidden",
                "X-Seraph-LoginReason: AUTHENTICATION_DENIED\r\n"
            )),
            Some(Failure::Fatal(format!(
                "{PATH}: 403: no permission, or the server demands a login (AUTHENTICATION_DENIED)"
            )))
        );
        // The issue is gone, whatever became of the body that said so.
        let comments = answered_with(cut("404 Not Found", ""), MAX_BODY, |http, _| {
            http.comments(IssueId(7), 0)
        });
        assert_eq!(comments, Ok(None));
    }

    #[test]
    fn a_2xx_page_that_is_not_json_is_named_a_login_page_when_its_body_breaks() {
        let page = |head: &str, body: &str| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n{head}\r\n{body}"
            )
            .into_bytes()
        };
        for (why, raw) in [
            (
                "a short body",
                page("Content-Length: 1000\r\n", "<html><bo"),
            ),
            (
                "a chunk size that is not one",
                page("Transfer-Encoding: chunked\r\n", "zz\r\n<html>"),
            ),
        ] {
            assert_eq!(
                search_answered_with(raw, MAX_BODY).err(),
                Some(Failure::Fatal(format!(
                    "{PATH}: the answer is not Jira's JSON (content-type text/html); base_url may lead to a login page or a proxy"
                ))),
                "{why}"
            );
        }
    }

    const DIRECT: Route = Route {
        tls: false,
        via: Via::Direct,
    };
    const THROUGH: Route = Route {
        tls: true,
        via: Via::Proxy,
    };

    #[test]
    fn a_connection_that_fails_says_whether_a_proxy_was_used() {
        use std::io::{Error, ErrorKind};
        let failures: [fn() -> ureq::Error; 4] = [
            || ureq::Error::Io(Error::from(ErrorKind::ConnectionRefused)),
            || ureq::Error::Io(Error::from(ErrorKind::HostUnreachable)),
            || ureq::Error::Io(Error::from(ErrorKind::NetworkUnreachable)),
            || ureq::Error::ConnectionFailed,
        ];
        for failure in failures {
            let shown = failure().to_string();
            for (via, says) in [
                (Via::Proxy, ", through the proxy that the environment names"),
                (
                    Via::TlsProxy,
                    ", through the proxy that the environment names",
                ),
                (Via::Direct, ", without a proxy"),
            ] {
                let route = Route { tls: true, via };
                let failure = transport(failure(), PATH, route);
                assert_eq!(
                    failure,
                    Failure::Transient(format!("{PATH}: {shown}{says}"))
                );
            }
        }
        // A connection that was made says nothing of the way.
        let failure = transport(
            ureq::Error::Io(Error::from(ErrorKind::ConnectionReset)),
            PATH,
            DIRECT,
        );
        assert!(
            matches!(&failure, Failure::Transient(m) if !m.contains("proxy")),
            "{failure:?}"
        );
    }

    #[test]
    fn a_name_that_is_not_found_says_whether_it_may_be_the_proxys() {
        // What ureq passes on when the lookup of the system fails: the error of std on Unix,
        // whose kind only std can name. `HostNotFound` is a lookup that gave no address.
        const NOT_FOUND: &str = "failed to lookup address information: Name or service not known";
        let failed = || ureq::Error::Io(std::io::Error::other(NOT_FOUND));
        let empty = || ureq::Error::HostNotFound;
        for (via, says) in [
            (Via::Direct, ", without a proxy"),
            (
                Via::Proxy,
                ", through the proxy that the environment names; the name that was not found may be the proxy's",
            ),
            (
                Via::TlsProxy,
                ", through the proxy that the environment names; the name that was not found may be the proxy's",
            ),
        ] {
            let route = Route { tls: true, via };
            assert_eq!(
                transport(failed(), PATH, route),
                Failure::Transient(format!("{PATH}: io: {NOT_FOUND}{says}"))
            );
            assert_eq!(
                transport(empty(), PATH, route),
                Failure::Transient(format!("{PATH}: host not found{says}"))
            );
            // What std passes on from the lookup of Windows: the socket error as it is, whose
            // text is the system's.
            for code in 11001..=11004 {
                let failed = || ureq::Error::Io(std::io::Error::from_raw_os_error(code));
                let shown = failed().to_string();
                assert_eq!(
                    transport(failed(), PATH, route),
                    Failure::Transient(format!("{PATH}: {shown}{says}")),
                    "{code}"
                );
            }
            for code in [11000, 11005] {
                let other = ureq::Error::Io(std::io::Error::from_raw_os_error(code));
                let shown = other.to_string();
                assert_eq!(
                    transport(other, PATH, route),
                    Failure::Transient(format!("{PATH}: {shown}")),
                    "{code}"
                );
            }
        }
    }

    #[test]
    fn a_name_that_the_system_cannot_look_up_is_told_apart() {
        // RFC 6761 reserves `invalid`: a resolver gives no address for a name under it. The dot at
        // the end keeps the search domains of the system off the name.
        let config = config(json!({"base_url": "https://msgarc-test.invalid."}));
        let mut http = Http::connect(
            &config,
            |name| Err(SecretError::NotSet(name.to_string())),
            None,
        )
        .unwrap();
        match http.server_info() {
            // Only a failed lookup names the way, and `HostNotFound` is no failure of the system.
            Err(Failure::Transient(message)) => assert!(
                message.ends_with(", without a proxy") && !message.contains("host not found"),
                "{message}"
            ),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_request_goes_through_the_proxy_of_the_environment_unless_no_proxy_names_the_host() {
        let base = |url: &str| config(json!({"base_url": url})).base_url;
        let proxy = ureq::Proxy::new("http://proxy.example.com:3128").unwrap();
        let excepted = ureq::Proxy::builder(ureq::ProxyProtocol::Http)
            .host("proxy.example.com")
            .port(3128)
            .no_proxy("jira.example.com")
            .build()
            .unwrap();
        let through = Route {
            tls: true,
            via: Via::Proxy,
        };
        let direct = Route {
            tls: true,
            via: Via::Direct,
        };
        let jira = base("https://jira.example.com/jira");
        assert_eq!(Route::of(&jira, Some(&proxy)), Ok(through));
        assert_eq!(Route::of(&jira, Some(&excepted)), Ok(direct));
        assert_eq!(Route::of(&jira, None), Ok(direct));
        assert_eq!(
            Route::of(&base("http://other.example.com"), Some(&excepted)),
            Ok(Route {
                tls: false,
                via: Via::Proxy
            })
        );
        let over_tls = ureq::Proxy::new("https://proxy.example.com:3129").unwrap();
        for (url, tls) in [
            ("https://jira.example.com/jira", true),
            ("http://jira.example.com", false),
        ] {
            let via = Via::TlsProxy;
            assert_eq!(
                Route::of(&base(url), Some(&over_tls)),
                Ok(Route { tls, via })
            );
        }
    }

    #[test]
    fn the_proxy_that_connect_is_given_is_the_way_except_to_a_loopback_server() {
        let via = |url: &str, proxy: &str| {
            Http::connect(
                &config(json!({"base_url": url})),
                |name| Err(SecretError::NotSet(name.to_string())),
                Some(ureq::Proxy::new(proxy).unwrap()),
            )
            .map(|http| http.route.via)
        };
        const JIRA: &str = "https://jira.example.com/jira";
        assert_eq!(via(JIRA, "http://proxy.example.com:3128"), Ok(Via::Proxy));
        assert_eq!(
            via(JIRA, "https://proxy.example.com:3129"),
            Ok(Via::TlsProxy)
        );
        assert_eq!(
            via(JIRA, "socks5://proxy.example.com:1080"),
            Err(
                "the proxy that the environment names is a SOCKS proxy; this plugin speaks through http:// and https:// proxies only"
                    .to_string()
            )
        );
        for loopback in [
            "http://127.0.0.1:8080",
            "http://localhost:8080/jira",
            "https://[::1]:8443",
        ] {
            for proxy in [
                "http://proxy.example.com:3128",
                "socks5://proxy.example.com:1080",
            ] {
                assert_eq!(via(loopback, proxy), Ok(Via::Direct), "{loopback} {proxy}");
            }
        }
    }

    #[test]
    fn no_proxy_excepts_a_host_by_its_name_its_end_or_its_start_and_by_nothing_else() {
        // What `docs/design/plugins.md` says of `NO_PROXY`, which ureq reads: an entry as ureq
        // takes it from the variable, and whether a request to the host goes past the proxy.
        let excepted = |entry: &str, host: &str| {
            let proxy = ureq::Proxy::builder(ureq::ProxyProtocol::Http)
                .host("proxy.example.com")
                .port(3128)
                .no_proxy(entry)
                .build()
                .unwrap();
            let base = config(json!({"base_url": format!("https://{host}/jira")})).base_url;
            Route::of(&base, Some(&proxy)).unwrap().via == Via::Direct
        };
        for (entry, host) in [
            ("jira.example.com", "jira.example.com"),
            (".example.com", "jira.example.com"),
            ("*.example.com", "jira.example.com"),
            ("10.1.*", "10.1.2.3"),
            ("*", "jira.example.com"),
            ("*", "10.1.2.3"),
        ] {
            assert!(excepted(entry, host), "{entry:?} excepts {host}");
        }
        for (entry, host) in [
            ("jira.example.com", "sub.jira.example.com"),
            ("jira.example.com", "jira.example.com.example.org"),
            (".example.com", "example.com"),
            ("*.example.com", "example.org"),
            ("10.1.*", "10.2.0.1"),
            ("10.0.0.0/8", "10.1.2.3"),
            ("jira.example.com:443", "jira.example.com"),
            // An entry after a comma and a space starts with the space.
            (" jira.example.com", "jira.example.com"),
        ] {
            assert!(!excepted(entry, host), "{entry:?} does not except {host}");
        }
    }

    #[test]
    fn a_socks_proxy_on_the_way_is_refused() {
        let jira = config(json!({"base_url": "https://jira.example.com/jira"})).base_url;
        for address in [
            "socks4://proxy.example.com:1080",
            "socks4a://proxy.example.com:1080",
            "socks5://proxy.example.com:1080",
            "socks5h://ada-example:s3cr3t@proxy.example.com:1080",
            "socks://proxy.example.com",
        ] {
            let proxy = ureq::Proxy::new(address).unwrap();
            assert_eq!(
                Route::of(&jira, Some(&proxy)),
                Err(
                    "the proxy that the environment names is a SOCKS proxy; this plugin speaks through http:// and https:// proxies only"
                        .to_string()
                ),
                "{address}"
            );
        }
        // A host that `NO_PROXY` names is reached without the proxy, whatever the proxy speaks.
        let excepted = ureq::Proxy::builder(ureq::ProxyProtocol::Socks5h)
            .host("proxy.example.com")
            .port(1080)
            .no_proxy("jira.example.com")
            .build()
            .unwrap();
        assert_eq!(
            Route::of(&jira, Some(&excepted)),
            Ok(Route {
                tls: true,
                via: Via::Direct
            })
        );
    }

    #[test]
    fn a_server_that_answers_tls_with_plain_http_is_asked_about_base_url() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        // Reads the one record of the client's hello whole, so that the close resets nothing.
        let server = std::thread::spawn(move || {
            use std::io::Read;
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = [0; 5];
            stream.read_exact(&mut head).unwrap();
            let mut hello = vec![0; usize::from(u16::from_be_bytes([head[3], head[4]]))];
            stream.read_exact(&mut hello).unwrap();
            stream
                .write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
                .unwrap();
        });
        let config = config(json!({"base_url": format!("https://{address}")}));
        let mut http = Http::connect(
            &config,
            |name| Err(SecretError::NotSet(name.to_string())),
            None,
        )
        .unwrap();
        let result = http.search(&search_of(&config, 100));
        server.join().unwrap();
        match result {
            Err(Failure::Fatal(message)) => assert!(
                message.ends_with(
                    "; the server did not answer with TLS: is base_url an http address?"
                ),
                "{message}"
            ),
            other => panic!("{other:?}"),
        }
        // The same fault of a server reached without TLS, were there one, says nothing of it.
        let garbled = || {
            ureq::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "received corrupt message of type InvalidContentType",
            ))
        };
        let failure = transport(garbled(), PATH, DIRECT);
        assert!(
            matches!(&failure, Failure::Fatal(m) if !m.contains("base_url")),
            "{failure:?}"
        );
        // Through a proxy, the one that did not answer with TLS may be the proxy's peer.
        let failure = transport(garbled(), PATH, THROUGH);
        assert!(
            matches!(
                &failure,
                Failure::Fatal(m) if !m.contains("base_url") && m.ends_with(
                    "; the peer behind the proxy that the environment names did not answer with TLS"
                )
            ),
            "{failure:?}"
        );
        // The first TLS of a request through an `https://` proxy is the proxy's own, and the
        // only one when `base_url` is an http address. With an https `base_url` the server
        // behind the proxy speaks TLS too, and ureq does not say whose record it was.
        let via = Via::TlsProxy;
        assert_eq!(
            transport(garbled(), PATH, Route { tls: false, via }),
            Failure::Fatal(format!(
                "{PATH}: io: received corrupt message of type InvalidContentType; the proxy did not answer with TLS: is the proxy's address an http address?"
            ))
        );
        assert_eq!(
            transport(garbled(), PATH, Route { tls: true, via }),
            Failure::Fatal(format!(
                "{PATH}: io: received corrupt message of type InvalidContentType; the proxy or the server behind it did not answer with TLS: is the proxy's address or base_url an http address?"
            ))
        );
    }

    /// A client of `base_url` `https://127.0.0.1:<port>` that trusts `ca_file`, which holds
    /// `trusted` when there is one, and the public roots when there is none.
    fn tls_client(
        address: std::net::SocketAddr,
        trusted: Option<&tls::Certificate>,
    ) -> (Http, Config) {
        let dir = tempfile::tempdir().unwrap();
        let mut extra = json!({"base_url": format!("https://{address}")});
        if let Some(trusted) = trusted {
            let ca_file = dir.path().join("server.crt");
            std::fs::write(&ca_file, trusted.pem()).unwrap();
            extra["ca_file"] = json!(ca_file);
        }
        let config = config(extra);
        let http = Http::connect(
            &config,
            |name| Err(SecretError::NotSet(name.to_string())),
            None,
        )
        .unwrap();
        (http, config)
    }

    #[test]
    fn a_tls_fault_in_the_body_of_an_answer_is_tried_again() {
        let certificate = tls::Certificate::new(false);
        // Far more than the client reads before the status, so that the fault comes in the body.
        let pad = "x".repeat(256 << 10);
        let body = format!("{{\"total\":0,\"issues\":[],\"pad\":\"{pad}\"}}");
        let head = format!("Content-Length: {}\r\n", body.len());
        let search = |sent: &str, after: Vec<u8>| {
            let answer = json_answer(&head, sent.as_bytes());
            let (address, server) = tls::serve(&certificate, answer, after);
            let (mut http, config) = tls_client(address, Some(&certificate));
            let result = http.search(&search_of(&config, 100));
            server.join().unwrap();
            result
        };
        assert_eq!(search(&body, vec![]).map(|page| page.total), Ok(0));
        let cut = &body[..body.len() - 2];
        for (why, after) in [
            (
                "a record that does not decrypt",
                [&[0x17, 0x03, 0x03, 0x00, 0x20][..], &[0; 32]].concat(),
            ),
            ("plain text", b"HTTP/1.1 502 Bad Gateway\r\n\r\n".to_vec()),
        ] {
            let result = search(cut, after);
            assert!(
                matches!(&result, Err(Failure::Transient(m)) if m.starts_with(PATH) && !m.contains("base_url")),
                "{why}: {result:?}"
            );
        }
    }

    #[test]
    fn a_failure_of_the_proxy_names_the_proxy() {
        let answered = |status: u16| {
            let reason = format!("proxy server responded {status}/{status}");
            transport(ureq::Error::ConnectProxyFailed(reason), PATH, THROUGH)
        };
        for status in [502, 503, 504] {
            assert_eq!(
                answered(status),
                Failure::Transient(format!(
                    "{PATH}: the proxy that the environment names answered {status} to CONNECT"
                ))
            );
        }
        assert_eq!(
            answered(407),
            Failure::Fatal(format!(
                "{PATH}: the proxy that the environment names wants credentials (407); they go in the proxy's address in the environment, as http://user:password@host:port"
            ))
        );
        for status in [400, 403, 404, 500] {
            assert_eq!(
                answered(status),
                Failure::Fatal(format!(
                    "{PATH}: the proxy that the environment names refused the connection to the host of base_url ({status})"
                ))
            );
        }
        // What ureq says of a proxy that closes the connection before it answers.
        let silent = ureq::Error::ConnectProxyFailed("proxy server did not respond".to_string());
        assert_eq!(
            transport(silent, PATH, THROUGH),
            Failure::Transient(format!(
                "{PATH}: CONNECT proxy failed: proxy server did not respond, through the proxy that the environment names"
            ))
        );
    }

    #[test]
    fn a_certificate_that_is_refused_says_what_to_do() {
        let refused_on = |fault: &str, route: Route| {
            let error = ureq::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid peer certificate: {fault}"),
            ));
            match transport(error, PATH, route) {
                Failure::Fatal(message) => message,
                other => panic!("{other:?}"),
            }
        };
        let refused = |fault: &str| refused_on(fault, DIRECT);
        // Through an `https://` proxy the certificate may be the proxy's own.
        const PROXYS: &str = "; the certificate may be the proxy's: the CA that signed the proxy's certificate goes in the same ca_file";
        for tls in [true, false] {
            let route = Route {
                tls,
                via: Via::TlsProxy,
            };
            for fault in ["UnknownIssuer", "Other(OtherError(CaUsedAsEndEntity))"] {
                assert_eq!(
                    refused_on(fault, route),
                    format!("{}{PROXYS}", refused(fault)),
                    "{fault}"
                );
            }
            assert_eq!(refused_on("Expired", route), refused("Expired"));
        }
        for fault in ["UnknownIssuer", "Other(OtherError(CaUsedAsEndEntity))"] {
            assert_eq!(refused_on(fault, THROUGH), refused(fault), "{fault}");
        }
        assert_eq!(
            refused("UnknownIssuer"),
            format!(
                "{PATH}: io: invalid peer certificate: UnknownIssuer; set ca_file to the PEM certificate of the CA that signed the server's certificate, with the intermediate certificates if the server does not send them"
            )
        );
        assert_eq!(
            refused("Other(OtherError(CaUsedAsEndEntity))"),
            format!(
                "{PATH}: io: invalid peer certificate: Other(OtherError(CaUsedAsEndEntity)); the server's certificate is marked as a CA, and rustls refuses such a certificate as a server certificate"
            )
        );
        assert_eq!(
            refused("Expired"),
            format!("{PATH}: io: invalid peer certificate: Expired")
        );
    }

    #[test]
    fn a_certificate_that_rustls_refuses_gets_its_advice() {
        let refused = |certificate: &tls::Certificate, trusted: Option<&tls::Certificate>| {
            let (address, server) = tls::serve(certificate, vec![], vec![]);
            let (mut http, config) = tls_client(address, trusted);
            let result = http.search(&search_of(&config, 100));
            server.join().unwrap();
            match result {
                Err(Failure::Fatal(message)) => message,
                other => panic!("{other:?}"),
            }
        };
        // No public root signed a certificate that the test makes.
        let error = refused(&tls::Certificate::new(false), None);
        assert!(
            error.contains(probe::UNKNOWN_ISSUER)
                && error.ends_with(
                    "; set ca_file to the PEM certificate of the CA that signed the server's certificate, with the intermediate certificates if the server does not send them"
                ),
            "{error}"
        );
        let ca = tls::Certificate::new(true);
        let error = refused(&ca, Some(&ca));
        assert!(
            error.contains(probe::CA_AS_SERVER)
                && error.ends_with(
                    "; the server's certificate is marked as a CA, and rustls refuses such a certificate as a server certificate"
                ),
            "{error}"
        );
    }

    #[test]
    fn a_search_of_several_issues_that_times_out_asks_for_fewer() {
        let timeout = || ureq::Error::Timeout(ureq::Timeout::Global);
        let late = format!("{PATH}: the answer did not arrive within 120 s");
        for issues in [2, 100, 1000] {
            assert_eq!(
                failed(timeout(), PATH, DIRECT, Some(issues)),
                Failure::Fewer(late.clone())
            );
        }
        assert_eq!(
            failed(timeout(), PATH, DIRECT, Some(1)),
            Failure::Transient(late)
        );
        assert_eq!(
            failed(timeout(), "GET /rest/api/2/issue/1/comment", DIRECT, None),
            Failure::Transient(
                "GET /rest/api/2/issue/1/comment: the answer did not arrive within 120 s"
                    .to_string()
            )
        );
        // Another failure of a search is the one `transport` gives.
        let reset = || ureq::Error::Io(std::io::Error::from(std::io::ErrorKind::ConnectionReset));
        assert_eq!(
            failed(reset(), PATH, DIRECT, Some(100)),
            transport(reset(), PATH, DIRECT)
        );
    }

    #[test]
    fn a_request_without_a_status_is_tried_again_only_when_a_retry_can_help() {
        use std::io::{Error, ErrorKind};
        let transient = [
            ureq::Error::HostNotFound,
            ureq::Error::ConnectionFailed,
            ureq::Error::BodyStalled,
            ureq::Error::Timeout(ureq::Timeout::Global),
            ureq::Error::Io(Error::from(ErrorKind::ConnectionReset)),
            ureq::Error::Io(Error::from(ErrorKind::ConnectionRefused)),
            // What rustls answers when the peer closes during the handshake.
            ureq::Error::Io(Error::from(ErrorKind::UnexpectedEof)),
        ];
        for error in transient {
            let shown = error.to_string();
            let failure = transport(error, PATH, DIRECT);
            assert!(
                matches!(&failure, Failure::Transient(m) if m.starts_with(PATH)),
                "{shown}: {failure:?}"
            );
        }
        let fatal = [
            // rustls reports a certificate it does not trust as InvalidData.
            ureq::Error::Io(Error::new(
                ErrorKind::InvalidData,
                "invalid peer certificate: UnknownIssuer",
            )),
            ureq::Error::Tls("Rustls invalid dns name error"),
            ureq::Error::BadUri("x".to_string()),
            ureq::Error::BodyExceedsLimit(MAX_BODY),
        ];
        for error in fatal {
            let shown = error.to_string();
            let failure = transport(error, PATH, DIRECT);
            assert!(
                matches!(&failure, Failure::Fatal(m) if m.starts_with(PATH)),
                "{shown}: {failure:?}"
            );
        }
    }
}
