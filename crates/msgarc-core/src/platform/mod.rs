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
