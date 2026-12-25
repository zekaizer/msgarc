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

/// The systemd user unit of the daemon. `Restart=on-failure` leaves a daemon that `msgarc stop` ended
/// with code 0 stopped.
pub fn unit_file(program: &Path) -> String {
    format!(
        "[Unit]\nDescription=msgarc daemon\n\n[Service]\nExecStart={} daemon\nRestart=on-failure\nRestartSec=30\n\n[Install]\nWantedBy=default.target\n",
        systemd_quote(&program.to_string_lossy())
    )
}

/// A path as one systemd command line word: quoted, with `\\`, `"` and `%` escaped.
fn systemd_quote(word: &str) -> String {
    let escaped = word
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    format!("\"{escaped}\"")
}

fn unit_path() -> Option<PathBuf> {
    let base = env_dir("XDG_CONFIG_HOME").or_else(|| Some(env_dir("HOME")?.join(".config")))?;
    Some(base.join("systemd").join("user").join("msgarc.service"))
}

fn systemctl(args: &[&str]) -> Result<(), String> {
    let output = std::process::Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .map_err(|e| format!("running systemctl --user {}: {e}", args.join(" ")))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "systemctl --user {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

pub fn autostart_enable(
    program: &Path,
    running: bool,
) -> Result<super::autostart::Enabled, String> {
    let path = unit_path().ok_or("the environment names no home folder")?;
    let folder = path.parent().expect("the unit path has a folder");
    std::fs::create_dir_all(folder).map_err(|e| format!("creating {}: {e}", folder.display()))?;
    std::fs::write(&path, unit_file(program))
        .map_err(|e| format!("writing {}: {e}", path.display()))?;
    systemctl(&["daemon-reload"])?;
    let mut notes = Vec::new();
    if running {
        // Starting the unit now would make a second daemon fail and restart every 30 seconds.
        systemctl(&["enable", "msgarc"])?;
        notes.push(
            "the daemon that runs now keeps running; systemd starts the next one at login"
                .to_string(),
        );
    } else {
        systemctl(&["enable", "--now", "msgarc"])?;
    }
    let user = std::env::var("USER").unwrap_or_default();
    let linger = std::process::Command::new("loginctl")
        .args(["show-user", &user, "--property=Linger", "--value"])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim() == "yes")
        .unwrap_or(false);
    if !linger {
        notes.push(format!(
            "the daemon runs while {user} is logged in; to keep it running without a login: loginctl enable-linger {user}"
        ));
    }
    Ok(super::autostart::Enabled {
        registered: path.display().to_string(),
        notes,
    })
}

pub fn autostart_disable() -> Result<(), String> {
    let Some(path) = unit_path() else {
        return Ok(());
    };
    if !path.exists() {
        return Ok(());
    }
    systemctl(&["disable", "--now", "msgarc"])?;
    std::fs::remove_file(&path).map_err(|e| format!("removing {}: {e}", path.display()))?;
    systemctl(&["daemon-reload"])
}

/// A registered unit owns the daemon of the default address. A daemon at another address
/// (`MSGARC_CONTROL`) is started directly.
pub fn autostart_manages_start() -> bool {
    std::env::var_os(super::control::ADDRESS_VARIABLE).is_none()
        && unit_path().is_some_and(|path| path.exists())
}

pub fn autostart_start() -> Result<(), String> {
    systemctl(&["start", "msgarc"])
}

pub fn exposure(path: &Path) -> std::io::Result<super::Exposure> {
    use std::os::unix::fs::MetadataExt;

    use super::Exposure;

    let metadata = std::fs::metadata(path)?;
    // SAFETY: getuid cannot fail.
    let me = unsafe { libc::getuid() };
    let mode = metadata.mode();
    let (owner, gid) = (metadata.uid(), metadata.gid());
    if owner != me && owner != 0 {
        return Ok(Exposure::Writable(format!("it belongs to user id {owner}")));
    }
    let shared_group = || !user_owns_group(gid);
    if mode & 0o002 != 0 {
        return Ok(Exposure::Writable("every user may write it".to_string()));
    }
    if mode & 0o020 != 0 && shared_group() {
        return Ok(Exposure::Writable(format!("group id {gid} may write it")));
    }
    if mode & 0o004 != 0 {
        return Ok(Exposure::Readable("every user may read it".to_string()));
    }
    if mode & 0o040 != 0 && shared_group() {
        return Ok(Exposure::Readable(format!("group id {gid} may read it")));
    }
    Ok(Exposure::Private)
}

/// Whether `gid` is the private group of the user running this process. Its members are those its
/// group entry lists and those whose primary group it is.
fn user_owns_group(gid: u32) -> bool {
    let (Some((user, user_gid)), Some((group, mut members))) = (user_record(), group_record(gid))
    else {
        return false;
    };
    // Users reached only through NSS, such as LDAP, are not in this file; their group entries
    // usually list them.
    match std::fs::read_to_string("/etc/passwd") {
        Ok(passwd) => members.extend(primary_members(&passwd, gid)),
        Err(_) => return false,
    }
    private_group(&user, user_gid, gid, &group, &members)
}

