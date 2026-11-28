use std::path::{Path, PathBuf};

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn default_config_dir() -> Option<PathBuf> {
    let base = env_dir("XDG_CONFIG_HOME").or_else(|| Some(env_dir("HOME")?.join(".config")))?;
    Some(base.join("msgarc"))
}

pub fn default_data_dir() -> Option<PathBuf> {
    let base = env_dir("XDG_DATA_HOME").or_else(|| Some(env_dir("HOME")?.join(".local/share")))?;
    Some(base.join("msgarc"))
}

#[cfg(target_os = "linux")]
pub fn is_network_path(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;

    const NFS: u32 = 0x6969;
    const CIFS: u32 = 0xFF53_4D42;
    const SMB2: u32 = 0xFE53_4D42;

    // The DB file may not exist yet; its filesystem is that of the nearest existing ancestor.
    let Some(existing) = path.ancestors().find(|p| p.exists()) else {
        return false;
    };
    let Ok(c_path) = std::ffi::CString::new(existing.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c_path` is NUL-terminated and `stat` is a valid out-pointer for the duration of the call.
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c_path.as_ptr(), &mut stat) } != 0 {
        return false;
    }
    [NFS, CIFS, SMB2].contains(&(stat.f_type as u32))
}

#[cfg(not(target_os = "linux"))]
pub fn is_network_path(_path: &Path) -> bool {
    false
}

pub fn executable_in(
    dir: &Path,
    name: &str,
    _env: &dyn Fn(&str) -> Option<String>,
) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;

    let candidate = dir.join(name);
    let metadata = std::fs::metadata(&candidate).ok()?;
    (metadata.is_file() && metadata.permissions().mode() & 0o111 != 0).then_some(candidate)
}

pub const PLUGIN_ENV: &[&str] = &["PATH", "HOME", "TMPDIR", "LANG", "LC_ALL", "LC_CTYPE"];

/// The process group whose id is the child's pid.
pub struct ProcessGroup(libc::pid_t);

pub fn spawn_grouped(
    command: &mut std::process::Command,
) -> std::io::Result<(std::process::Child, ProcessGroup)> {
    use std::os::unix::process::CommandExt;

    let child = command.process_group(0).spawn()?;
    let group = ProcessGroup(child.id() as libc::pid_t);
    Ok((child, group))
}

impl ProcessGroup {
    /// SIGTERM to the group, then SIGKILL if the child has not ended after two seconds.
    pub fn terminate(&self, child: &mut std::process::Child) {
        // SAFETY: kill has no memory-safety preconditions. The group id stays reserved until the
        // child is waited for, which only happens below.
        unsafe { libc::kill(-self.0, libc::SIGTERM) };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                // Descendants that ignored SIGTERM are not left behind.
                // SAFETY: as above; the group may already be empty, which kill reports as an error.
                unsafe { libc::kill(-self.0, libc::SIGKILL) };
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // SAFETY: as above.
        unsafe { libc::kill(-self.0, libc::SIGKILL) };
        let _ = child.wait();
    }
}

pub fn working_dir_too_long(_path: &Path) -> bool {
    false
}

pub struct Detached(std::process::Child);

pub fn spawn_detached(program: &Path, args: &[&str]) -> std::io::Result<Detached> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;

    let mut command = std::process::Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .current_dir("/");
    // SAFETY: setsid is async-signal-safe and touches no memory of the parent.
    unsafe {
        command.pre_exec(|| {
            // A new session: closing the terminal of the starter sends it no SIGHUP.
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    command.spawn().map(Detached)
}

impl Detached {
    pub fn id(&self) -> u32 {
        self.0.id()
    }

    pub fn exit_code(&mut self) -> Option<Option<i32>> {
        self.0.try_wait().ok().flatten().map(|status| status.code())
    }
}
