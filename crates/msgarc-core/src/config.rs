//! The configuration file (`docs/design/overview.md`, "Configuration file").
//!
//! A key or table it does not define is refused by name, at every level; only `[source.config]`
//! takes any key, as the plugin's own.

use std::path::{Path, PathBuf};
use std::time::Duration;

pub use msgarc_protocol::is_restriction_name;
use serde::Deserialize;

use crate::store::Stage;
use crate::{Error, Result, platform};

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// The file the configuration was read from; None when it was parsed from text.
    pub file: Option<PathBuf>,
    pub data_dir: PathBuf,
    pub db: PathBuf,
    pub sources: Vec<SourceConfig>,
    pub schedules: Vec<ScheduleConfig>,
    pub mcp: McpConfig,
    pub audit: AuditConfig,
    /// None when embedding is off (R23): no `[embed]`, or `enabled = false`.
    pub embed: Option<EmbedConfig>,
    pub chunk: ChunkConfig,
}

/// The `[embed]` table (`docs/design/embedding.md`).
#[derive(Debug, Clone, PartialEq)]
pub struct EmbedConfig {
    /// The endpoint is `<base_url>/embeddings`.
    pub base_url: String,
    /// The model name the endpoint expects.
    pub model: String,
    pub api_key_file: Option<PathBuf>,
    /// An extra certificate authority for a TLS endpoint, in PEM.
    pub ca_file: Option<PathBuf>,
    pub query_prefix: String,
    pub doc_prefix: String,
    /// 0 keeps the dimension the endpoint returns; N keeps the first N (MRL models only).
    pub dim: usize,
    pub batch_size: usize,
    /// Requests in flight at once during the embed stage.
    pub concurrency: usize,
    /// Of the embed stage and searches together; 0 means no limit (NFR5).
    pub requests_per_minute: u32,
    pub max_runtime: Option<Duration>,
    /// Per document request.
    pub timeout: Duration,
    /// Per search, the wait for a turn of `requests_per_minute` included; past it, search answers
    /// with keywords only.
    pub query_timeout: Duration,
    /// The in-memory vector index is dropped after this long without a semantic search.
    pub index_idle: Duration,
    /// Restrictions whose items may be sent to the endpoint (R29); `*` allows every restriction.
    pub clearances: Vec<String>,
}

/// The `[chunk]` table: how the embed stage cuts containers into chunks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkConfig {
    /// A gap longer than this between two items starts a new session.
    pub session_gap: Duration,
    /// A session longer than this, in characters, is split at item boundaries.
    pub max_chars: usize,
}

impl Default for ChunkConfig {
    fn default() -> Self {
        ChunkConfig {
            session_gap: Duration::from_secs(30 * 60),
            max_chars: 1200,
        }
    }
}

/// The `[mcp.*]` tables (`docs/design/mcp.md`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct McpConfig {
    /// None when the HTTP transport is off.
    pub http: Option<HttpConfig>,
    /// The scope of `msgarc mcp` without `--scope`. None means a scope that allows no restriction.
    pub stdio_default_scope: Option<String>,
    pub scopes: Vec<ScopeConfig>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct HttpConfig {
    pub bind: std::net::SocketAddr,
    /// Requests without a token get this scope. Only allowed with a loopback bind.
    pub anonymous_loopback_scope: Option<String>,
    /// `Host` values accepted besides the loopback names and the bind address.
    pub allowed_hosts: Vec<String>,
}

/// A `[[mcp.scope]]`: the restrictions one MCP connection may see.
#[derive(Debug, Clone, PartialEq)]
pub struct ScopeConfig {
    pub name: String,
    /// Restriction names; `*` allows every restriction.
    pub clearances: Vec<String>,
    /// SHA-256 of the scope's HTTP token. The token itself is never stored.
    pub token_sha256: Option<[u8; 32]>,
    /// Answers show the addresses of mail recipients (R34); names only otherwise.
    pub show_addresses: bool,
}

impl ScopeConfig {
    pub fn allows(&self, restriction: &str) -> bool {
        self.clearances
            .iter()
            .any(|allowed| allowed == "*" || allowed == restriction)
    }
}

/// The `[audit]` table (`docs/design/security.md`, "Audit log").
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AuditConfig {
    /// Write the search query into the audit log.
    pub log_queries: bool,
}

/// When a `[[schedule]]` entry is due.
#[derive(Debug, Clone, PartialEq)]
pub enum When {
    /// Every day at each of these local times (`at`).
    At(Vec<jiff::civil::Time>),
    /// At every multiple of this length counted from the Unix epoch (`every_minutes`).
    Every(Duration),
}

/// A `[[schedule]]` entry: run `stages` whenever `when` is due.
#[derive(Debug, Clone, PartialEq)]
pub struct ScheduleConfig {
    /// Identifies the entry in `schedule_state`; a renamed entry is a new one.
    pub name: String,
    pub when: When,
    /// Ingest only this source; None ingests every enabled source.
    pub source: Option<String>,
    /// In pipeline order. `embed` does nothing while embedding is off (R23).
    pub stages: Vec<Stage>,
    pub retry_after: Duration,
}

