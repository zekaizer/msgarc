//! The configuration file (`docs/design/overview.md`, "Configuration file").
//!
//! Only the sections that the implemented stages use are interpreted; other tables are left alone.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::store::Stage;
use crate::{Error, Result, platform};

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub data_dir: PathBuf,
    pub db: PathBuf,
    pub sources: Vec<SourceConfig>,
    pub schedules: Vec<ScheduleConfig>,
}

/// A `[[schedule]]` entry: run `stages` every day at each local time in `at`.
#[derive(Debug, Clone, PartialEq)]
pub struct ScheduleConfig {
    /// Identifies the entry in `schedule_state`; a renamed entry is a new one.
    pub name: String,
    pub at: Vec<jiff::civil::Time>,
    /// In pipeline order. `embed` is accepted and left out until the embed stage exists (R23).
    pub stages: Vec<Stage>,
    pub retry_after: Duration,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SourceConfig {
    pub name: String,
    /// Absolute path of the executable, fixed when the configuration is read.
    pub plugin: PathBuf,
    pub args: Vec<String>,
    pub labels: Vec<String>,
    pub enabled: bool,
    /// The plugin is ended after this long without output.
    pub idle_timeout: Duration,
    /// Set only when the configuration names it; it is then passed on unchanged and not created.
    pub state_dir: Option<String>,
    /// Names of additional environment variables the plugin receives.
    pub env: Vec<String>,
    /// Passed to the plugin verbatim.
    pub config: serde_json::Value,
}

#[derive(Deserialize)]
struct Raw {
    #[serde(default)]
    storage: RawStorage,
    #[serde(default)]
    source: Vec<RawSource>,
    #[serde(default)]
    schedule: Vec<RawSchedule>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSchedule {
    name: String,
    at: Vec<String>,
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
    labels: Vec<String>,
    #[serde(default = "enabled_by_default")]
    enabled: bool,
    #[serde(default = "default_idle_timeout_minutes")]
    idle_timeout_minutes: f64,
    state_dir: Option<String>,
    #[serde(default)]
    env: Vec<String>,
    #[serde(default)]
    config: toml::Table,
}

fn enabled_by_default() -> bool {
    true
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

/// Label names use lowercase ASCII letters, digits, `-` and `_`.
pub fn is_label_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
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
        Config::parse(&text, &|name| std::env::var(name).ok())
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
            if let Some(label) = source.labels.iter().find(|label| !is_label_name(label)) {
                return Err(fail(format!(
                    "{label:?} is not a label name (lowercase letters, digits, - and _)"
                )));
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
                labels: source.labels,
                enabled: source.enabled,
                idle_timeout,
                state_dir: source.state_dir,
                env: source.env,
                config: to_json(toml::Value::Table(source.config)),
                name,
            });
        }
        let mut schedules: Vec<ScheduleConfig> = Vec::new();
        for entry in raw.schedule {
            schedules.push(schedule(entry, &schedules)?);
        }
        Ok(Config {
            data_dir,
            db,
            sources,
            schedules,
        })
    }
}

fn schedule(raw: RawSchedule, earlier: &[ScheduleConfig]) -> Result<ScheduleConfig> {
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
    if raw.at.is_empty() {
        return Err(fail("at must list at least one time".to_string()));
    }
    let at = raw
        .at
        .iter()
        .map(|text| {
            local_time(text)
                .ok_or_else(|| fail(format!("{text:?} is not a time of day (HH:MM or HH:MM:SS)")))
        })
        .collect::<Result<Vec<_>>>()?;
    let mut stages = Vec::new();
    for stage in &raw.stages {
        match stage.as_str() {
            "ingest" => stages.push(Stage::Ingest),
            "index" => stages.push(Stage::Index),
            "embed" => {}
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
    let retry_after = Duration::try_from_secs_f64(raw.retry_after_minutes * 60.0)
        .ok()
        .filter(|retry| !retry.is_zero())
        .ok_or_else(|| {
            fail("retry_after_minutes must be a positive number of minutes".to_string())
        })?;
    Ok(ScheduleConfig {
        name,
        at,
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
mod tests {
    use super::*;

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

    /// A drive on Windows, nothing on Unix: storage paths must be absolute.
    #[cfg(windows)]
    macro_rules! root {
        () => {
            "C:"
        };
    }
    #[cfg(not(windows))]
    macro_rules! root {
        () => {
            ""
        };
    }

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
labels = ['corp', 'hr_2']
enabled = false
idle_timeout_minutes = 0.5
state_dir = 'C:\\Tools\\state'
env = ['SSH_AUTH_SOCK']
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
        assert_eq!(source.labels, ["corp", "hr_2"]);
        assert!(!source.enabled);
        assert_eq!(source.idle_timeout, Duration::from_secs(30));
        assert_eq!(source.state_dir.as_deref(), Some(r"C:\Tools\state"));
        assert_eq!(source.env, ["SSH_AUTH_SOCK"]);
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
        assert!(source.enabled);
        assert_eq!(source.idle_timeout, Duration::from_secs(600));
        assert_eq!(source.state_dir, None);
        assert_eq!(source.config, serde_json::json!({}));
        assert!(source.args.is_empty() && source.labels.is_empty() && source.env.is_empty());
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

    #[cfg(unix)]
    #[test]
    fn a_bare_plugin_name_is_looked_up_in_path_once() {
        use std::os::unix::fs::PermissionsExt;

        let bin = tempfile::tempdir().unwrap();
        let exe = bin.path().join("my-export");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(bin.path().join("not-executable"), "").unwrap();
        let path = format!("/nonexistent:{}", bin.path().display());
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
        let example = example.replace("%LOCALAPPDATA%", "${LOCALAPPDATA}");
        let config = Config::parse(&example, &env).unwrap();
        assert_eq!(config.sources.len(), 1);
        assert_eq!(config.sources[0].name, "chat-main");
        assert_eq!(config.sources[0].labels, ["corp"]);
        assert_eq!(config.sources[0].config["path"], r"\\nas\exports\chat");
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
        let label = format!("{BASE}[[source]]\nname = 's'\nplugin = '/p'\nlabels = ['Corp']\n");
        assert!(config_error(&label).contains("Corp"));
        let timeout =
            format!("{BASE}[[source]]\nname = 's'\nplugin = '/p'\nidle_timeout_minutes = 0\n");
        assert!(config_error(&timeout).contains("idle_timeout_minutes"));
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
            nightly.at,
            [
                jiff::civil::Time::constant(2, 30, 0, 0),
                jiff::civil::Time::constant(13, 5, 9, 0)
            ]
        );
        assert_eq!(
            nightly.stages,
            [Stage::Ingest, Stage::Index],
            "pipeline order, embed left out"
        );
        assert_eq!(nightly.retry_after, Duration::from_secs(30));
        let all = &config.schedules[1];
        assert_eq!(all.stages, [Stage::Ingest, Stage::Index]);
        assert_eq!(all.retry_after, Duration::from_secs(30 * 60));
        assert!(
            parse(BASE).unwrap().schedules.is_empty(),
            "no entry, no schedule"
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
    fn label_names() {
        for good in ["corp", "hr_2", "a-b", "0"] {
            assert!(is_label_name(good), "{good}");
        }
        for bad in ["", "Corp", "a b", "한글", "a.b", "*"] {
            assert!(!is_label_name(bad), "{bad}");
        }
    }
}
