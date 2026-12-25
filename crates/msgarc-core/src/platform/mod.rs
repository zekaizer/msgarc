//! Everything that differs between Windows and Unix. No other module branches on the platform.

use std::path::{Path, PathBuf};

#[cfg(unix)]
mod control_unix;
#[cfg(windows)]
mod control_windows;
#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as imp;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as imp;

pub mod control {
    //! The local channel between the CLI and the daemon (`docs/design/daemon.md`, "Control channel").
    //! One request line goes in, one or more answer lines come out.

    use std::io;

    #[cfg(unix)]
    use super::control_unix as imp;
    #[cfg(windows)]
    use super::control_windows as imp;

    /// A request longer than this is cut off and fails to parse.
    pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;

    /// The environment variable that names another address: a socket path on Unix, a pipe name on
    /// Windows. For tests, and for a second daemon with another archive.
    pub const ADDRESS_VARIABLE: &str = "MSGARC_CONTROL";

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Address(imp::Address);

    impl std::fmt::Display for Address {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            self.0.fmt(f)
        }
    }

    /// The address written as `MSGARC_CONTROL` takes it.
    pub fn address_from(text: &str) -> Address {
        Address(imp::parse_address(text))
    }

    /// The address from `MSGARC_CONTROL`, or the platform default for the current user.
    pub fn address() -> Address {
        match std::env::var(ADDRESS_VARIABLE) {
            Ok(text) if !text.is_empty() => Address(imp::parse_address(&text)),
            _ => Address(imp::default_address()),
        }
    }

    #[derive(Debug)]
    pub enum ListenError {
        /// Another daemon serves this address.
        AlreadyRunning,
        Other(String),
    }

    pub struct Listener(imp::Listener);

    pub async fn listen(address: &Address) -> Result<Listener, ListenError> {
        imp::listen(&address.0).await.map(Listener)
    }

    impl Listener {
        pub async fn accept(&mut self) -> io::Result<Connection> {
            self.0.accept().await.map(Connection)
        }

        pub fn close(self) {
            self.0.close();
        }
    }

    pub struct Connection(imp::Connection);

    impl Connection {
        /// The request line as the client sent it, without its line ending. A line longer than
        /// [`MAX_REQUEST_BYTES`] is cut there.
        pub async fn read_request(&mut self) -> io::Result<Vec<u8>> {
            let mut line = self.0.read_request().await?;
            while let Some(b'\r' | b'\n') = line.last() {
                line.pop();
            }
            Ok(line)
        }

        /// Whether the client runs as the user of the daemon. Known after `read_request`.
        pub fn peer_is_same_user(&self) -> bool {
            self.0.peer_is_same_user()
        }

        pub async fn send(&mut self, line: &str) -> io::Result<()> {
            self.0.send(line).await
        }

        pub async fn finish(self) {
            self.0.finish().await;
        }
    }

    #[derive(Debug)]
    pub enum ConnectError {
        /// Nothing listens at the address (IC3).
        NotRunning,
        /// Something listens, but it runs as another user; nothing was sent to it.
        OtherOwner,
        Io(io::Error),
    }

    pub struct Client(imp::Client);

    /// Connects and checks that the daemon runs as the current user.
    pub fn connect(address: &Address) -> Result<Client, ConnectError> {
        imp::connect(&address.0).map(Client)
    }

    impl Client {
        /// Sends `line` and a line ending.
        pub fn send(&mut self, line: &[u8]) -> io::Result<()> {
            self.0.send(line)
        }

        /// The next answer line. None when the daemon closed the connection.
        pub fn read_line(&mut self) -> io::Result<Option<String>> {
            self.0.read_line()
        }
    }
}

/// A process started to outlive its starter: no console, no inherited handles, its own session or
/// process group, outside the starter's job object where that is allowed.
pub struct Detached(imp::Detached);

pub fn spawn_detached(program: &Path, args: &[&str]) -> std::io::Result<Detached> {
    imp::spawn_detached(program, args).map(Detached)
}

impl Detached {
    pub fn id(&self) -> u32 {
        self.0.id()
    }

    /// None while it runs; its exit code once it ended (None inside when a signal ended it).
    pub fn exit_code(&mut self) -> Option<Option<i32>> {
        self.0.exit_code()
    }
}

/// Starting the daemon when the user logs on (`docs/design/daemon.md`, "Autostart").
pub mod autostart {
    use std::path::Path;

    #[cfg(unix)]
    use super::unix as imp;
    #[cfg(windows)]
    use super::windows as imp;

    /// What `enable` did, for the user to read.
    pub struct Enabled {
        /// Where the registration is: a unit file or a registry value.
        pub registered: String,
        /// Lines of advice, such as how to keep the daemon running without a login.
        pub notes: Vec<String>,
    }

    /// Registers `program start` (Windows) or `program daemon` under the service manager (Linux).
    /// `running` tells whether a daemon already answers; it is not started a second time.
    pub fn enable(program: &Path, running: bool) -> Result<Enabled, String> {
        imp::autostart_enable(program, running)
    }

    /// Removes the registration. Removing one that does not exist is not an error.
    pub fn disable() -> Result<(), String> {
        imp::autostart_disable()
    }

    /// Whether `msgarc start` has to go through the service manager.
    pub fn manages_start() -> bool {
        imp::autostart_manages_start()
    }

    /// Starts the daemon through the service manager. Only when `manages_start` is true.
    pub fn start() -> Result<(), String> {
        imp::autostart_start()
    }
}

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

