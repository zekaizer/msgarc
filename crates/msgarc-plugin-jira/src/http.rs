//! Jira's REST API over HTTP: the `Source` of a real run. It speaks to `base_url` only.

use std::io::Read;
use std::time::Duration;

use msgarc_protocol::SecretError;

use crate::config::{BaseUrl, Config};
use crate::fetch::{Failure, Query, Source};
use crate::jira::{
    CommentPage, IssueId, Page, ServerInfo, cut_server_text, http_date, parse_comments,
    parse_search, parse_server_info,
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
                        cut_server_text(&e.to_string())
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
        _ => cut_server_text(&error.to_string()),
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
            cut_server_text(hints.content_type.as_deref().unwrap_or("none"))
        )),
        300..=399 => {
            let target = hints.location.as_deref().unwrap_or("nowhere");
            let target = cut_server_text(target.split(['?', '#']).next().unwrap_or_default());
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
                .map(|reason| format!(" ({})", cut_server_text(reason)))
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
    format!(": {}", cut_server_text(&messages.join("; ")))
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
mod tests;
