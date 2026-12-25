//! Starting the process of a plugin and waiting for it.

use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use super::{PluginError, ProcessPlugin};
use crate::{Error, Result, platform};

impl ProcessPlugin<'_> {
    /// Refuses an executable that another user could replace: it would run with this user's rights.
    /// The executable is judged after links are followed, and so are the folder named in the
    /// configuration and, for a link, the folder of its target.
    fn check_program(&self) -> Result<()> {
        let target = platform::link_target(&self.program);
        let folders = [Some(self.program.as_path()), target.as_deref()]
            .into_iter()
            .flatten()
            .filter_map(|path| path.parent())
            .filter(|folder| !folder.as_os_str().is_empty());
        for path in std::iter::once(self.program.as_path()).chain(folders) {
            // A missing executable fails to start with its own error.
            if let Ok(platform::Exposure::Writable(how)) = platform::exposure(path) {
                return Err(Error::Plugin(PluginError::Start(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "another user can change {}: {how}; msgarc does not run it",
                        path.display()
                    ),
                ))));
            }
        }
        Ok(())
    }

    /// Starts the plugin with its stdin and stdout piped.
    pub(super) fn start(&self) -> Result<(std::process::Child, platform::ProcessGroup)> {
        self.check_program()?;
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .current_dir(&self.working_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(
                self.open_log()
                    .map_err(|e| Error::Io(format!("opening {}", self.log_file.display()), e))?,
            )
            .env_clear()
            .env(platform::PYTHONUTF8, "1");
        for name in platform::PLUGIN_ENV
            .iter()
            .copied()
            .chain(self.extra_env.iter().map(String::as_str))
        {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        platform::spawn_grouped(&mut command).map_err(|e| Error::Plugin(PluginError::Start(e)))
    }
}

/// The plugin of one exchange. Dropped while a panic of the host unwinds, it ends the plugin's process
/// tree: the job runner goes on after a panic, and the plugin must not run beside the next one.
pub(super) struct Started {
    pub(super) child: std::process::Child,
    pub(super) group: platform::ProcessGroup,
}

impl Drop for Started {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.group.terminate(&mut self.child);
        }
    }
}

/// How often a call that waits for the plugin looks at the cancel flag.
pub(super) const CANCEL_POLL: Duration = Duration::from_millis(100);

pub(super) fn cancelled(flag: Option<&AtomicBool>) -> bool {
    flag.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
}

/// Waits for the child to exit. None when it is still running at the deadline or once `cancel` is
/// set; no deadline waits for as long as it takes.
pub(super) fn wait_until(
    child: &mut std::process::Child,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> Option<ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None)
                if deadline.is_none_or(|deadline| Instant::now() < deadline)
                    && !cancelled(cancel) =>
            {
                std::thread::sleep(Duration::from_millis(5))
            }
            _ => return None,
        }
    }
}
