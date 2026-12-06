//! `[source.config]`, parsed once. Every later stage takes these types and does not check again.

use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

const DEFAULT_PAGE_SIZE: u32 = 100;
const MAX_PAGE_SIZE: u32 = 1000;
const DEFAULT_INDEX_LAG_SECONDS: u32 = 900;
const MAX_INDEX_LAG_SECONDS: u32 = 86_400;
/// The changelog fields kept as change items when `fields` is absent.
const DEFAULT_FIELDS: [&str; 10] = [
    "status",
    "assignee",
    "resolution",
    "summary",
    "description",
    "Key",
    "project",
    "priority",
    "issuetype",
    "Fix Version",
];

#[derive(Debug)]
pub struct Config {
    pub(crate) base_url: BaseUrl,
    pub(crate) jql: Jql,
    /// The name of the variable; its value is read only when a fetch connects.
    pub(crate) token_env: Option<String>,
    pub(crate) ca_file: Option<PathBuf>,
    pub(crate) kept: Kept,
    pub(crate) page_size: u32,
    /// How far Jira's search index may be behind an edit.
    pub(crate) index_lag: Duration,
    pub(crate) restrictions: Vec<String>,
}

/// The keys of `[source.config]`, each with whatever value it has: `Config::check` reads a value
/// by its key's own rule, so that a wrong one is named. An unknown key fails here.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    base_url: Option<Value>,
    jql: Option<Value>,
    token_env: Option<Value>,
    ca_file: Option<Value>,
    fields: Option<Value>,
    page_size: Option<Value>,
    index_lag_seconds: Option<Value>,
    restrictions: Option<Value>,
}

