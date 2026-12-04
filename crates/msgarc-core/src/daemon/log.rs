//! The daemon's log files in `<data folder>/logs/`: `daemon.log` and `audit.log`.

use std::io::Write;
use std::sync::Mutex;

use crate::config::Config;
use crate::{Error, Result};

/// Appends timestamped lines to a file in `<data folder>/logs/`. Item bodies never go there.
pub(super) struct Log(Mutex<std::fs::File>);

impl Log {
    /// `daemon.log`.
    pub(super) fn open(config: &Config) -> Result<Log> {
        Log::open_file(config, "daemon.log")
    }

    pub(super) fn open_file(config: &Config, name: &str) -> Result<Log> {
        let folder = config.data_dir.join("logs");
        std::fs::create_dir_all(&folder)
            .map_err(|e| Error::Io(format!("creating {}", folder.display()), e))?;
        let path = folder.join(name);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| Error::Io(format!("opening {}", path.display()), e))?;
        Ok(Log(Mutex::new(file)))
    }

    pub(super) fn line(&self, message: &str) {
        let now = jiff::Timestamp::now().to_zoned_datetime(jiff::tz::TimeZone::system());
        let stamp = now.strftime("%Y-%m-%dT%H:%M:%S%.3f%:z");
        if let Ok(mut file) = self.0.lock() {
            // The log is diagnostics; a full disk must not stop the daemon.
            let _ = writeln!(file, "{stamp} {message}");
        }
    }
}