impl Config {
    /// False for an entry whose `source` is disabled: the scheduler leaves it out.
    pub fn runs(&self, entry: &ScheduleConfig) -> bool {
        entry.source.as_ref().is_none_or(|name| {
            self.sources
                .iter()
                .any(|source| &source.name == name && source.enabled)
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SourceConfig {
    pub name: String,
    /// Absolute path of the executable, fixed when the configuration is read.
    pub plugin: PathBuf,
    pub args: Vec<String>,
    pub restrictions: Vec<String>,
    /// The sender names under which the user writes in this source, as written.
    pub self_names: Vec<String>,
    pub enabled: bool,
    /// The source is searched through an index of its own and its texts are read from it (ADR 0021).
    pub cold: bool,
    /// The plugin is ended after this long without output.
    pub idle_timeout: Duration,
    /// Set only when the configuration names it; it is then passed on unchanged and not created.
    pub state_dir: Option<String>,
    /// Names of additional environment variables the plugin receives.
    pub env: Vec<String>,
    /// Names of variables whose values the plugin receives in the request of every op but
    /// `describe`, never in its environment. None of them is in `env`, `platform::PLUGIN_ENV` or
    /// `PYTHONUTF8`, letter case aside.
    pub secrets: Vec<String>,
    /// Passed to the plugin verbatim.
    pub config: serde_json::Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    #[serde(default)]
    storage: RawStorage,
    #[serde(default)]
    source: Vec<RawSource>,
    #[serde(default)]
    schedule: Vec<RawSchedule>,
    #[serde(default)]
    mcp: RawMcp,
    #[serde(default)]
    audit: RawAudit,
    embed: Option<RawEmbed>,
    #[serde(default)]
    chunk: RawChunk,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEmbed {
    #[serde(default = "enabled_by_default")]
    enabled: bool,
    base_url: Option<String>,
    model: Option<String>,
    api_key_file: Option<String>,
    ca_file: Option<String>,
    #[serde(default)]
    query_prefix: String,
    #[serde(default)]
    doc_prefix: String,
    #[serde(default)]
    dim: usize,
    #[serde(default = "default_batch_size")]
    batch_size: usize,
    #[serde(default = "one")]
    concurrency: usize,
    #[serde(default)]
    requests_per_minute: u32,
    #[serde(default)]
    max_runtime_minutes: f64,
    #[serde(default = "default_timeout_seconds")]
    timeout_seconds: f64,
    #[serde(default = "default_query_timeout_ms")]
    query_timeout_ms: f64,
    #[serde(default = "default_index_idle_minutes")]
    index_idle_minutes: f64,
    #[serde(default)]
    clearances: Vec<String>,
}

fn default_batch_size() -> usize {
    16
}

fn one() -> usize {
    1
}

fn default_timeout_seconds() -> f64 {
    60.0
}

fn default_query_timeout_ms() -> f64 {
    3000.0
}

fn default_index_idle_minutes() -> f64 {
    10.0
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawChunk {
    #[serde(default = "default_session_gap_minutes")]
    session_gap_minutes: f64,
    #[serde(default = "default_max_chars")]
    max_chars: usize,
}

impl Default for RawChunk {
    fn default() -> Self {
        RawChunk {
            session_gap_minutes: default_session_gap_minutes(),
            max_chars: default_max_chars(),
        }
    }
}

fn default_session_gap_minutes() -> f64 {
    30.0
}

fn default_max_chars() -> usize {
    1200
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawMcp {
    http: Option<RawHttp>,
    #[serde(default)]
    stdio: RawStdio,
    #[serde(default)]
    scope: Vec<RawScope>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawHttp {
    #[serde(default = "enabled_by_default")]
    enabled: bool,
    #[serde(default = "default_bind")]
    bind: String,
    anonymous_loopback_scope: Option<String>,
    #[serde(default)]
    allowed_hosts: Vec<String>,
}

fn default_bind() -> String {
    "127.0.0.1:7801".to_string()
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawStdio {
    default_scope: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawScope {
    name: String,
    #[serde(default)]
    clearances: Vec<String>,
    token_sha256: Option<String>,
    #[serde(default)]
    show_addresses: bool,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawAudit {
    #[serde(default)]
    log_queries: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSchedule {
    name: String,
    at: Option<Vec<String>>,
    every_minutes: Option<f64>,
    source: Option<String>,
    #[serde(default = "all_stages")]
    stages: Vec<String>,
    #[serde(default = "default_retry_after_minutes")]
    retry_after_minutes: f64,
}

fn all_stages() -> Vec<String> {
    ["ingest", "index", "embed"].map(String::from).to_vec()
}

fn default_retry_after_minutes() -> f64 {
    30.0
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawStorage {
    data_dir: Option<String>,
    db: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSource {
    name: String,
    plugin: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    restrictions: Vec<String>,
    #[serde(default, deserialize_with = "self_names")]
    self_names: Vec<String>,
    #[serde(default = "enabled_by_default")]
    enabled: bool,
    #[serde(default)]
    cold: bool,
    #[serde(default = "default_idle_timeout_minutes")]
    idle_timeout_minutes: f64,
    state_dir: Option<String>,
    #[serde(default)]
    env: Vec<String>,
    #[serde(default)]
    secrets: Vec<String>,
    #[serde(default)]
    config: toml::Table,
}

fn enabled_by_default() -> bool {
    true
}

/// Refused while the file is read, so that the error names the line. A name that normalizes to
/// nothing would select every sender, as an empty `sender` does.
fn self_names<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Vec<String>, D::Error> {
    let names = Vec::<String>::deserialize(deserializer)?;
    if names
        .iter()
        .any(|name| crate::text::normalize(name).trim().is_empty())
    {
        return Err(serde::de::Error::custom("a name in self_names is blank"));
    }
    Ok(names)
}

/// Compares variable names without letter case on every platform: Windows ignores it, and a
/// configuration has to mean the same on both.
fn same_variable(a: &str, b: &str) -> bool {
    a.to_uppercase() == b.to_uppercase()
}

fn default_idle_timeout_minutes() -> f64 {
    10.0
}

/// A source name becomes the name of its state folder and of its log file.
fn is_source_name(name: &str) -> bool {
    let forbidden = |c: char| {
        c.is_control() || matches!(c, '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*')
    };
    !name.is_empty()
        && !name.contains(forbidden)
        && name.trim() == name
        && !name.starts_with('.')
        && !name.ends_with('.')
}

impl Config {
    /// `<config folder>/config.toml`.
    pub fn default_path() -> Result<PathBuf> {
        platform::default_config_dir()
            .map(|dir| dir.join("config.toml"))
            .ok_or_else(|| Error::Config("the environment does not name a home folder".to_string()))
    }

    pub fn load(path: &Path) -> Result<Config> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| Error::Io(format!("reading the configuration {}", path.display()), e))?;
        let mut config = Config::parse(&text, &|name| std::env::var(name).ok())?;
        config.file = Some(path.to_path_buf());
        Ok(config)
    }

    /// `env` looks up an environment variable: for `${VAR}` in paths and for the PATH lookup of plugins.
    pub fn parse(text: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<Config> {
        let raw: Raw = toml::from_str(text).map_err(|e| Error::Config(e.to_string()))?;
        let expand = |value: &str| {
            platform::expand_env(value, env).map_err(|name| {
                Error::Config(format!(
                    "environment variable {name} in {value:?} is not set"
                ))
            })
        };

        let data_dir = match &raw.storage.data_dir {
            Some(dir) => PathBuf::from(expand(dir)?),
            None => platform::default_data_dir().ok_or_else(|| {
                Error::Config("storage.data_dir is not set and no home folder is known".to_string())
            })?,
        };
        let db = match &raw.storage.db {
            Some(db) => PathBuf::from(expand(db)?),
            None => data_dir.join("archive.db"),
        };
        // A relative path would depend on the folder msgarc starts in, and a relative plugin path under
        // it on the plugin's working folder, which is the state folder.
        for (key, path) in [("storage.data_dir", &data_dir), ("storage.db", &db)] {
            if !path.is_absolute() {
                return Err(Error::Config(format!(
                    "{key} must be an absolute path, not {}",
                    path.display()
                )));
            }
        }

        let mut sources: Vec<SourceConfig> = Vec::new();
        for source in raw.source {
            let name = source.name;
            let fail = |problem: String| Error::Config(format!("source {name:?}: {problem}"));
            if !is_source_name(&name) {
                return Err(Error::Config(format!(
                    "source name {name:?} cannot be used as a folder name (no path separators, no < > : \" | ? *)"
                )));
            }
            if sources.iter().any(|other| other.name == name) {
                return Err(fail("the name is used more than once".to_string()));
            }
            if let Some(restriction) = source
                .restrictions
                .iter()
                .find(|restriction| !is_restriction_name(restriction))
            {
                return Err(fail(format!(
                    "{restriction:?} is not a restriction name (at most 32 lowercase letters, digits, - and _)"
                )));
            }
            // A name `std::env::var` cannot look up, one that every plugin receives in its
            // environment anyway, one listed twice and one also in `env`. A message names an entry
            // by its position, counted from 1: a value written in place of a name must reach no
            // message and no log.
            for (at, secret) in source.secrets.iter().enumerate() {
                let nth = at + 1;
                if secret.is_empty() || secret.contains(['=', '\0']) {
                    return Err(fail(format!(
                        "name {nth} in secrets is not a variable name (not empty, no = and no NUL character)"
                    )));
                }
                if let Some(every) = platform::PLUGIN_ENV
                    .iter()
                    .chain([&platform::PYTHONUTF8])
                    .find(|every| same_variable(every, secret))
                {
                    return Err(fail(format!(
                        "name {nth} in secrets is {every}, a variable that every plugin receives; it cannot be a secret"
                    )));
                }
                if let Some(first) = source.secrets[..at]
                    .iter()
                    .position(|first| same_variable(first, secret))
                {
                    return Err(fail(format!(
                        "names {} and {nth} in secrets name the same variable; list it once",
                        first + 1
                    )));
                }
                if let Some(env) = source.env.iter().position(|env| same_variable(env, secret)) {
                    return Err(fail(format!(
                        "name {} in env and name {nth} in secrets name the same variable; list a secret in secrets only",
                        env + 1
                    )));
                }
            }
            let idle_timeout = Duration::try_from_secs_f64(source.idle_timeout_minutes * 60.0)
                .ok()
                .filter(|timeout| !timeout.is_zero())
                .ok_or_else(|| {
                    fail("idle_timeout_minutes must be a positive number of minutes".to_string())
                })?;
            let plugin = expand(&source.plugin)?;
            let plugin = match resolve_plugin(&plugin, &data_dir, env) {
                Some(path) => path,
                // The executable of a disabled source may be absent; the name is kept as written.
                None if !source.enabled => PathBuf::from(&plugin),
                None => return Err(fail(format!("plugin {plugin:?} was not found in PATH"))),
            };
            sources.push(SourceConfig {
                plugin,
                args: source.args,
                restrictions: source.restrictions,
                self_names: source.self_names,
                enabled: source.enabled,
                cold: source.cold,
                idle_timeout,
                state_dir: source.state_dir,
                env: source.env,
                secrets: source.secrets,
                config: to_json(toml::Value::Table(source.config)),
                name,
            });
        }
        let mut schedules: Vec<ScheduleConfig> = Vec::new();
        for entry in raw.schedule {
            schedules.push(schedule(entry, &schedules, &sources)?);
        }
        Ok(Config {
            file: None,
            data_dir,
            db,
            sources,
            schedules,
            mcp: mcp(raw.mcp)?,
            audit: AuditConfig {
                log_queries: raw.audit.log_queries,
            },
            embed: match raw.embed.filter(|embed| embed.enabled) {
                Some(embed) => Some(embed_config(embed, &expand)?),
                None => None,
            },
            chunk: chunk_config(raw.chunk)?,
        })
    }
}

/// A positive duration from a number of `unit`s; None when the number is not one.
fn positive(value: f64, unit: f64) -> Option<Duration> {
    Duration::try_from_secs_f64(value * unit)
        .ok()
        .filter(|duration| !duration.is_zero())
}

fn embed_config(raw: RawEmbed, expand: &dyn Fn(&str) -> Result<String>) -> Result<EmbedConfig> {
    let fail = |problem: &str| Error::Config(format!("embed: {problem}"));
    let base_url = raw
        .base_url
        .filter(|url| url.starts_with("http://") || url.starts_with("https://"))
        .ok_or_else(|| fail("base_url must be an http:// or https:// address"))?;
    let model = raw
        .model
        .filter(|model| !model.is_empty())
        .ok_or_else(|| fail("model must name the model the endpoint serves"))?;
    let path = |key: &str, value: Option<String>| -> Result<Option<PathBuf>> {
        let Some(value) = value.filter(|value| !value.is_empty()) else {
            return Ok(None);
        };
        let path = PathBuf::from(expand(&value)?);
        if !path.is_absolute() {
            return Err(fail(&format!(
                "{key} must be an absolute path, not {}",
                path.display()
            )));
        }
        Ok(Some(path))
    };
    if !(1..=2048).contains(&raw.batch_size) {
        return Err(fail("batch_size must be between 1 and 2048"));
    }
    // Parallel requests are not built; one request at a time keeps NFR5 simple to hold.
    if raw.concurrency != 1 {
        return Err(fail(
            "concurrency must be 1; parallel requests are not built",
        ));
    }
    if let Some(restriction) = raw
        .clearances
        .iter()
        .find(|restriction| *restriction != "*" && !is_restriction_name(restriction))
    {
        return Err(fail(&format!(
            "{restriction:?} in clearances is not a restriction name or *"
        )));
    }
    let max_runtime = match raw.max_runtime_minutes {
        0.0 => None,
        minutes => Some(positive(minutes, 60.0).ok_or_else(|| {
            fail("max_runtime_minutes must be 0 (no limit) or a positive number of minutes")
        })?),
    };
    Ok(EmbedConfig {
        api_key_file: path("api_key_file", raw.api_key_file)?,
        ca_file: path("ca_file", raw.ca_file)?,
        base_url: base_url.trim_end_matches('/').to_string(),
        model,
        query_prefix: raw.query_prefix,
        doc_prefix: raw.doc_prefix,
        dim: raw.dim,
        batch_size: raw.batch_size,
        concurrency: raw.concurrency,
        requests_per_minute: raw.requests_per_minute,
        max_runtime,
        timeout: positive(raw.timeout_seconds, 1.0)
            .ok_or_else(|| fail("timeout_seconds must be a positive number of seconds"))?,
        query_timeout: positive(raw.query_timeout_ms, 0.001)
            .ok_or_else(|| fail("query_timeout_ms must be a positive number of milliseconds"))?,
        index_idle: positive(raw.index_idle_minutes, 60.0)
            .ok_or_else(|| fail("index_idle_minutes must be a positive number of minutes"))?,
        clearances: raw.clearances,
    })
}

fn chunk_config(raw: RawChunk) -> Result<ChunkConfig> {
    // A chunk must hold at least one ordinary message besides its header.
    if raw.max_chars < 100 {
        return Err(Error::Config(
            "chunk.max_chars must be at least 100".to_string(),
        ));
    }
    Ok(ChunkConfig {
        session_gap: positive(raw.session_gap_minutes, 60.0).ok_or_else(|| {
            Error::Config(
                "chunk.session_gap_minutes must be a positive number of minutes".to_string(),
            )
        })?,
        max_chars: raw.max_chars,
    })
}

fn mcp(raw: RawMcp) -> Result<McpConfig> {
    let mut scopes: Vec<ScopeConfig> = Vec::new();
    for scope in raw.scope {
        let name = scope.name;
        let fail = |problem: String| Error::Config(format!("mcp.scope {name:?}: {problem}"));
        if !is_restriction_name(&name) {
            return Err(fail(
                "a scope name uses at most 32 lowercase letters, digits, - and _".to_string(),
            ));
        }
        if scopes.iter().any(|other| other.name == name) {
            return Err(fail("the name is used more than once".to_string()));
        }
        if let Some(restriction) = scope
            .clearances
            .iter()
            .find(|restriction| *restriction != "*" && !is_restriction_name(restriction))
        {
            return Err(fail(format!(
                "{restriction:?} is not a restriction name (at most 32 lowercase letters, digits, - and _) or *"
            )));
        }
        let token_sha256 = match &scope.token_sha256 {
            None => None,
            Some(hex) => Some(sha256_hex(hex).ok_or_else(|| {
                fail(
                    "token_sha256 must be 64 hexadecimal digits, as `msgarc token new` prints them"
                        .to_string(),
                )
            })?),
        };
        if token_sha256.is_some()
            && scopes
                .iter()
                .any(|other| other.token_sha256 == token_sha256)
        {
            return Err(fail(
                "token_sha256 is the same as that of another scope".to_string(),
            ));
        }
        scopes.push(ScopeConfig {
            name,
            clearances: scope.clearances,
            token_sha256,
            show_addresses: scope.show_addresses,
        });
    }
    let known = |key: &str, name: &Option<String>| match name {
        Some(name) if !scopes.iter().any(|scope| &scope.name == name) => Err(Error::Config(
            format!("{key} names the scope {name:?}, which no [[mcp.scope]] defines"),
        )),
        _ => Ok(()),
    };
    known("mcp.stdio.default_scope", &raw.stdio.default_scope)?;
    let http = match raw.http.filter(|http| http.enabled) {
        None => None,
        Some(http) => {
            known(
                "mcp.http.anonymous_loopback_scope",
                &http.anonymous_loopback_scope,
            )?;
            let bind: std::net::SocketAddr = http.bind.parse().map_err(|_| {
                Error::Config(format!(
                    "mcp.http.bind {:?} is not an address and port such as 127.0.0.1:7801",
                    http.bind
                ))
            })?;
            if http.anonymous_loopback_scope.is_some() && !bind.ip().is_loopback() {
                return Err(Error::Config(
                    "mcp.http.anonymous_loopback_scope requires a loopback bind address"
                        .to_string(),
                ));
            }
            // R19: without a token nothing could call over HTTP, or everything could.
            if http.anonymous_loopback_scope.is_none()
                && scopes.iter().all(|scope| scope.token_sha256.is_none())
            {
                return Err(Error::Config(
                    "mcp.http is enabled but no [[mcp.scope]] has a token_sha256; create one with `msgarc token new --scope NAME`".to_string(),
                ));
            }
            Some(HttpConfig {
                bind,
                anonymous_loopback_scope: http.anonymous_loopback_scope,
                allowed_hosts: http.allowed_hosts,
            })
        }
    };
    Ok(McpConfig {
        http,
        stdio_default_scope: raw.stdio.default_scope,
        scopes,
    })
}

/// 64 hexadecimal digits, either case.
fn sha256_hex(text: &str) -> Option<[u8; 32]> {
    let bytes = text.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let digit = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let mut out = [0; 32];
    for (i, pair) in bytes.chunks(2).enumerate() {
        out[i] = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    Some(out)
}

fn schedule(
    raw: RawSchedule,
    earlier: &[ScheduleConfig],
    sources: &[SourceConfig],
) -> Result<ScheduleConfig> {
    let name = raw.name;
    if name.is_empty() {
        return Err(Error::Config(
            "a schedule entry has an empty name".to_string(),
        ));
    }
    let fail = |problem: String| Error::Config(format!("schedule {name:?}: {problem}"));
    if earlier.iter().any(|other| other.name == name) {
        return Err(fail("the name is used more than once".to_string()));
    }
    let when = match (&raw.at, raw.every_minutes) {
        (Some(at), None) => {
            if at.is_empty() {
                return Err(fail("at must list at least one time".to_string()));
            }
            let times = at
                .iter()
                .map(|text| {
                    local_time(text).ok_or_else(|| {
                        fail(format!("{text:?} is not a time of day (HH:MM or HH:MM:SS)"))
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            When::At(times)
        }
        (None, Some(minutes)) => {
            // Multiplied after the conversion, as `retry_after_minutes`. The scheduler counts in
            // milliseconds of an i64.
            let every = Duration::try_from_secs_f64(minutes)
                .ok()
                .and_then(|minutes| minutes.checked_mul(60))
                .filter(|every| i64::try_from(every.as_millis()).is_ok());
            match every {
                Some(every) if every >= Duration::from_secs(60) => When::Every(every),
                None if minutes > 1.0 => {
                    return Err(fail(format!(
                        "every_minutes is too large: at most {} minutes",
                        i64::MAX / 60_000
                    )));
                }
                _ => {
                    return Err(fail(
                        "every_minutes must be a number of minutes, 1 or more".to_string(),
                    ));
                }
            }
        }
        _ => {
            return Err(fail(
                "exactly one of at or every_minutes must be set".to_string(),
            ));
        }
    };
    let mut stages = Vec::new();
    for stage in &raw.stages {
        match stage.as_str() {
            "ingest" => stages.push(Stage::Ingest),
            "index" => stages.push(Stage::Index),
            "embed" => stages.push(Stage::Embed),
            other => {
                return Err(fail(format!(
                    "{other:?} is not a stage (ingest, index, embed)"
                )));
            }
        }
    }
    if raw.stages.is_empty() {
        return Err(fail("stages must list at least one stage".to_string()));
    }
    stages.sort_by_key(|stage| *stage as u8);
    stages.dedup();
    if let Some(source) = &raw.source {
        if !sources.iter().any(|known| &known.name == source) {
            return Err(fail(format!("there is no source named {source:?}")));
        }
        if !stages.contains(&Stage::Ingest) {
            return Err(fail(
                "source is set, so stages must list ingest".to_string(),
            ));
        }
    }
    // Multiplied after the conversion: the f64 product of a number of minutes near the bound rounds
    // past the range of seconds.
    let retry_after = match Duration::try_from_secs_f64(raw.retry_after_minutes)
        .map(|minutes| minutes.checked_mul(60))
    {
        Ok(Some(retry)) if !retry.is_zero() => retry,
        Ok(None) | Err(_) if raw.retry_after_minutes > 0.0 => {
            return Err(fail(format!(
                "retry_after_minutes is too large: at most {} minutes",
                u64::MAX / 60
            )));
        }
        _ => {
            return Err(fail(
                "retry_after_minutes must be a positive number of minutes".to_string(),
            ));
        }
    };
    Ok(ScheduleConfig {
        name,
        when,
        source: raw.source,
        stages,
        retry_after,
    })
}

/// `HH:MM` or `HH:MM:SS`, two digits each, on a 24-hour clock.
fn local_time(text: &str) -> Option<jiff::civil::Time> {
    let parts: Vec<&str> = text.split(':').collect();
    if !(2..=3).contains(&parts.len())
        || parts
            .iter()
            .any(|part| part.len() != 2 || !part.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let number = |i: usize| parts.get(i).map_or(Some(0), |part| part.parse::<i8>().ok());
    jiff::civil::Time::new(number(0)?, number(1)?, number(2)?, 0).ok()
}

/// A rooted path is taken as written, a relative path with a separator is relative to the data folder,
/// and a bare name is looked up in PATH.
fn resolve_plugin(
    plugin: &str,
    data_dir: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<PathBuf> {
    let path = Path::new(plugin);
    if path.has_root() || path.is_absolute() {
        Some(path.to_path_buf())
    } else if plugin.contains(std::path::is_separator) {
        Some(data_dir.join(path))
    } else {
        platform::find_in_path(plugin, env)
    }
}

fn to_json(value: toml::Value) -> serde_json::Value {
    match value {
        toml::Value::String(text) => text.into(),
        toml::Value::Integer(number) => number.into(),
        toml::Value::Float(number) => number.into(),
        toml::Value::Boolean(flag) => flag.into(),
        toml::Value::Datetime(datetime) => datetime.to_string().into(),
        toml::Value::Array(items) => items.into_iter().map(to_json).collect(),
        toml::Value::Table(table) => table
            .into_iter()
            .map(|(key, value)| (key, to_json(value)))
            .collect(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::platform::testing::root;

    /// A configured source with `restrictions` and nothing else of note.
    pub(crate) fn source(name: &str, restrictions: &[&str]) -> SourceConfig {
        SourceConfig {
            name: name.to_string(),
            plugin: "/p".into(),
            args: vec![],
            restrictions: restrictions
                .iter()
                .map(|restriction| restriction.to_string())
                .collect(),
            self_names: vec![],
            enabled: true,
            cold: false,
            idle_timeout: Duration::from_secs(60),
            state_dir: None,
            env: vec![],
            secrets: vec![],
            config: serde_json::json!({}),
        }
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn parse(text: &str) -> Result<Config> {
        Config::parse(text, &no_env)
    }

    fn config_error(text: &str) -> String {
        match parse(text) {
            Err(Error::Config(message)) => message,
            other => panic!("expected a configuration error, got {other:?}"),
        }
    }

    /// Storage paths must be absolute.
    const BASE: &str = concat!("[storage]\ndata_dir = '", root!(), "/data/msgarc'\n");

    fn abs(path: &str) -> PathBuf {
        PathBuf::from(format!("{}{path}", root!()))
    }

    #[test]
    fn storage_paths_and_defaults() {
        let config = parse(BASE).unwrap();
        assert_eq!(config.data_dir, abs("/data/msgarc"));
        assert_eq!(config.db, abs("/data/msgarc/archive.db"));
        assert!(config.sources.is_empty());

        let config = parse(&format!("{BASE}db = '{}/fast/archive.db'\n", root!())).unwrap();
        assert_eq!(config.db, abs("/fast/archive.db"));
    }

    #[test]
    fn a_source_with_every_key() {
        let text = format!(
            "{BASE}
[[source]]
name = 'chat-main'
plugin = '/opt/plugins/export'
args = ['--fast']
restrictions = ['corp', 'hr_2']
self_names = ['홍길동', 'Gildong HONG']
enabled = false
cold = true
idle_timeout_minutes = 0.5
state_dir = 'C:\\Tools\\state'
env = ['SSH_AUTH_SOCK']
secrets = ['MSGARC_IMAP_PASSWORD']
[source.config]
path = '\\\\nas\\exports\\chat'
depth = 3
nested = {{ on = true, names = ['a'] }}
"
        );
        let source = &parse(&text).unwrap().sources[0];
        assert_eq!(source.name, "chat-main");
        assert_eq!(source.plugin, PathBuf::from("/opt/plugins/export"));
        assert_eq!(source.args, ["--fast"]);
        assert_eq!(source.restrictions, ["corp", "hr_2"]);
        assert_eq!(source.self_names, ["홍길동", "Gildong HONG"], "as written");
        assert!(!source.enabled);
        assert!(source.cold);
        assert_eq!(source.idle_timeout, Duration::from_secs(30));
        assert_eq!(source.state_dir.as_deref(), Some(r"C:\Tools\state"));
        assert_eq!(source.env, ["SSH_AUTH_SOCK"]);
        assert_eq!(source.secrets, ["MSGARC_IMAP_PASSWORD"]);
        assert_eq!(
            source.config,
            serde_json::json!({"path": r"\\nas\exports\chat", "depth": 3, "nested": {"on": true, "names": ["a"]}})
        );
    }

    #[test]
    fn source_defaults() {
        let source = &parse(&format!("{BASE}[[source]]\nname = 's'\nplugin = '/p'\n"))
            .unwrap()
            .sources[0];
        assert!(source.enabled && !source.cold);
        assert_eq!(source.idle_timeout, Duration::from_secs(600));
        assert_eq!(source.state_dir, None);
        assert_eq!(source.config, serde_json::json!({}));
        assert!(source.args.is_empty() && source.restrictions.is_empty() && source.env.is_empty());
        assert!(source.self_names.is_empty() && source.secrets.is_empty());
    }

    #[test]
    fn a_secret_is_a_name_that_no_plugin_receives_in_its_environment() {
        let text = |lists: &str| format!("{BASE}[[source]]\nname = 's'\nplugin = '/p'\n{lists}\n");
        let refused = |lists: &str| {
            let message = config_error(&text(lists));
            message
                .strip_prefix("source \"s\": ")
                .unwrap_or_else(|| panic!("{lists}: {message}"))
                .to_string()
        };
        for name in ["''", "'A=B'", "\"A\\u0000B\""] {
            assert_eq!(
                refused(&format!("secrets = ['B', {name}]")),
                "name 2 in secrets is not a variable name (not empty, no = and no NUL character)",
                "{name}"
            );
        }
        for (name, every) in [
            ("'PATH'", "PATH"),
            ("'path'", "PATH"),
            ("'PYTHONUTF8'", "PYTHONUTF8"),
            ("'PythonUtf8'", "PYTHONUTF8"),
        ] {
            assert_eq!(
                refused(&format!("secrets = [{name}]")),
                format!(
                    "name 1 in secrets is {every}, a variable that every plugin receives; it cannot be a secret"
                ),
                "{name}"
            );
        }
        for secret in ["MSGARC_IMAP_PASSWORD", "msgarc_imap_password"] {
            assert_eq!(
                refused(&format!(
                    "env = ['MSGARC_IMAP_PASSWORD']\nsecrets = ['{secret}']"
                )),
                "name 1 in env and name 1 in secrets name the same variable; list a secret in secrets only",
                "{secret}"
            );
        }
        for (names, first, second) in [("'A', 'a'", 1, 2), ("'B', 'C', 'B'", 1, 3)] {
            assert_eq!(
                refused(&format!("secrets = [{names}]")),
                format!(
                    "names {first} and {second} in secrets name the same variable; list it once"
                ),
                "{names}"
            );
        }
        let source = &parse(&text("env = ['HTTPS_PROXY']\nsecrets = ['JIRA_TOKEN']"))
            .unwrap()
            .sources[0];
        assert_eq!(source.env, ["HTTPS_PROXY"]);
        assert_eq!(source.secrets, ["JIRA_TOKEN"]);
    }

    #[test]
    fn a_value_written_in_secrets_is_in_no_message() {
        // As a user might paste a token in place of the name of its variable; built here so that
        // no literal of the repository looks like a credential.
        let value = ["dG9r", "ZW5f", "dmFs", "dWVf", "MTIz"].concat();
        let upper = value.to_uppercase();
        let text = |lists: &str| format!("{BASE}[[source]]\nname = 's'\nplugin = '/p'\n{lists}\n");
        for (lists, expected) in [
            (
                format!("secrets = ['{value}==']"),
                "name 1 in secrets is not a variable name (not empty, no = and no NUL character)",
            ),
            (
                format!("secrets = ['pythonutf8', '{value}==']"),
                "name 1 in secrets is PYTHONUTF8, a variable that every plugin receives; it cannot be a secret",
            ),
            (
                format!("secrets = ['A', '{value}', '{upper}']"),
                "names 2 and 3 in secrets name the same variable; list it once",
            ),
            (
                format!("env = ['HTTPS_PROXY', '{value}']\nsecrets = ['{upper}']"),
                "name 2 in env and name 1 in secrets name the same variable; list a secret in secrets only",
            ),
        ] {
            let message = config_error(&text(&lists));
            assert!(
                !message.contains(&value) && !message.contains(&upper),
                "{lists}: {message}"
            );
            assert_eq!(message, format!("source \"s\": {expected}"), "{lists}");
        }
    }

    #[test]
    fn self_names_is_a_list_of_names_and_anything_else_is_refused_by_name_and_line() {
        let text = |value: &str| {
            format!("{BASE}[[source]]\nname = 's'\nplugin = '/p'\nself_names = {value}\n")
        };
        assert_eq!(
            parse(&text("['나', 'Me']"))
                .map(|config| config.sources[0].self_names.clone())
                .map_err(|error| error.to_string()),
            Ok(vec!["나".to_string(), "Me".to_string()])
        );
        for value in [
            "'나'",
            "[1]",
            "['나', ['Me']]",
            "{ name = '나' }",
            "['']",
            "['나', '']",
            "[' ']",
            "['\u{200B}']",
        ] {
            let message = config_error(&text(value));
            assert!(
                message.contains("self_names") && message.contains("line 6"),
                "{value}: {message}"
            );
        }
    }

    #[test]
    fn a_relative_plugin_with_a_separator_is_resolved_against_the_data_folder() {
        let source = &parse(&format!(
            "{BASE}[[source]]\nname = 's'\nplugin = 'plugins/export'\n"
        ))
        .unwrap()
        .sources[0];
        assert_eq!(source.plugin, abs("/data/msgarc/plugins/export"));
    }

    #[test]
    fn a_bare_plugin_name_is_looked_up_in_path_once() {
        use crate::platform::testing::{executable, not_executable};

        let bin = tempfile::tempdir().unwrap();
        let exe = executable(bin.path(), "my-export");
        not_executable(bin.path(), "not-executable");
        let path = std::env::join_paths([Path::new("/nonexistent"), bin.path()])
            .unwrap()
            .into_string()
            .unwrap();
        let env = |name: &str| (name == "PATH").then(|| path.clone());

        let text = format!("{BASE}[[source]]\nname = 's'\nplugin = 'my-export'\n");
        assert_eq!(Config::parse(&text, &env).unwrap().sources[0].plugin, exe);

        let missing = format!("{BASE}[[source]]\nname = 's'\nplugin = 'not-executable'\n");
        assert!(
            matches!(Config::parse(&missing, &env), Err(Error::Config(m)) if m.contains("not-executable"))
        );
        let disabled = format!("{missing}enabled = false\n");
        assert!(
            Config::parse(&disabled, &env).is_ok(),
            "a disabled source needs no executable"
        );
    }

    #[test]
    fn variables_in_paths_are_expanded() {
        let env = |name: &str| match name {
            "BASE" => Some(format!("{}/mnt/big", root!())),
            "TOOLS" => Some("/opt/tools".to_string()),
            _ => None,
        };
        let text = "[storage]\ndata_dir = '${BASE}/msgarc'\ndb = '${BASE}/db/a.db'\n[[source]]\nname = 's'\nplugin = '${TOOLS}/export'\n[source.config]\npath = '${BASE}/untouched'\n";
        let config = Config::parse(text, &env).unwrap();
        assert_eq!(config.data_dir, abs("/mnt/big/msgarc"));
        assert_eq!(config.db, abs("/mnt/big/db/a.db"));
        assert_eq!(config.sources[0].plugin, PathBuf::from("/opt/tools/export"));
        assert_eq!(
            config.sources[0].config["path"], "${BASE}/untouched",
            "plugin configuration is passed verbatim"
        );
        assert!(config_error("[storage]\ndata_dir = '${NOPE}/x'\n").contains("NOPE"));
    }

    #[test]
    fn the_example_of_the_design_loads() {
        let design = include_str!("../../../docs/design/overview.md");
        let start = design
            .find("```toml\n[storage]")
            .expect("the configuration example")
            + "```toml\n".len();
        let example = &design[start..start + design[start..].find("```").unwrap()];
        let env = |name: &str| {
            (name == "LOCALAPPDATA").then(|| format!("{}/home/me/AppData/Local", root!()))
        };
        let example = example
            .replace("%LOCALAPPDATA%", "${LOCALAPPDATA}")
            .replacen("<hex>", TOKEN_A, 1)
            .replacen("<hex>", TOKEN_B, 1);
        let config = Config::parse(&example, &env).unwrap();
        assert_eq!(config.sources.len(), 1);
        assert_eq!(config.sources[0].name, "chat-main");
        assert_eq!(config.sources[0].restrictions, ["corp"]);
        assert_eq!(config.sources[0].self_names, ["홍길동"]);
        assert_eq!(config.sources[0].config["path"], r"\\nas\exports\chat");
        assert_eq!(config.mcp.scopes.len(), 2);
        assert_eq!(config.mcp.stdio_default_scope.as_deref(), Some("cloud"));
    }

    #[test]
    fn mistakes_are_reported() {
        assert!(
            config_error("[storage\n").contains("line"),
            "syntax errors carry a position"
        );
        assert!(
            config_error(&format!("{BASE}colour = 1\n")).contains("colour"),
            "unknown key in a known table"
        );
        assert!(config_error(&format!("{BASE}[[source]]\nname = 's'\n")).contains("plugin"));
        assert!(
            config_error(&format!(
                "{BASE}[[source]]\nname = 's'\nplugin = '/p'\nplugn = 1\n"
            ))
            .contains("plugn")
        );
        let twice = format!(
            "{BASE}[[source]]\nname = 's'\nplugin = '/p'\n[[source]]\nname = 's'\nplugin = '/q'\n"
        );
        assert!(config_error(&twice).contains("more than once"));
        for name in ["", "../up", "a/b", "a\\b", "C:x", ".hidden", "dot.", " pad"] {
            let text = format!("{BASE}[[source]]\nname = '{name}'\nplugin = '/p'\n");
            assert!(config_error(&text).contains("folder name"), "{name:?}");
        }
        let korean = format!("{BASE}[[source]]\nname = '회사 메신저-2'\nplugin = '/p'\n");
        assert!(parse(&korean).is_ok());
        let restriction =
            format!("{BASE}[[source]]\nname = 's'\nplugin = '/p'\nrestrictions = ['Corp']\n");
        assert!(config_error(&restriction).contains("Corp"));
        let timeout =
            format!("{BASE}[[source]]\nname = 's'\nplugin = '/p'\nidle_timeout_minutes = 0\n");
        assert!(config_error(&timeout).contains("idle_timeout_minutes"));
    }

    #[test]
    fn an_unknown_top_level_key_is_refused_by_name() {
        // Ignored, each would leave its sources, schedule or embedding out without a word.
        for (text, key) in [
            (
                format!("{BASE}[[sources]]\nname = 's'\nplugin = '/p'\n"),
                "sources",
            ),
            (
                format!("{BASE}[schedules]\nname = 'n'\nat = ['02:30']\n"),
                "schedules",
            ),
            (
                format!("{BASE}[embedding]\nbase_url = 'http://127.0.0.1:8080/v1'\n"),
                "embedding",
            ),
            (format!("db = '{}/a.db'\n{BASE}", root!()), "db"),
        ] {
            let parsed = parse(&text);
            assert!(
                matches!(&parsed, Err(Error::Config(message)) if message.contains(&format!("`{key}`"))),
                "{key}: {:?}",
                parsed.map(|_| ())
            );
        }
    }

    #[test]
    fn a_key_unknown_in_any_table_is_refused_by_name_and_line_and_the_plugins_table_takes_any() {
        for (text, key, line) in [
            (
                format!("{BASE}[[schedule]]\nname = 'n'\nat = ['02:30']\natx = 1\n"),
                "atx",
                6,
            ),
            (
                format!("{BASE}[[mcp.scope]]\nname = 'cloud'\nclearance = []\n"),
                "clearance",
                5,
            ),
            (format!("{BASE}[storage.extra]\nx = 1\n"), "extra", 3),
            (format!("{BASE}[Embed]\nbase_url = 'x'\n"), "Embed", 3),
            (
                format!("{BASE}[[Source]]\nname = 's'\nplugin = '/p'\n"),
                "Source",
                3,
            ),
        ] {
            let message = config_error(&text);
            assert!(
                message.contains(&format!("`{key}`")) && message.contains(&format!("line {line}")),
                "{key}: {message}"
            );
        }
        assert!(
            config_error(&format!("source = 's'\n{BASE}")).contains("line 1"),
            "a known key of the wrong type"
        );
        let plugin = format!(
            "{BASE}[[source]]\nname = 's'\nplugin = '/p'\n[source.config]\nanything = 1\n[source.config.deeper]\nx = 2\n"
        );
        assert_eq!(
            parse(&plugin).unwrap().sources[0].config,
            serde_json::json!({"anything": 1, "deeper": {"x": 2}})
        );
    }

    #[test]
    fn an_idle_timeout_must_be_a_positive_duration_that_fits() {
        for value in ["-1", "1e300", "nan", "inf", "'ten'"] {
            let text = format!(
                "{BASE}[[source]]\nname = 's'\nplugin = '/p'\nidle_timeout_minutes = {value}\n"
            );
            assert!(matches!(parse(&text), Err(Error::Config(_))), "{value}");
        }
        let week =
            format!("{BASE}[[source]]\nname = 's'\nplugin = '/p'\nidle_timeout_minutes = 10080\n");
        assert_eq!(
            parse(&week).unwrap().sources[0].idle_timeout,
            Duration::from_secs(10080 * 60)
        );
    }

    #[test]
    fn storage_paths_must_be_absolute() {
        // A relative path would be resolved against whatever folder msgarc happens to start in, and a
        // relative plugin path inside it against the plugin's own working folder.
        assert!(config_error("[storage]\ndata_dir = 'data'\n").contains("absolute"));
        assert!(config_error(&format!("{BASE}db = 'archive.db'\n")).contains("absolute"));
        assert!(config_error("[storage]\ndata_dir = './data'\n").contains("data_dir"));
    }

    #[test]
    fn a_byte_order_mark_at_the_start_is_accepted() {
        let config = parse(&format!("\u{FEFF}{BASE}")).unwrap();
        assert_eq!(config.data_dir, abs("/data/msgarc"));
    }

    #[test]
    fn schedule_entries() {
        let text = format!(
            "{BASE}[[schedule]]\nname = 'nightly'\nat = ['02:30', '13:05:09']\nstages = ['index', 'embed', 'ingest']\nretry_after_minutes = 0.5\n[[schedule]]\nname = 'all'\nat = ['23:59']\n"
        );
        let config = parse(&text).unwrap();
        let nightly = &config.schedules[0];
        assert_eq!(nightly.name, "nightly");
        assert_eq!(
            nightly.when,
            When::At(vec![
                jiff::civil::Time::constant(2, 30, 0, 0),
                jiff::civil::Time::constant(13, 5, 9, 0)
            ])
        );
        assert_eq!(nightly.source, None);
        assert_eq!(
            nightly.stages,
            [Stage::Ingest, Stage::Index, Stage::Embed],
            "pipeline order"
        );
        assert_eq!(nightly.retry_after, Duration::from_secs(30));
        let all = &config.schedules[1];
        assert_eq!(all.stages, [Stage::Ingest, Stage::Index, Stage::Embed]);
        assert_eq!(all.retry_after, Duration::from_secs(30 * 60));
        assert!(
            parse(BASE).unwrap().schedules.is_empty(),
            "no entry, no schedule"
        );
    }

    #[test]
    fn a_schedule_entry_with_an_interval_and_a_source() {
        let text = format!(
            "{BASE}[[source]]\nname = 'mail'\nplugin = '/p'\n[[schedule]]\nname = 'poll'\nevery_minutes = 15\nsource = 'mail'\nstages = ['ingest', 'index']\n[[schedule]]\nname = 'often'\nevery_minutes = 1.5\n"
        );
        let config = parse(&text).unwrap();
        let poll = &config.schedules[0];
        assert_eq!(poll.when, When::Every(Duration::from_secs(15 * 60)));
        assert_eq!(poll.source.as_deref(), Some("mail"));
        assert_eq!(poll.stages, [Stage::Ingest, Stage::Index]);
        let often = &config.schedules[1];
        assert_eq!(often.when, When::Every(Duration::from_secs(90)));
        assert_eq!(often.source, None, "every enabled source");
    }

    #[test]
    fn interval_and_source_mistakes_are_reported() {
        let entry = |keys: &str| {
            format!(
                "{BASE}[[source]]\nname = 'mail'\nplugin = '/p'\n[[schedule]]\nname = 'n'\n{keys}\n"
            )
        };
        for (keys, expected) in [
            ("stages = ['index']", "at or every_minutes"),
            ("at = ['02:30']\nevery_minutes = 15", "at or every_minutes"),
            ("every_minutes = 0", "every_minutes"),
            ("every_minutes = 0.5", "every_minutes"),
            ("every_minutes = -5", "every_minutes"),
            ("every_minutes = nan", "every_minutes"),
            ("every_minutes = 0.5", "1 or more"),
            ("every_minutes = inf", "every_minutes is too large"),
            ("every_minutes = 1e17", "every_minutes is too large"),
            ("every_minutes = 1e300", "every_minutes is too large"),
            ("every_minutes = 15\nsource = 'chat'", "chat"),
            (
                "every_minutes = 15\nsource = 'mail'\nstages = ['index']",
                "ingest",
            ),
        ] {
            let message = config_error(&entry(keys));
            assert!(message.contains(expected), "{keys}: {message}");
        }
        // The smallest interval is one minute, and the largest one whose milliseconds an i64 holds.
        assert!(parse(&entry("every_minutes = 1")).is_ok());
        let largest = i64::MAX / 60_000;
        assert!(parse(&entry(&format!("every_minutes = {largest}"))).is_ok());
        let message = config_error(&entry(&format!("every_minutes = {}", largest + 1)));
        assert!(
            message.contains(&format!("at most {largest} minutes")),
            "{message}"
        );
    }

    #[test]
    fn schedule_mistakes_are_reported() {
        let entry = |keys: &str| format!("{BASE}[[schedule]]\nname = 'n'\n{keys}\n");
        for (keys, expected) in [
            ("at = []", "at"),
            ("at = ['2:30']", "2:30"),
            ("at = ['24:00']", "24:00"),
            ("at = ['02:60']", "02:60"),
            ("at = ['02:30:00.5']", "02:30:00.5"),
            ("at = ['02:30']\nstages = ['fetch']", "fetch"),
            ("at = ['02:30']\nstages = []", "stages"),
            (
                "at = ['02:30']\nretry_after_minutes = 0",
                "retry_after_minutes",
            ),
            ("at = ['02:30']\ncron = '* * *'", "cron"),
        ] {
            let message = config_error(&entry(keys));
            assert!(message.contains(expected), "{keys}: {message}");
        }
        let twice = format!(
            "{}[[schedule]]\nname = 'n'\nat = ['03:00']\n",
            entry("at = ['02:30']")
        );
        assert!(config_error(&twice).contains("more than once"));
        assert!(
            config_error(&format!("{BASE}[[schedule]]\nname = ''\nat = ['02:30']\n"))
                .contains("name")
        );
    }

    #[test]
    fn a_retry_wait_past_its_bound_is_refused_as_too_large() {
        let entry = |minutes: &str| {
            format!(
                "{BASE}[[schedule]]\nname = 'n'\nat = ['02:30']\nretry_after_minutes = {minutes}\n"
            )
        };
        let bound = u64::MAX / 60;
        for minutes in ["3.1e17", "1e300", "inf"] {
            let message = config_error(&entry(minutes));
            assert!(
                message.contains(&format!(
                    "retry_after_minutes is too large: at most {bound} minutes"
                )),
                "{minutes}: {message}"
            );
        }
        for minutes in ["0", "-1", "-inf", "nan", "1e-12"] {
            let message = config_error(&entry(minutes));
            assert!(
                message.contains("retry_after_minutes must be a positive number of minutes"),
                "{minutes}: {message}"
            );
        }
        let largest =
            parse(&entry(&bound.to_string())).map(|config| config.schedules[0].retry_after);
        // The bound in minutes, as the f64 that it is read as.
        assert_eq!(
            largest.map_err(|error| error.to_string()),
            Ok(Duration::from_secs((bound as f64 as u64) * 60))
        );
    }

    const TOKEN_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const TOKEN_B: &str = "0123456789ABCDEFabcdef0123456789abcdef0123456789abcdef0123456789";

    #[test]
    fn mcp_sections_with_every_key() {
        let text = format!(
            "{BASE}[mcp.http]\nbind = '192.168.0.5:7900'\nallowed_hosts = ['nas.local']\n[mcp.stdio]\ndefault_scope = 'cloud'\n[[mcp.scope]]\nname = 'cloud'\nclearances = []\ntoken_sha256 = '{TOKEN_A}'\n[[mcp.scope]]\nname = 'internal'\nclearances = ['corp', '*']\ntoken_sha256 = '{TOKEN_B}'\n[audit]\nlog_queries = true\n"
        );
        let config = parse(&text).unwrap();
        let http = config.mcp.http.as_ref().unwrap();
        assert_eq!(http.bind, "192.168.0.5:7900".parse().unwrap());
        assert_eq!(http.allowed_hosts, ["nas.local"]);
        assert_eq!(http.anonymous_loopback_scope, None);
        assert_eq!(config.mcp.stdio_default_scope.as_deref(), Some("cloud"));
        let [cloud, internal] = &config.mcp.scopes[..] else {
            panic!("two scopes")
        };
        assert_eq!(cloud.token_sha256, Some([0xaa; 32]));
        assert_eq!(internal.token_sha256.unwrap()[..3], [0x01, 0x23, 0x45]);
        assert!(!cloud.allows("corp") && internal.allows("corp") && internal.allows("later"));
        assert!(config.audit.log_queries);
    }

    #[test]
    fn mcp_defaults() {
        let config = parse(BASE).unwrap();
        assert_eq!(config.mcp, McpConfig::default(), "no HTTP, no scope");
        assert!(!config.audit.log_queries);
        let text = format!(
            "{BASE}[mcp.http]\nanonymous_loopback_scope = 'me'\n[[mcp.scope]]\nname = 'me'\n"
        );
        let config = parse(&text).unwrap();
        let http = config.mcp.http.unwrap();
        assert_eq!(http.bind, "127.0.0.1:7801".parse().unwrap(), "D9");
        assert_eq!(
            config.mcp.scopes[0].clearances,
            Vec::<String>::new(),
            "a scope allows no restriction unless it says so"
        );
        let off = format!("{BASE}[mcp.http]\nenabled = false\n");
        assert_eq!(
            parse(&off).unwrap().mcp.http,
            None,
            "a disabled transport needs no token"
        );
    }

    #[test]
    fn r19_http_without_a_token_or_anonymous_loopback_is_refused() {
        let scope = "[[mcp.scope]]\nname = 'cloud'\n";
        let message = config_error(&format!("{BASE}[mcp.http]\n{scope}"));
        assert!(message.contains("token_sha256"), "{message}");
        let message = config_error(&format!(
            "{BASE}[mcp.http]\nbind = '0.0.0.0:7801'\nanonymous_loopback_scope = 'cloud'\n{scope}"
        ));
        assert!(message.contains("loopback"), "{message}");
        let ipv6 = format!(
            "{BASE}[mcp.http]\nbind = '[::1]:7801'\nanonymous_loopback_scope = 'cloud'\n{scope}"
        );
        assert!(parse(&ipv6).is_ok());
    }

    #[test]
    fn mcp_mistakes_are_reported() {
        let scope = |keys: &str| format!("{BASE}[[mcp.scope]]\nname = 'cloud'\n{keys}\n");
        for (text, expected) in [
            (scope("token_sha256 = 'abc'"), "64 hexadecimal"),
            (
                scope(&format!("token_sha256 = '{}g'", &TOKEN_A[1..])),
                "64 hexadecimal",
            ),
            (scope("clearances = ['Corp']"), "Corp"),
            (scope("allow = []"), "allow"),
            (
                format!("{BASE}[[mcp.scope]]\nname = 'Cloud'\n"),
                "scope name",
            ),
            (
                format!("{}[[mcp.scope]]\nname = 'cloud'\n", scope("")),
                "more than once",
            ),
            (
                format!(
                    "{}[[mcp.scope]]\nname = 'other'\ntoken_sha256 = '{}'\n",
                    scope(&format!("token_sha256 = '{TOKEN_A}'")),
                    TOKEN_A.to_uppercase()
                ),
                "another scope",
            ),
            (
                format!("{}[mcp.stdio]\ndefault_scope = 'nope'\n", scope("")),
                "nope",
            ),
            (
                format!(
                    "{}[mcp.http]\nanonymous_loopback_scope = 'nope'\n",
                    scope("")
                ),
                "nope",
            ),
            (
                format!(
                    "{}[mcp.http]\nbind = 'localhost'\n",
                    scope(&format!("token_sha256 = '{TOKEN_A}'"))
                ),
                "mcp.http.bind",
            ),
            (format!("{BASE}[mcp.http]\nport = 1\n"), "port"),
            (format!("{BASE}[audit]\nlog_query = true\n"), "log_query"),
        ] {
            let message = config_error(&text);
            assert!(message.contains(expected), "{text}: {message}");
        }
    }

    #[test]
    fn embed_and_chunk_sections_with_every_key() {
        let text = format!(
            "{BASE}[chunk]\nsession_gap_minutes = 45\nmax_chars = 900\n[embed]\nenabled = true\nbase_url = 'https://embed.example.com/v1'\nmodel = 'qwen3-embedding-0.6b'\napi_key_file = '{root}/keys/embed'\nca_file = '{root}/keys/ca.pem'\nquery_prefix = 'Instruct: find\\nQuery: '\ndoc_prefix = ''\ndim = 512\nbatch_size = 8\nconcurrency = 1\nrequests_per_minute = 30\nmax_runtime_minutes = 90\ntimeout_seconds = 20\nquery_timeout_ms = 1500\nindex_idle_minutes = 5\nclearances = ['corp']\n",
            root = root!()
        );
        let config = parse(&text).unwrap();
        let embed = config.embed.unwrap();
        assert_eq!(embed.base_url, "https://embed.example.com/v1");
        assert_eq!(embed.model, "qwen3-embedding-0.6b");
        assert_eq!(embed.api_key_file, Some(abs("/keys/embed")));
        assert_eq!(embed.ca_file, Some(abs("/keys/ca.pem")));
        assert_eq!(
            embed.query_prefix, r"Instruct: find\nQuery: ",
            "a TOML literal string keeps the backslash"
        );
        assert_eq!(
            (
                embed.dim,
                embed.batch_size,
                embed.concurrency,
                embed.requests_per_minute
            ),
            (512, 8, 1, 30)
        );
        assert_eq!(embed.max_runtime, Some(Duration::from_secs(90 * 60)));
        assert_eq!(embed.timeout, Duration::from_secs(20));
        assert_eq!(embed.query_timeout, Duration::from_millis(1500));
        assert_eq!(embed.index_idle, Duration::from_secs(300));
        assert_eq!(embed.clearances, ["corp"]);
        assert_eq!(
            config.chunk,
            ChunkConfig {
                session_gap: Duration::from_secs(45 * 60),
                max_chars: 900
            }
        );
    }

    #[test]
    fn embedding_is_off_unless_the_configuration_turns_it_on() {
        let config = parse(BASE).unwrap();
        assert_eq!(config.embed, None, "R23: no [embed], no embedding");
        assert_eq!(
            config.chunk,
            ChunkConfig {
                session_gap: Duration::from_secs(30 * 60),
                max_chars: 1200
            }
        );
        let off = format!("{BASE}[embed]\nenabled = false\nbase_url = 'nonsense'\n");
        assert_eq!(
            parse(&off).unwrap().embed,
            None,
            "a disabled section is not checked further"
        );
        let minimal =
            format!("{BASE}[embed]\nbase_url = 'http://127.0.0.1:8080/v1'\nmodel = 'm'\n");
        let embed = parse(&minimal).unwrap().embed.unwrap();
        assert_eq!(
            (
                embed.dim,
                embed.batch_size,
                embed.concurrency,
                embed.requests_per_minute
            ),
            (0, 16, 1, 0)
        );
        assert_eq!(embed.max_runtime, None);
        assert_eq!(embed.timeout, Duration::from_secs(60));
        assert_eq!(embed.query_timeout, Duration::from_millis(3000));
        assert_eq!(embed.index_idle, Duration::from_secs(600));
        assert!(
            embed.clearances.is_empty()
                && embed.query_prefix.is_empty()
                && embed.api_key_file.is_none()
        );
    }

    #[test]
    fn embed_mistakes_are_reported() {
        let embed = |keys: &str| {
            format!("{BASE}[embed]\nbase_url = 'http://127.0.0.1:8080/v1'\nmodel = 'm'\n{keys}\n")
        };
        for (text, expected) in [
            (format!("{BASE}[embed]\nmodel = 'm'\n"), "base_url"),
            (
                format!("{BASE}[embed]\nbase_url = 'ftp://x'\nmodel = 'm'\n"),
                "base_url",
            ),
            (format!("{BASE}[embed]\nbase_url = 'http://x'\n"), "model"),
            (embed("batch_size = 0"), "batch_size"),
            (embed("concurrency = 0"), "concurrency"),
            (embed("concurrency = 2"), "concurrency"),
            (embed("timeout_seconds = 0"), "timeout_seconds"),
            (embed("query_timeout_ms = 0"), "query_timeout_ms"),
            (embed("max_runtime_minutes = -1"), "max_runtime_minutes"),
            (embed("api_key_file = 'key'"), "absolute"),
            (embed("clearances = ['Corp']"), "Corp"),
            (embed("modle = 'x'"), "modle"),
            (format!("{BASE}[chunk]\nmax_chars = 10\n"), "max_chars"),
            (
                format!("{BASE}[chunk]\nsession_gap_minutes = 0\n"),
                "session_gap_minutes",
            ),
        ] {
            let message = config_error(&text);
            assert!(message.contains(expected), "{text}: {message}");
        }
    }
}
