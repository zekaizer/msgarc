//! The control channel on Unix: a socket file that only the user can open, in a folder that no other
//! user can change.

use std::io::{self, BufRead, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::PathBuf;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use super::control::{ConnectError, ListenError, MAX_REQUEST_BYTES};

fn uid() -> u32 {
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address(PathBuf);

impl std::fmt::Display for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0.display())
    }
}

pub fn parse_address(text: &str) -> Address {
    Address(PathBuf::from(text))
}

/// `$XDG_RUNTIME_DIR/msgarc/control.sock`, or `/run/user/<uid>/msgarc/control.sock` without the variable.
pub fn default_address() -> Address {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", uid())));
    Address(runtime.join("msgarc").join("control.sock"))
}

/// The longest socket path the kernel accepts, in bytes.
const MAX_SOCKET_PATH: usize = 107;

pub struct Listener {
    listener: tokio::net::UnixListener,
    path: PathBuf,
    /// Held for the life of the daemon: one daemon per socket path.
    _lock: std::fs::File,
}

pub async fn listen(address: &Address) -> Result<Listener, ListenError> {
    use std::os::unix::ffi::OsStrExt;

    let path = address.0.clone();
    let fail =
        |what: &str, e: io::Error| ListenError::Other(format!("{what} {}: {e}", path.display()));
    if path.as_os_str().as_bytes().len() > MAX_SOCKET_PATH {
        return Err(ListenError::Other(format!(
            "the control socket path {} is longer than {MAX_SOCKET_PATH} bytes",
            path.display()
        )));
    }
    // `msgarc start` runs the daemon in `/`, so a relative path would name another socket than the CLI's.
    if !path.is_absolute() {
        return Err(ListenError::Other(format!(
            "the control socket path {} is not absolute",
            path.display()
        )));
    }
    let folder = path
        .parent()
        .ok_or_else(|| ListenError::Other(format!("{} has no folder", path.display())))?;
    // A folder made here is the user's alone; one that exists keeps its mode.
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(folder)
        .map_err(|e| fail("creating the folder of", e))?;
    if let super::Exposure::Writable(how) =
        super::exposure(folder).map_err(|e| fail("checking the folder of", e))?
    {
        return Err(ListenError::Other(format!(
            "another user can change {}, the folder of the control socket: {how}",
            folder.display()
        )));
    }

    let mut lock_path = path.clone().into_os_string();
    lock_path.push(".lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| fail("opening the lock of", e))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Err(ListenError::AlreadyRunning),
        Err(std::fs::TryLockError::Error(e)) => return Err(fail("locking", e)),
    }
    // The lock is ours, so a socket file that is still there was left by a daemon that died.
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(fail("removing the old socket", e)),
    }
    let listener = tokio::net::UnixListener::bind(&path).map_err(|e| fail("binding", e))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| fail("restricting", e))?;
    Ok(Listener {
        listener,
        path,
        _lock: lock,
    })
}

impl Listener {
    pub async fn accept(&mut self) -> io::Result<Connection> {
        let (stream, _) = self.listener.accept().await?;
        let same_user = stream.peer_cred().is_ok_and(|cred| cred.uid() == uid());
        let (reader, writer) = stream.into_split();
        Ok(Connection {
            reader: BufReader::new(reader),
            writer,
            same_user,
        })
    }

    /// Removes the socket file, so that clients see at once that no daemon runs.
    pub fn close(self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub struct Connection {
    reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    writer: tokio::net::unix::OwnedWriteHalf,
    same_user: bool,
}

impl Connection {
    pub async fn read_request(&mut self) -> io::Result<String> {
        let mut line = String::new();
        (&mut self.reader)
            .take(MAX_REQUEST_BYTES as u64)
            .read_line(&mut line)
            .await?;
        Ok(line.trim_end_matches(['\r', '\n']).to_string())
    }

    pub fn peer_is_same_user(&self) -> bool {
        self.same_user
    }

    pub async fn send(&mut self, line: &str) -> io::Result<()> {
        self.writer.write_all(format!("{line}\n").as_bytes()).await
    }

    pub async fn finish(mut self) {
        let _ = self.writer.shutdown().await;
    }
}

pub struct Client {
    reader: io::BufReader<std::os::unix::net::UnixStream>,
    writer: std::os::unix::net::UnixStream,
}

pub fn connect(address: &Address) -> Result<Client, ConnectError> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;

    if address.0.as_os_str().as_bytes().len() > MAX_SOCKET_PATH {
        return Err(ConnectError::Io(io::Error::other(format!(
            "the control socket path {} is longer than {MAX_SOCKET_PATH} bytes",
            address.0.display()
        ))));
    }

    let stream = match std::os::unix::net::UnixStream::connect(&address.0) {
        Ok(stream) => stream,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Err(ConnectError::NotRunning);
        }
        Err(e) => return Err(ConnectError::Io(e)),
    };
    // SAFETY: `cred` and `len` are valid out-pointers for SO_PEERCRED on a connected socket.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    let got = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    if got != 0 {
        return Err(ConnectError::Io(io::Error::last_os_error()));
    }
    if cred.uid != uid() {
        return Err(ConnectError::OtherOwner);
    }
    let writer = stream.try_clone().map_err(ConnectError::Io)?;
    Ok(Client {
        reader: io::BufReader::new(stream),
        writer,
    })
}

impl Client {
    pub fn send(&mut self, line: &str) -> io::Result<()> {
        self.writer.write_all(format!("{line}\n").as_bytes())
    }

    pub fn read_line(&mut self) -> io::Result<Option<String>> {
        let mut line = String::new();
        if self.reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        Ok(Some(line.trim_end_matches(['\r', '\n']).to_string()))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    /// Listens at `path` and closes again. The error is the reason the address was refused.
    fn listen_at(path: &Path) -> Result<(), String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            match listen(&Address(path.to_path_buf())).await {
                Ok(listener) => {
                    listener.close();
                    Ok(())
                }
                Err(ListenError::AlreadyRunning) => Err("already running".to_string()),
                Err(ListenError::Other(message)) => Err(message),
            }
        })
    }

    fn mode_of(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn only_a_folder_made_for_the_socket_is_made_private() {
        let dir = tempfile::tempdir().unwrap();
        let made = dir.path().join("run");
        listen_at(&made.join("control.sock")).unwrap();
        assert_eq!(mode_of(&made), 0o700);

        let home = dir.path().join("home");
        std::fs::create_dir(&home).unwrap();
        chmod(&home, 0o755);
        listen_at(&home.join("second.sock")).unwrap();
        assert_eq!(mode_of(&home), 0o755, "a folder of the user keeps its mode");
    }

    #[test]
    fn a_folder_of_the_socket_that_another_user_can_change_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        chmod(&shared, 0o777);
        let refused = listen_at(&shared.join("control.sock"));
        assert!(
            refused
                .as_ref()
                .is_err_and(|reason| reason.contains("another user") && reason.contains("shared")),
            "{refused:?}"
        );
        assert_eq!(mode_of(&shared), 0o777);
        assert!(!shared.join("control.sock.lock").exists());
    }

    #[test]
    fn a_relative_socket_path_is_refused() {
        let refused = listen_at(Path::new("control.sock"));
        assert!(
            refused
                .as_ref()
                .is_err_and(|reason| reason.contains("absolute")),
            "{refused:?}"
        );
    }
}
