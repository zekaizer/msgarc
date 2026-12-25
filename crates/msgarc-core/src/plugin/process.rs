//! Starting the process of a plugin and waiting for it.

use std::io::{BufRead, BufReader};
use std::process::{ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use msgarc_protocol::MAX_LINE_BYTES;

use super::{Cancel, PluginError, ProcessPlugin, read_line};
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
}

/// A started plugin: its process tree, the lines it writes and the cancel flag of its calls. Dropped
/// while a panic of the host unwinds, it ends the plugin's process tree: the job runner goes on after a
/// panic, and the plugin must not run beside the next one.
pub(super) struct Process<'a> {
    child: std::process::Child,
    group: platform::ProcessGroup,
    /// The output of the plugin.
    pub(super) lines: Lines,
    cancel: Option<Cancel<'a>>,
    /// Set once the child was waited for: its group id may name other processes after that.
    ended: bool,
}

impl<'a> Process<'a> {
    /// Starts the plugin with its stdin and stdout piped. At most `ahead` lines of its output wait to
    /// be taken.
    pub(super) fn start(
        plugin: &ProcessPlugin<'a>,
        ahead: usize,
    ) -> Result<(Process<'a>, ChildStdin)> {
        plugin.check_program()?;
        let mut command = Command::new(&plugin.program);
        command
            .args(&plugin.args)
            .current_dir(&plugin.working_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(
                plugin
                    .open_log()
                    .map_err(|e| Error::Io(format!("opening {}", plugin.log_file.display()), e))?,
            )
            .env_clear()
            .env(platform::PYTHONUTF8, "1");
        for name in platform::PLUGIN_ENV
            .iter()
            .copied()
            .chain(plugin.extra_env.iter().map(String::as_str))
        {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        let (mut child, group) = platform::spawn_grouped(&mut command)
            .map_err(|e| Error::Plugin(PluginError::Start(e)))?;
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = BufReader::new(child.stdout.take().expect("stdout is piped"));
        let process = Process {
            child,
            group,
            lines: Lines::read(stdout, ahead),
            cancel: plugin.cancel.clone(),
            ended: false,
        };
        Ok((process, stdin))
    }

    pub(super) fn cancelled(&self) -> bool {
        cancelled(self.cancel.as_ref().map(Cancel::flag))
    }

    /// Waits for the plugin to exit. None when it is still running at the deadline or once its cancel
    /// flag is set; no deadline waits for as long as it takes.
    pub(super) fn wait(&mut self, deadline: Option<Instant>) -> Option<ExitStatus> {
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    self.ended = true;
                    return Some(status);
                }
                Ok(None)
                    if deadline.is_none_or(|deadline| Instant::now() < deadline)
                        && !self.cancelled() =>
                {
                    std::thread::sleep(Duration::from_millis(5))
                }
                _ => return None,
            }
        }
    }

    /// Ends the plugin's process tree and waits for the plugin.
    pub(super) fn terminate(&mut self) {
        self.group.terminate(&mut self.child);
        self.ended = true;
    }
}

impl Drop for Process<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() && !self.ended {
            self.terminate();
        }
    }
}

/// What the lines that wait to be taken may hold in all, in bytes, the line being read included.
pub(super) const WAITING_BYTES: usize = 2 * MAX_LINE_BYTES;

/// One line of a plugin's output as [`read_line`] gives it.
pub(super) type Line = std::result::Result<Option<String>, String>;

/// The output of a plugin, read by a thread of its own. The thread is not joined: a descendant that
/// left the process tree of the plugin can hold the pipe open for as long as it runs. It ends with the
/// output, or at the latest at the first line after this is dropped.
pub(super) struct Lines {
    receiver: mpsc::Receiver<Line>,
    held: Arc<Held>,
}

/// The bytes of the lines read and not yet taken.
struct Held {
    /// None once the lines are dropped.
    bytes: Mutex<Option<usize>>,
    taken: Condvar,
}

impl Held {
    fn bytes(&self) -> std::sync::MutexGuard<'_, Option<usize>> {
        self.bytes.lock().expect("the held lock is not poisoned")
    }

    /// Waits until a line of the largest size fits beside what is held. False once the lines are
    /// dropped.
    fn wait_for_room(&self) -> bool {
        let mut bytes = self.bytes();
        loop {
            match *bytes {
                None => return false,
                Some(held) if held + MAX_LINE_BYTES <= WAITING_BYTES => return true,
                Some(_) => {
                    bytes = self
                        .taken
                        .wait(bytes)
                        .expect("the held lock is not poisoned")
                }
            }
        }
    }

    fn add(&self, line: &Line) {
        if let Some(held) = self.bytes().as_mut() {
            *held += line_bytes(line);
        }
    }

    fn take(&self, line: &Line) {
        if let Some(held) = self.bytes().as_mut() {
            *held -= line_bytes(line);
        }
        self.taken.notify_one();
    }
}

fn line_bytes(line: &Line) -> usize {
    line.as_ref()
        .map_or(0, |line| line.as_ref().map_or(0, String::len))
}

impl Lines {
    /// Starts the thread that reads `output`. At most `ahead` lines and [`WAITING_BYTES`] wait to
    /// be taken; the thread reads the next line only when one of the largest size fits.
    pub(super) fn read(mut output: impl BufRead + Send + 'static, ahead: usize) -> Lines {
        let (sender, receiver) = mpsc::sync_channel(ahead);
        let held = Arc::new(Held {
            bytes: Mutex::new(Some(0)),
            taken: Condvar::new(),
        });
        let reader = Arc::clone(&held);
        std::thread::spawn(move || {
            while reader.wait_for_room() {
                let line = read_line(&mut output, MAX_LINE_BYTES);
                let last = !matches!(line, Ok(Some(_)));
                reader.add(&line);
                if sender.send(line).is_err() || last {
                    break;
                }
            }
        });
        Lines { receiver, held }
    }

    #[cfg(test)]
    pub(super) fn held(&self) -> usize {
        self.held.bytes().unwrap_or(0)
    }

    /// The next line, as [`mpsc::Receiver::recv_timeout`] gives it. Its bytes no longer count as
    /// waiting.
    pub(super) fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> std::result::Result<Line, mpsc::RecvTimeoutError> {
        let line = self.receiver.recv_timeout(timeout)?;
        self.held.take(&line);
        Ok(line)
    }
}

impl Drop for Lines {
    /// Lets a reader that waits for room end.
    fn drop(&mut self) {
        *self.held.bytes() = None;
        self.held.taken.notify_one();
    }
}

/// How often a call that waits for the plugin looks at the cancel flag.
pub(super) const CANCEL_POLL: Duration = Duration::from_millis(100);

pub(super) fn cancelled(flag: Option<&AtomicBool>) -> bool {
    flag.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
}
