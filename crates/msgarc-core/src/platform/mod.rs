//! Everything that differs between Windows and Unix. No other module branches on the platform.

use std::path::{Path, PathBuf};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as imp;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as imp;

/// Whether the path is on a network filesystem, where SQLite cannot use shared-memory WAL.
pub fn is_network_path(path: &Path) -> bool {
    imp::is_network_path(path)
}

/// `%APPDATA%\msgarc` or `$XDG_CONFIG_HOME/msgarc`. None when the environment names no home.
pub fn default_config_dir() -> Option<PathBuf> {
    imp::default_config_dir()
}

/// `%LOCALAPPDATA%\msgarc` or `$XDG_DATA_HOME/msgarc`. None when the environment names no home.
pub fn default_data_dir() -> Option<PathBuf> {
    imp::default_data_dir()
}

/// Whether a process cannot be started with this folder as its working directory because of its length.
pub fn working_dir_too_long(path: &Path) -> bool {
    imp::working_dir_too_long(path)
}

/// Names of the environment variables every plugin receives: the search path, the home and temporary
/// folders, the locale, and what the platform needs to start a process at all.
pub const PLUGIN_ENV: &[&str] = imp::PLUGIN_ENV;

/// The processes that a plugin started, so that they can be ended together.
pub struct ProcessGroup(imp::ProcessGroup);

/// Starts `command` so that the child and its descendants can be ended as one group.
pub fn spawn_grouped(
    command: &mut std::process::Command,
) -> std::io::Result<(std::process::Child, ProcessGroup)> {
    imp::spawn_grouped(command).map(|(child, group)| (child, ProcessGroup(group)))
}

impl ProcessGroup {
    /// Ends the child and its descendants and waits for the child.
    pub fn terminate(&self, child: &mut std::process::Child) {
        self.0.terminate(child);
    }
}

/// Looks an executable up in the directories of the `PATH` that `env` returns.
pub fn find_in_path(name: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let path = env("PATH")?;
    std::env::split_paths(&path).find_map(|dir| imp::executable_in(&dir, name, env))
}

/// Replaces `${VAR}` and, on Windows, `%VAR%`. The error is the name of a variable that is not set.
pub fn expand_env(text: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let expanded = expand(text, "${", "}", env)?;
    if cfg!(windows) {
        expand(&expanded, "%", "%", env)
    } else {
        Ok(expanded)
    }
}

fn expand(
    text: &str,
    open: &str,
    close: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(open) {
        let after = &rest[start + open.len()..];
        let Some(end) = after.find(close) else { break };
        let name = &after[..end];
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '(' | ')'))
        {
            // Not a variable reference; keep the opening text and look further.
            out.push_str(&rest[..start + open.len()]);
            rest = after;
            continue;
        }
        out.push_str(&rest[..start]);
        out.push_str(&env(name).ok_or_else(|| name.to_string())?);
        rest = &after[end + close.len()..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(name: &str) -> Option<String> {
        match name {
            "HOME" => Some("/home/me".to_string()),
            "ProgramFiles(x86)" => Some(r"C:\Program Files (x86)".to_string()),
            _ => None,
        }
    }

    #[test]
    fn dollar_brace_variables() {
        assert_eq!(
            expand("${HOME}/a/${HOME}", "${", "}", &env).unwrap(),
            "/home/me/a//home/me"
        );
        assert_eq!(
            expand("no variables", "${", "}", &env).unwrap(),
            "no variables"
        );
        assert_eq!(
            expand("${} ${a b} ${open", "${", "}", &env).unwrap(),
            "${} ${a b} ${open"
        );
        assert_eq!(
            expand("${MISSING}", "${", "}", &env),
            Err("MISSING".to_string())
        );
    }

    #[test]
    fn percent_variables() {
        assert_eq!(expand("%HOME%/a", "%", "%", &env).unwrap(), "/home/me/a");
        assert_eq!(
            expand("%ProgramFiles(x86)%", "%", "%", &env).unwrap(),
            r"C:\Program Files (x86)"
        );
        assert_eq!(
            expand("100% sure, 50%", "%", "%", &env).unwrap(),
            "100% sure, 50%"
        );
        assert_eq!(
            expand("%MISSING%", "%", "%", &env),
            Err("MISSING".to_string())
        );
    }

    #[test]
    fn a_local_temporary_folder_is_not_a_network_path() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_network_path(&dir.path().join("not-yet/archive.db")));
    }
}
