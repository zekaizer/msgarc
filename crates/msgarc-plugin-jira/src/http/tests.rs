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
fn answered_with<T>(raw: Vec<u8>, max_body: u64, ask: impl FnOnce(&mut Http, &Config) -> T) -> T {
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
            message.ends_with("; the server did not answer with TLS: is base_url an http address?"),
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
fn tls_client(address: std::net::SocketAddr, trusted: Option<&tls::Certificate>) -> (Http, Config) {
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
    // What rustls 0.23 writes of a certificate past its notAfter, by
    // `CertificateError::ExpiredContext`.
    const EXPIRED: &str = "certificate expired: verification time 1796094020 (UNIX), but certificate is not valid after 1795996800 (97220 seconds ago)";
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
        assert_eq!(refused_on(EXPIRED, route), refused(EXPIRED));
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
        refused(EXPIRED),
        format!("{PATH}: io: invalid peer certificate: {EXPIRED}")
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
            "GET /rest/api/2/issue/1/comment: the answer did not arrive within 120 s".to_string()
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