/// A key's name and its value, None when the key is absent.
type Key = (&'static str, Option<Value>);

/// The name of a member of `Raw` comes from the member, so the two cannot differ.
macro_rules! key {
    ($raw:ident.$name:ident) => {
        (stringify!($name), $raw.$name)
    };
}

fn text((name, value): Key) -> Result<Option<String>, String> {
    match value {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(other) => Err(format!("{name} must be text, not {}", shown(&other))),
    }
}

fn required(key: Key) -> Result<String, String> {
    let name = key.0;
    text(key)?.ok_or_else(|| format!("{name} is missing"))
}

fn whole(
    (name, value): Key,
    range: std::ops::RangeInclusive<u32>,
    default: u32,
) -> Result<u32, String> {
    let Some(value) = value else {
        return Ok(default);
    };
    value
        .as_u64()
        .and_then(|number| u32::try_from(number).ok())
        .filter(|number| range.contains(number))
        .ok_or_else(|| {
            format!(
                "{name} must be a whole number from {} to {}, not {}",
                range.start(),
                range.end(),
                shown(&value)
            )
        })
}

fn names((name, value): Key) -> Result<Option<Vec<String>>, String> {
    let wrong = |shown: String| format!("{name} must be a list of names, not {shown}");
    match value {
        None => Ok(None),
        Some(Value::Array(list)) => list
            .into_iter()
            .map(|item| match item {
                Value::String(name) => Ok(name),
                other => Err(wrong(format!("a list that holds {}", shown(&other)))),
            })
            .collect::<Result<_, _>>()
            .map(Some),
        Some(other) => Err(wrong(shown(&other))),
    }
}

/// A value of the wrong type as a message shows it: a number or a boolean, the start of a text,
/// or the kind of anything larger.
fn shown(value: &Value) -> String {
    match value {
        Value::Array(_) => "a list".to_string(),
        Value::Object(_) => "a table".to_string(),
        Value::String(text) => format!("{:?}", text.chars().take(40).collect::<String>()),
        other => other.to_string(),
    }
}

impl Config {
    /// Everything that can be checked without a network, a file or a secret.
    pub fn parse(value: Value) -> Result<Config, String> {
        let invalid = |e: String| format!("[source.config] is not valid: {e}");
        let raw: Raw = serde_json::from_value(value).map_err(|e| invalid(e.to_string()))?;
        Config::check(raw).map_err(invalid)
    }

    fn check(raw: Raw) -> Result<Config, String> {
        let base_url = BaseUrl::parse(&required(key!(raw.base_url))?)?;
        let page_size = whole(key!(raw.page_size), 1..=MAX_PAGE_SIZE, DEFAULT_PAGE_SIZE)?;
        let index_lag_seconds = whole(
            key!(raw.index_lag_seconds),
            0..=MAX_INDEX_LAG_SECONDS,
            DEFAULT_INDEX_LAG_SECONDS,
        )?;
        let token_env = text(key!(raw.token_env))?;
        if let Some(name) = &token_env {
            if name.trim().is_empty() {
                return Err("token_env is blank".to_string());
            }
            if !base_url.is_tls() && !base_url.is_loopback() {
                return Err(
                    "token_env needs an https base_url or a loopback one: the token would cross the network in plain text"
                        .to_string(),
                );
            }
        }
        let restrictions = names(key!(raw.restrictions))?.unwrap_or_default();
        // The rule of `PROTOCOL.md`. The host refuses an answer to `describe` that breaks it, at
        // the first run and not when the configuration is checked.
        let is_name = |name: &String| {
            (1..=32).contains(&name.len())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        };
        if let Some(name) = restrictions.iter().find(|name| !is_name(name)) {
            return Err(format!(
                "restrictions holds {}, which is not a restriction name (at most 32 lowercase letters, digits, - and _)",
                shown(&Value::String(name.clone()))
            ));
        }
        Ok(Config {
            base_url,
            jql: Jql::parse(&required(key!(raw.jql))?)?,
            token_env,
            ca_file: text(key!(raw.ca_file))?.map(PathBuf::from),
            kept: Kept::parse(names(key!(raw.fields))?)?,
            page_size,
            index_lag: Duration::from_secs(u64::from(index_lag_seconds)),
            restrictions,
        })
    }

    /// What a cursor belongs to: 16 hex digits of BLAKE3 over `base_url`, a NUL and `jql`.
    pub(crate) fn scope(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(self.base_url.0.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.jql.0.as_bytes());
        hasher.finalize().to_hex()[..16].to_string()
    }
}

/// `http(s)://host[:port][/context]` without a trailing `/`, user, query, fragment or the default
/// port of its scheme, so that the scope does not change with how the address is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BaseUrl(String);

impl BaseUrl {
    /// No message shows the address: it may hold a password or a token.
    fn parse(text: &str) -> Result<BaseUrl, String> {
        let bad = |why: &str| Err(format!("base_url {why}"));
        if text.contains('#') {
            return bad("holds a fragment; leave out the part from the #");
        }
        let Ok(uri) = text.trim().parse::<ureq::http::Uri>() else {
            return bad("is not an address; write it as https://host/context");
        };
        let scheme = uri.scheme_str().map(str::to_ascii_lowercase);
        if !matches!(scheme.as_deref(), Some("http" | "https")) {
            return bad("must start with https:// or http://");
        }
        let Some(authority) = uri.authority().filter(|a| !a.host().is_empty()) else {
            return bad("has no host");
        };
        if authority.as_str().contains('@') {
            return bad(
                "holds a user or a password; leave them out and name the token's variable in token_env",
            );
        }
        if uri.query().is_some() {
            return bad("holds a query; leave out the part from the ?");
        }
        let scheme = scheme.unwrap_or_default();
        let default_port = if scheme == "https" { 443 } else { 80 };
        // `http` reads a port it cannot take as no port, and the request would go to the default
        // one: the text after the host is checked here.
        let after_host = authority.as_str().strip_prefix(authority.host());
        let port = match after_host.and_then(|rest| rest.strip_prefix(':')) {
            None => None,
            Some(digits) => Some(
                digits
                    .parse::<u16>()
                    .ok()
                    .filter(|port| *port != 0 && digits.bytes().all(|b| b.is_ascii_digit()))
                    .ok_or("base_url holds a port that is not a number from 1 to 65535")?,
            ),
        };
        let port = port
            .filter(|port| *port != default_port)
            .map(|port| format!(":{port}"))
            .unwrap_or_default();
        let path = uri.path().trim_end_matches('/');
        Ok(BaseUrl(format!(
            "{scheme}://{}{port}{path}",
            authority.host().to_ascii_lowercase()
        )))
    }

    pub(crate) fn is_tls(&self) -> bool {
        self.0.starts_with("https://")
    }

    pub(crate) fn is_loopback(&self) -> bool {
        let host = self
            .0
            .parse::<ureq::http::Uri>()
            .ok()
            .and_then(|uri| uri.host().map(str::to_string))
            .unwrap_or_default();
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    }

    pub(crate) fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.0)
    }
}