/// Who besides the user can reach a file or folder, as far as its owner and mode tell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Exposure {
    Private,
    /// Another user can read it. The text says how.
    Readable(String),
    /// Another user can change it. The text says how.
    Writable(String),
}

/// On Unix, another user can change a path when it belongs to neither the user nor root, when every
/// user may write it, or when its group may write it and that group is not the user's private group:
/// the primary group of the user, named like the user, with no other member. Reading is judged the
/// same way. On Windows the default ACLs of the profile folders apply and every path is `Private`.
pub fn exposure(path: &Path) -> std::io::Result<Exposure> {
    imp::exposure(path)
}

/// The path a symbolic link at `path` leads to, when it is one; None on Windows, where `exposure`
/// judges no path.
pub fn link_target(path: &Path) -> Option<PathBuf> {
    imp::link_target(path)
}

/// Tells a file apart from another that later took its path: the device and inode on Unix, the volume
/// serial number and file index on Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileId(u64, u64);

/// The identity of the file at `path` now.
pub fn file_id(path: &Path) -> std::io::Result<FileId> {
    imp::file_id(path).map(|(volume, file)| FileId(volume, file))
}

/// Makes the files and folders this process creates from now on private to the user (umask 077 on
/// Unix). Plugins inherit it.
pub fn restrict_new_files() {
    imp::restrict_new_files()
}

/// Resolves when the process is asked to stop: SIGTERM or SIGINT on Unix, Ctrl+C on Windows. Never
/// resolves where the process cannot listen for them.
pub async fn stop_signal() {
    imp::stop_signal().await
}

/// Whether a process cannot be started with this folder as its working directory because of its length.
pub fn working_dir_too_long(path: &Path) -> bool {
    imp::working_dir_too_long(path)
}

/// Names of the environment variables every plugin receives: the search path, the home and temporary
/// folders, the locale, and what the platform needs to start a process at all.
pub const PLUGIN_ENV: &[&str] = imp::PLUGIN_ENV;

/// Set to `1` for every plugin the host starts, besides the variables of [`PLUGIN_ENV`]: Python on
/// Windows writes the system code page to a pipe otherwise.
pub const PYTHONUTF8: &str = "PYTHONUTF8";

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

/// What the tests of other modules need that differs between the platforms, so that those tests
/// branch on none.
#[cfg(test)]
pub(crate) mod testing {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::imp::testing as imp;

    /// The start of an absolute path, as a literal for `concat!`: a drive on Windows, nothing on Unix.
    pub(crate) use imp::root;

    /// Whether a database file that a connection holds open can be removed. Windows refuses it:
    /// SQLite opens the file without `FILE_SHARE_DELETE`.
    pub(crate) const OPEN_DATABASES_CAN_BE_REMOVED: bool = imp::OPEN_DATABASES_CAN_BE_REMOVED;

    /// A control address that no other test of this process uses: a socket in `dir` on Unix, a pipe
    /// named after the process on Windows.
    pub(crate) fn control_address(dir: &Path) -> super::control::Address {
        static TAKEN: AtomicUsize = AtomicUsize::new(0);
        let n = TAKEN.fetch_add(1, Ordering::Relaxed);
        super::control::address_from(&imp::control_address(dir, n))
    }

    /// Writes a file in `dir` that a lookup of `name` in a `PATH` holding `dir` finds, and returns
    /// its path.
    pub(crate) fn executable(dir: &Path, name: &str) -> PathBuf {
        imp::executable(dir, name)
    }

    /// Writes a file `name` in `dir` that a lookup of `name` in a `PATH` holding `dir` passes over.
    pub(crate) fn not_executable(dir: &Path, name: &str) {
        imp::not_executable(dir, name)
    }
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

    #[cfg(unix)]
    #[test]
    fn exposure_follows_the_owner_and_the_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        std::fs::write(&file, "").unwrap();
        let mode = |mode: u32| {
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(mode)).unwrap();
            exposure(&file).unwrap()
        };
        assert_eq!(mode(0o600), Exposure::Private);
        assert_eq!(mode(0o700), Exposure::Private);
        assert!(matches!(mode(0o604), Exposure::Readable(_)));
        assert!(matches!(mode(0o602), Exposure::Writable(_)));
        assert!(
            matches!(mode(0o666), Exposure::Writable(_)),
            "writing outweighs reading"
        );
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(matches!(
            exposure(dir.path()).unwrap(),
            Exposure::Writable(_)
        ));
        assert!(
            matches!(exposure(Path::new("/")).unwrap(), Exposure::Readable(_)),
            "root may own it"
        );
        assert_eq!(
            exposure(&dir.path().join("missing")).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_group_is_private_when_it_is_the_users_own() {
        use unix::private_group;

        let members = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert!(private_group("me", 1000, 1000, "me", &members(&[])));
        assert!(private_group("me", 1000, 1000, "me", &members(&["me"])));
        assert!(
            !private_group("me", 1000, 1000, "me", &members(&["you"])),
            "another member"
        );
        assert!(
            !private_group("me", 100, 100, "users", &members(&[])),
            "a shared primary group"
        );
        assert!(
            !private_group("me", 1000, 1001, "me", &members(&[])),
            "not the primary group"
        );
    }

    #[test]
    fn a_local_temporary_folder_is_not_a_network_path() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_network_path(&dir.path().join("not-yet/archive.db")));
    }
}