/// The rule of `exposure` for a group: the user's primary group, named like the user, with no member
/// besides the user.
pub fn private_group(user: &str, user_gid: u32, gid: u32, group: &str, members: &[String]) -> bool {
    gid == user_gid && group == user && members.iter().all(|member| member == user)
}

/// The users of `passwd` (the text of /etc/passwd) whose primary group is `gid`. They are members of
/// the group although the group entry does not list them.
pub fn primary_members(passwd: &str, gid: u32) -> Vec<String> {
    passwd
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split(':').collect();
            (fields.len() >= 4 && fields[3].parse() == Ok(gid)).then(|| fields[0].to_string())
        })
        .collect()
}

/// Large enough for any passwd or group entry this host will meet; a larger one counts as unknown.
const RECORD_BUFFER: usize = 1 << 16;

/// The name and primary group of the user running this process.
fn user_record() -> Option<(String, u32)> {
    let mut buffer = vec![0u8; RECORD_BUFFER];
    // SAFETY: `entry` and `found` are valid out-pointers, `buffer` outlives the reads of the strings it
    // holds, and its length is passed with it.
    unsafe {
        let mut entry: libc::passwd = std::mem::zeroed();
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        let status = libc::getpwuid_r(
            libc::getuid(),
            &mut entry,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut found,
        );
        if status != 0 || found.is_null() || entry.pw_name.is_null() {
            return None;
        }
        let name = std::ffi::CStr::from_ptr(entry.pw_name)
            .to_string_lossy()
            .into_owned();
        Some((name, entry.pw_gid))
    }
}

/// The name and the listed members of a group.
fn group_record(gid: u32) -> Option<(String, Vec<String>)> {
    let mut buffer = vec![0u8; RECORD_BUFFER];
    // SAFETY: as in `user_record`; `gr_mem` is a NULL-terminated array of strings in `buffer`.
    unsafe {
        let mut entry: libc::group = std::mem::zeroed();
        let mut found: *mut libc::group = std::ptr::null_mut();
        let status = libc::getgrgid_r(
            gid,
            &mut entry,
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            &mut found,
        );
        if status != 0 || found.is_null() || entry.gr_name.is_null() {
            return None;
        }
        let name = std::ffi::CStr::from_ptr(entry.gr_name)
            .to_string_lossy()
            .into_owned();
        let mut members = Vec::new();
        let mut member = entry.gr_mem;
        while !member.is_null() && !(*member).is_null() {
            members.push(
                std::ffi::CStr::from_ptr(*member)
                    .to_string_lossy()
                    .into_owned(),
            );
            member = member.add(1);
        }
        Some((name, members))
    }
}

pub fn link_target(path: &Path) -> Option<PathBuf> {
    let is_link = std::fs::symlink_metadata(path)
        .ok()?
        .file_type()
        .is_symlink();
    // On Unix the resolved path is a plain path; it is only shown in an error.
    is_link.then(|| std::fs::canonicalize(path).ok()).flatten()
}

pub fn file_id(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path)?;
    Ok((meta.dev(), meta.ino()))
}

pub async fn stop_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    match (
        signal(SignalKind::terminate()),
        signal(SignalKind::interrupt()),
    ) {
        (Ok(mut terminate), Ok(mut interrupt)) => {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = interrupt.recv() => {}
            }
        }
        _ => std::future::pending().await,
    }
}

pub fn restrict_new_files() {
    // SAFETY: umask cannot fail.
    unsafe {
        libc::umask(0o077);
    }
}

#[cfg(test)]
pub mod testing {
    use std::path::{Path, PathBuf};

    macro_rules! root {
        () => {
            ""
        };
    }
    pub(crate) use root;

    pub const OPEN_DATABASES_CAN_BE_REMOVED: bool = true;

    pub fn control_address(dir: &Path, _n: usize) -> String {
        let path = dir.join("c.sock");
        path.to_str()
            .expect("temporary paths are Unicode")
            .to_string()
    }

    pub fn executable(dir: &Path, name: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    pub fn not_executable(dir: &Path, name: &str) {
        std::fs::write(dir.join(name), "").unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn users_whose_primary_group_it_is_are_members() {
        let passwd = "root:x:0:0:root:/root:/bin/bash\nme:x:1000:1000::/home/me:/bin/sh\nbob:x:1001:1000::/home/bob:/bin/sh\n# comment\nbroken line\neve:x:1002:1002::/home/eve:/bin/sh\n";
        assert_eq!(super::primary_members(passwd, 1000), ["me", "bob"]);
        assert_eq!(super::primary_members(passwd, 1002), ["eve"]);
        assert!(super::primary_members(passwd, 7).is_empty());
    }

    #[test]
    fn the_unit_runs_the_daemon_of_this_executable() {
        let unit = unit_file(Path::new("/home/me/.local/bin/msgarc"));
        assert!(
            unit.contains("ExecStart=\"/home/me/.local/bin/msgarc\" daemon\n"),
            "{unit}"
        );
        assert!(unit.contains("Restart=on-failure\n"));
        assert!(unit.contains("WantedBy=default.target\n"));
        let odd = unit_file(Path::new("/opt/my tools/100%/ms\"garc"));
        assert!(
            odd.contains("ExecStart=\"/opt/my tools/100%%/ms\\\"garc\" daemon"),
            "{odd}"
        );
    }
}
