use std::path::{Component, Path, PathBuf, Prefix};

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn default_config_dir() -> Option<PathBuf> {
    Some(env_dir("APPDATA")?.join("msgarc"))
}

pub fn default_data_dir() -> Option<PathBuf> {
    Some(env_dir("LOCALAPPDATA")?.join("msgarc"))
}

pub fn is_network_path(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;

    const DRIVE_REMOTE: u32 = 4;

    let Ok(absolute) = std::path::absolute(path) else {
        return false;
    };
    let Some(Component::Prefix(prefix)) = absolute.components().next() else {
        return false;
    };
    match prefix.kind() {
        Prefix::UNC(..) | Prefix::VerbatimUNC(..) => true,
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
            let root: Vec<u16> = std::ffi::OsString::from(format!("{}:\\", letter as char))
                .encode_wide()
                .chain([0])
                .collect();
            // SAFETY: `root` is a NUL-terminated UTF-16 string that lives across the call.
            unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_REMOTE }
        }
        _ => false,
    }
}

/// A name without an extension is tried with each extension of `PATHEXT`.
pub fn executable_in(
    dir: &Path,
    name: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<PathBuf> {
    let candidate = dir.join(name);
    if candidate.extension().is_some() {
        return candidate.is_file().then_some(candidate);
    }
    let extensions = env("PATHEXT").unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_string());
    extensions
        .split(';')
        .filter(|extension| !extension.is_empty())
        .map(|extension| dir.join(format!("{name}{extension}")))
        .find(|path| path.is_file())
}

pub const PLUGIN_ENV: &[&str] = &[
    "PATH",
    "PATHEXT",
    "SystemRoot",
    "SystemDrive",
    "windir",
    "COMSPEC",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
    "USERNAME",
];

/// A job object that ends its processes when its last handle closes, which also covers the end of the host.
pub struct ProcessGroup(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: a job object handle may be used from any thread.
unsafe impl Send for ProcessGroup {}

pub fn spawn_grouped(
    command: &mut std::process::Command,
) -> std::io::Result<(std::process::Child, ProcessGroup)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

    // SAFETY: plain FFI calls with valid pointers; the handle is owned by the returned ProcessGroup.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    let group = ProcessGroup(job);
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: `limits` is a valid structure of the size passed.
    let configured = unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if configured == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut child = command.spawn()?;
    // SAFETY: both handles are valid for the duration of the call.
    if unsafe { AssignProcessToJobObject(job, child.as_raw_handle()) } == 0 {
        let error = std::io::Error::last_os_error();
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    Ok((child, group))
}

impl ProcessGroup {
    pub fn terminate(&self, child: &mut std::process::Child) {
        // SAFETY: the job handle is valid until drop.
        unsafe { windows_sys::Win32::System::JobObjects::TerminateJobObject(self.0, 1) };
        let _ = child.wait();
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        // SAFETY: the handle was created by CreateJobObjectW and is closed exactly once.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

/// Long paths work for files, but CreateProcess refuses a working directory beyond MAX_PATH.
pub fn working_dir_too_long(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;

    path.as_os_str().encode_wide().count() > 258
}