/// A JQL that is not blank, whose quotes close and parentheses balance, and that holds no
/// `ORDER BY` outside a quoted string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Jql(String);

impl Jql {
    fn parse(text: &str) -> Result<Jql, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("jql is blank".to_string());
        }
        let mut quote = None::<char>;
        let mut escaped = false;
        let mut depth = 0u32;
        let mut word = String::new();
        let mut after_order = false;
        // `order`, then only whitespace, then `by`, is the clause; `order = 1 AND by = 2` is not.
        let end_word = |word: &mut String, after_order: &mut bool| -> Result<(), String> {
            let lower = word.to_lowercase();
            word.clear();
            if lower.is_empty() {
                return Ok(());
            }
            if *after_order && lower == "by" {
                return Err(
                    "jql holds ORDER BY; leave it out, the plugin orders the search itself"
                        .to_string(),
                );
            }
            *after_order = lower == "order";
            Ok(())
        };
        for c in text.chars() {
            if let Some(open) = quote {
                match c {
                    _ if escaped => escaped = false,
                    '\\' => escaped = true,
                    c if c == open => quote = None,
                    _ => {}
                }
                continue;
            }
            match c {
                c if c.is_alphanumeric() || c == '_' => word.push(c),
                c if c.is_whitespace() => end_word(&mut word, &mut after_order)?,
                _ => {
                    end_word(&mut word, &mut after_order)?;
                    after_order = false;
                    match c {
                        '"' | '\'' => quote = Some(c),
                        '(' => depth += 1,
                        ')' => {
                            depth = depth
                                .checked_sub(1)
                                .ok_or("jql closes a parenthesis it did not open".to_string())?;
                        }
                        _ => {}
                    }
                }
            }
        }
        end_word(&mut word, &mut after_order)?;
        if quote.is_some() {
            return Err("jql has a quote that does not close".to_string());
        }
        if depth != 0 {
            return Err("jql has a parenthesis that does not close".to_string());
        }
        Ok(Jql(text.to_string()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// The changelog fields kept as change items, lower-cased. It cannot hold `Comment`, whose
/// changelog items carry the text of deleted comments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Kept(Vec<String>);

impl Kept {
    fn parse(fields: Option<Vec<String>>) -> Result<Kept, String> {
        let fields =
            fields.unwrap_or_else(|| DEFAULT_FIELDS.iter().map(|f| f.to_string()).collect());
        let mut kept = Vec::with_capacity(fields.len());
        for field in fields {
            let field = field.trim().to_lowercase();
            if field.is_empty() {
                return Err("fields holds a blank name".to_string());
            }
            if field == "comment" {
                return Err(
                    "fields may not hold Comment: its changes hold the text of deleted comments"
                        .to_string(),
                );
            }
            kept.push(field);
        }
        Ok(Kept(kept))
    }

    pub(crate) fn keeps(&self, field: &str) -> bool {
        self.0.contains(&field.trim().to_lowercase())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn config(extra: Value) -> Result<Config, String> {
        let mut value = json!({"base_url": "https://jira.example.com", "jql": "project = DEMO"});
        for (key, field) in extra.as_object().unwrap() {
            value[key] = field.clone();
        }
        Config::parse(value)
    }

    fn refused(extra: Value) -> String {
        config(extra.clone())
            .err()
            .unwrap_or_else(|| panic!("{extra} is accepted"))
    }

    #[test]
    fn a_configuration_with_every_key_parses() {
        let config = config(json!({
            "base_url": "https://jira.example.com/jira/",
            "jql": "  project in (DEMO, OPS)  ",
            "token_env": "JIRA_TOKEN",
            "ca_file": "/etc/ssl/example-root.pem",
            "fields": ["Status", "labels"],
            "page_size": 50,
            "restrictions": ["corp"],
        }))
        .unwrap();
        assert_eq!(
            config.base_url.endpoint(""),
            "https://jira.example.com/jira"
        );
        assert_eq!(config.jql.as_str(), "project in (DEMO, OPS)");
        assert_eq!(config.token_env.as_deref(), Some("JIRA_TOKEN"));
        assert_eq!(
            config.ca_file,
            Some(PathBuf::from("/etc/ssl/example-root.pem"))
        );
        assert!(config.kept.keeps("status") && config.kept.keeps("LABELS"));
        assert!(!config.kept.keeps("assignee"));
        assert_eq!(config.page_size, 50);
        assert_eq!(config.restrictions, ["corp"]);
    }

    #[test]
    fn the_defaults_keep_ten_fields_and_ask_a_hundred_issues() {
        let config = config(json!({})).unwrap();
        assert_eq!(config.page_size, 100);
        assert_eq!(config.token_env, None);
        assert!(config.restrictions.is_empty());
        for field in DEFAULT_FIELDS {
            assert!(config.kept.keeps(field), "{field}");
            assert!(config.kept.keeps(&field.to_uppercase()), "{field}");
        }
        assert!(!config.kept.keeps("labels"));
        assert!(!config.kept.keeps("Comment"));
    }

    #[test]
    fn an_unknown_or_a_missing_key_fails() {
        let error = refused(json!({"overlap_seconds": 60}));
        assert!(
            error.starts_with("[source.config] is not valid: "),
            "{error}"
        );
        assert!(
            error.contains("unknown field `overlap_seconds`, expected one of `base_url`"),
            "{error}"
        );
        assert!(Config::parse(json!({"jql": "project = DEMO"})).is_err());
        assert!(Config::parse(json!({"base_url": "https://jira.example.com"})).is_err());
    }

    #[test]
    fn a_value_of_the_wrong_type_names_its_key_and_what_the_key_takes() {
        let lag = "index_lag_seconds must be a whole number from 0 to 86400";
        let page = "page_size must be a whole number from 1 to 1000";
        for (extra, message) in [
            (json!({"index_lag_seconds": 1.5}), format!("{lag}, not 1.5")),
            (json!({"index_lag_seconds": -1}), format!("{lag}, not -1")),
            (
                json!({"index_lag_seconds": "900"}),
                format!("{lag}, not \"900\""),
            ),
            (
                json!({"index_lag_seconds": 86_401}),
                format!("{lag}, not 86401"),
            ),
            (
                json!({"index_lag_seconds": 5_000_000_000_u64}),
                format!("{lag}, not 5000000000"),
            ),
            (json!({"page_size": 0}), format!("{page}, not 0")),
            (json!({"page_size": 1001}), format!("{page}, not 1001")),
            (
                json!({"page_size": "many"}),
                format!("{page}, not \"many\""),
            ),
            (json!({"page_size": [5]}), format!("{page}, not a list")),
            (
                json!({"fields": "status"}),
                "fields must be a list of names, not \"status\"".to_string(),
            ),
            (
                json!({"fields": ["status", 5]}),
                "fields must be a list of names, not a list that holds 5".to_string(),
            ),
            (
                json!({"restrictions": "corp"}),
                "restrictions must be a list of names, not \"corp\"".to_string(),
            ),
            (
                json!({"restrictions": [["corp"]]}),
                "restrictions must be a list of names, not a list that holds a list".to_string(),
            ),
            (
                json!({"token_env": 5}),
                "token_env must be text, not 5".to_string(),
            ),
            (
                json!({"ca_file": true}),
                "ca_file must be text, not true".to_string(),
            ),
            (
                json!({"base_url": ["https://jira.example.com"]}),
                "base_url must be text, not a list".to_string(),
            ),
            (
                json!({"jql": {"project": "DEMO"}}),
                "jql must be text, not a table".to_string(),
            ),
        ] {
            assert_eq!(
                refused(extra),
                format!("[source.config] is not valid: {message}")
            );
        }
        let long = refused(json!({"page_size": "x".repeat(5_000)}));
        assert!(long.len() < 200, "{long}");
        assert_eq!(
            Config::parse(json!({"jql": "project = DEMO"})).unwrap_err(),
            "[source.config] is not valid: base_url is missing"
        );
        assert_eq!(
            Config::parse(json!({"base_url": "https://jira.example.com"})).unwrap_err(),
            "[source.config] is not valid: jql is missing"
        );
    }

    #[test]
    fn restrictions_take_the_names_the_host_takes() {
        for good in ["corp", "hr_2", "a-b", "0", &"a".repeat(32)] {
            let config = config(json!({"restrictions": [good]})).unwrap();
            assert_eq!(config.restrictions, [good]);
        }
        for bad in [
            "Corp Only",
            "Corp",
            "a b",
            "한글",
            "a.b",
            "*",
            "",
            &"a".repeat(33),
        ] {
            let shown: String = bad.chars().take(40).collect();
            assert_eq!(
                refused(json!({"restrictions": ["corp", bad]})),
                format!(
                    "[source.config] is not valid: restrictions holds {shown:?}, which is not a restriction name (at most 32 lowercase letters, digits, - and _)"
                ),
            );
        }
    }

    #[test]
    fn a_jql_with_order_by_outside_a_string_fails() {
        for jql in [
            "project = DEMO ORDER BY created",
            "project = DEMO order   by created",
            "project = DEMO\nORDER\tBY created",
            "(project = DEMO) Order By key",
        ] {
            assert!(refused(json!({"jql": jql})).contains("ORDER BY"), "{jql}");
        }
        for jql in [
            "summary ~ \"order by me\"",
            "summary ~ 'order by' AND type = Bug",
            "summary ~ \"say \\\"order by\\\"\"",
            "reorder by = 1",
            "order = 1 AND by = 2",
            "labels = order_by",
        ] {
            assert!(config(json!({"jql": jql})).is_ok(), "{jql}");
        }
    }

    #[test]
    fn a_jql_must_balance_and_not_be_blank() {
        for (jql, why) in [
            ("", "jql is blank"),
            ("   ", "jql is blank"),
            ("a = 1) OR (b = 2", "closes a parenthesis it did not open"),
            ("(a = 1", "a parenthesis that does not close"),
            ("a = \"x", "a quote that does not close"),
            ("a = 'x", "a quote that does not close"),
        ] {
            let error = refused(json!({"jql": jql}));
            assert!(error.contains(why), "{jql:?}: {error}");
        }
        assert!(config(json!({"jql": "(a = 1) OR (b = 2)"})).is_ok());
    }

    #[test]
    fn fields_refuse_comment_and_blank_names() {
        for fields in [
            json!(["status", "Comment"]),
            json!(["COMMENT"]),
            json!([" "]),
        ] {
            refused(json!({ "fields": fields }));
        }
        let config = config(json!({"fields": []})).unwrap();
        assert!(!config.kept.keeps("status"));
    }

    #[test]
    fn page_size_is_one_to_a_thousand() {
        refused(json!({"page_size": 0}));
        refused(json!({"page_size": 1001}));
        assert_eq!(config(json!({"page_size": 1})).unwrap().page_size, 1);
        assert_eq!(config(json!({"page_size": 1000})).unwrap().page_size, 1000);
    }

    #[test]
    fn the_index_lag_is_fifteen_minutes_unless_set_and_at_most_a_day() {
        let lag = |extra| config(extra).unwrap().index_lag;
        assert_eq!(lag(json!({})), Duration::from_secs(900));
        assert_eq!(lag(json!({"index_lag_seconds": 0})), Duration::ZERO);
        assert_eq!(
            lag(json!({"index_lag_seconds": 86_400})),
            Duration::from_secs(86_400)
        );
        let error = config(json!({"index_lag_seconds": 86_401})).unwrap_err();
        assert!(error.contains("index_lag_seconds"), "{error}");
    }

    #[test]
    fn base_url_is_an_http_address_without_user_query_or_fragment() {
        for url in [
            "jira.example.com",
            "ftp://jira.example.com",
            "https://",
            "https://ada@jira.example.com",
            "https://jira.example.com/?a=1",
            "https://jira.example.com/#top",
        ] {
            refused(json!({ "base_url": url }));
        }
        let parsed = |url: &str| config(json!({ "base_url": url })).unwrap().base_url;
        assert_eq!(
            parsed("HTTPS://Jira.Example.com:8443/jira/").endpoint(""),
            "https://jira.example.com:8443/jira"
        );
        let url = parsed("https://jira.example.com/jira");
        assert!(url.is_tls() && !url.is_loopback());
        assert_eq!(
            url.endpoint("/rest/api/2/search"),
            "https://jira.example.com/jira/rest/api/2/search"
        );
        for loopback in [
            "http://localhost:8080",
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
        ] {
            assert!(parsed(loopback).is_loopback(), "{loopback}");
            assert!(!parsed(loopback).is_tls(), "{loopback}");
        }
    }

    #[test]
    fn a_message_about_base_url_does_not_show_the_address() {
        let user = "base_url holds a user or a password; leave them out and name the token's variable in token_env";
        for (url, says) in [
            ("https://ada-example:s3cr3t@jira.example.com", user),
            ("https://s3cr3t@jira.example.com/jira", user),
            (
                "https://jira.example.com/?os_password=s3cr3t",
                "base_url holds a query; leave out the part from the ?",
            ),
            (
                "https://jira.example.com/jira#s3cr3t",
                "base_url holds a fragment; leave out the part from the #",
            ),
            (
                "https://ada-example:s3cr3t@jira.example.com/?a=1#top",
                "base_url holds a fragment; leave out the part from the #",
            ),
            (
                "ftp://ada-example:s3cr3t@jira.example.com",
                "base_url must start with https:// or http://",
            ),
            ("s3cr3t jira", "base_url is not an address"),
            ("https://ada-example:s3cr3t@", "base_url"),
            (
                "http://jira.example.com/s3cr3t",
                "token_env needs an https base_url or a loopback one",
            ),
        ] {
            let error = refused(json!({"base_url": url, "token_env": "T"}));
            assert!(error.contains(says), "{url}: {error}");
            assert!(
                !error.contains("s3cr3t") && !error.contains("ada-example"),
                "{error}"
            );
        }
    }

    #[test]
    fn base_url_drops_the_default_port_of_its_scheme() {
        let endpoint = |url: &str| {
            config(json!({ "base_url": url }))
                .unwrap()
                .base_url
                .endpoint("")
        };
        for (url, kept) in [
            (
                "https://jira.example.com:443/jira",
                "https://jira.example.com/jira",
            ),
            ("http://jira.example.com:80", "http://jira.example.com"),
            ("http://[::1]:80/", "http://[::1]"),
            ("https://jira.example.com:80", "https://jira.example.com:80"),
            ("http://jira.example.com:443", "http://jira.example.com:443"),
            ("http://[::1]:8080", "http://[::1]:8080"),
        ] {
            assert_eq!(endpoint(url), kept, "{url}");
        }
        let scope = |url: &str| config(json!({ "base_url": url })).unwrap().scope();
        assert_eq!(
            scope("https://jira.example.com:443"),
            scope("https://jira.example.com")
        );
    }

    #[test]
    fn a_port_that_is_no_number_from_1_to_65535_is_refused() {
        for url in [
            "https://jira.example.com:99999",
            "https://jira.example.com:65536",
            "https://jira.example.com:0",
            "https://jira.example.com:abc",
            "https://jira.example.com:-1",
            "https://jira.example.com:+80",
            "https://jira.example.com:8o80",
            "https://jira.example.com:",
            "https://jira.example.com:/jira",
            "https://[::1]:99999",
            "http://127.0.0.1:99999",
        ] {
            assert_eq!(
                refused(json!({ "base_url": url })),
                "[source.config] is not valid: base_url holds a port that is not a number from 1 to 65535",
                "{url}"
            );
        }
        let endpoint = |url: &str| {
            config(json!({ "base_url": url }))
                .unwrap()
                .base_url
                .endpoint("")
        };
        for (url, kept) in [
            ("https://jira.example.com:1", "https://jira.example.com:1"),
            (
                "https://jira.example.com:65535/jira",
                "https://jira.example.com:65535/jira",
            ),
            (
                "https://jira.example.com:08443",
                "https://jira.example.com:8443",
            ),
            ("http://[::1]:8080", "http://[::1]:8080"),
        ] {
            assert_eq!(endpoint(url), kept, "{url}");
        }
    }

    #[test]
    fn a_token_goes_over_https_or_to_a_loopback_address_only() {
        let error = refused(json!({"base_url": "http://jira.example.com", "token_env": "T"}));
        assert!(error.contains("token_env"), "{error}");
        assert!(config(json!({"base_url": "http://127.0.0.1:9", "token_env": "T"})).is_ok());
        assert!(config(json!({"base_url": "https://jira.example.com", "token_env": "T"})).is_ok());
        assert!(config(json!({"base_url": "http://jira.example.com"})).is_ok());
        refused(json!({"token_env": " "}));
        // `127.1` names 127.0.0.1 to the resolver but is no address to the parser: refused.
        for host in [
            "localhost.example.com",
            "127.0.0.1.example.com",
            "[::2]",
            "127.1",
        ] {
            let url = format!("http://{host}:8080");
            refused(json!({"base_url": url, "token_env": "T"}));
        }
        for host in ["127.0.0.1", "127.5.6.7", "[::1]", "localhost"] {
            let url = format!("http://{host}:8080");
            assert!(
                config(json!({"base_url": url, "token_env": "T"})).is_ok(),
                "{host}"
            );
        }
    }

    #[test]
    fn the_scope_changes_with_base_url_and_jql_only() {
        let scope = |extra: Value| config(extra).unwrap().scope();
        let first = scope(json!({}));
        assert_eq!(first.len(), 16);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(
            first,
            scope(json!({"base_url": "https://jira.example.com/"}))
        );
        assert_eq!(first, scope(json!({"jql": " project = DEMO "})));
        assert_eq!(
            first,
            scope(
                json!({"token_env": "T", "page_size": 5, "fields": ["status"], "restrictions": ["corp"]})
            )
        );
        assert_ne!(
            first,
            scope(json!({"base_url": "https://jira.example.com/jira"}))
        );
        assert_ne!(first, scope(json!({"jql": "project = OPS"})));
    }

    #[test]
    fn the_scope_of_a_source_never_changes_across_versions() {
        // A changed hash would make every source read everything again. Computed apart from this
        // code: BLAKE3 of "https://jira.example.com\0project = DEMO", 16 hex digits.
        let scope = config(json!({})).unwrap().scope();
        assert_eq!(scope, "c967ba5b0ee8c4ba");
    }
}
