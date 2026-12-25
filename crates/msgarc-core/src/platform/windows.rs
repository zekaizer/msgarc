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

pub struct Detached {
    process: windows_sys::Win32::Foundation::HANDLE,
    id: u32,
}

// SAFETY: a process handle may be used from any thread.
unsafe impl Send for Detached {}

/// Quotes one argument the way the C runtime splits a command line.
fn quote(argument: &str) -> String {
    if !argument.is_empty() && !argument.contains([' ', '\t', '"']) {
        return argument.to_string();
    }
    let mut out = String::from('"');
    let mut backslashes = 0;
    for c in argument.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            c => {
                out.push_str(&"\\".repeat(backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

pub fn spawn_detached(program: &Path, args: &[&str]) -> std::io::Result<Detached> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CreateProcessW, DETACHED_PROCESS,
        PROCESS_INFORMATION, STARTUPINFOW,
    };

    let program_text = program
        .to_str()
        .ok_or_else(|| std::io::Error::other("the program path is not Unicode"))?;
    let line: Vec<String> = std::iter::once(program_text)
        .chain(args.iter().copied())
        .map(quote)
        .collect();
    let application: Vec<u16> = program.as_os_str().encode_wide().chain([0]).collect();
    const ERROR_ACCESS_DENIED: i32 = 5;
    // Breaking away keeps the daemon alive when the starter's job ends, such as an SSH session.
    // A job that forbids it refuses the flag; the daemon then lives as long as that job.
    for flags in [
        DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB,
        DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
    ] {
        let mut command_line: Vec<u16> = line.join(" ").encode_utf16().chain([0]).collect();
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            ..Default::default()
        };
        let mut info = PROCESS_INFORMATION::default();
        // SAFETY: every pointer is valid for the call. Handles are not inherited (FALSE), so the daemon
        // holds nothing of the starter, whose pipes can close when it exits.
        let created = unsafe {
            CreateProcessW(
                application.as_ptr(),
                command_line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                flags,
                std::ptr::null(),
                std::ptr::null(),
                &startup,
                &mut info,
            )
        };
        if created != 0 {
            // SAFETY: the thread handle is not needed and is closed once.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(info.hThread) };
            return Ok(Detached {
                process: info.hProcess,
                id: info.dwProcessId,
            });
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_ACCESS_DENIED)
            || flags & CREATE_BREAKAWAY_FROM_JOB == 0
        {
            return Err(error);
        }
    }
    unreachable!("the second attempt returns")
}

impl Detached {
    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn exit_code(&mut self) -> Option<Option<i32>> {
        use windows_sys::Win32::Foundation::STILL_ACTIVE;
        use windows_sys::Win32::System::Threading::GetExitCodeProcess;

        let mut code = 0u32;
        // SAFETY: the process handle is valid until drop.
        if unsafe { GetExitCodeProcess(self.process, &mut code) } == 0
            || code == STILL_ACTIVE as u32
        {
            return None;
        }
        Some(Some(code as i32))
    }
}

impl Drop for Detached {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateProcessW and is closed once.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.process) };
    }
}

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "msgarc";

/// The command line the Run key holds: `msgarc start` at logon (Phase 0: no elevation needed).
pub fn run_key_command(program: &Path) -> String {
    format!("{} start", quote(&program.to_string_lossy()))
}

fn wide_text(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

pub fn autostart_enable(
    program: &Path,
    _running: bool,
) -> Result<super::autostart::Enabled, String> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, REG_SZ, RegSetKeyValueW};

    let data = wide_text(&run_key_command(program));
    let (key, value) = (wide_text(RUN_KEY), wide_text(RUN_VALUE));
    // SAFETY: every pointer is valid and NUL-terminated; the size counts the bytes of `data`.
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            REG_SZ,
            data.as_ptr().cast(),
            (data.len() * 2) as u32,
        )
    };
    if status != 0 {
        return Err(format!(
            "writing HKCU\\{RUN_KEY}\\{RUN_VALUE}: {}",
            std::io::Error::from_raw_os_error(status as i32)
        ));
    }
    Ok(super::autostart::Enabled {
        registered: format!("HKCU\\{RUN_KEY}\\{RUN_VALUE}"),
        notes: vec![
            "the daemon starts at the next logon; `msgarc start` starts it now".to_string(),
        ],
    })
}

pub fn autostart_disable() -> Result<(), String> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteKeyValueW};

    const ERROR_FILE_NOT_FOUND: u32 = 2;
    let (key, value) = (wide_text(RUN_KEY), wide_text(RUN_VALUE));
    // SAFETY: both names are NUL-terminated.
    let status = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), value.as_ptr()) };
    if status != 0 && status != ERROR_FILE_NOT_FOUND {
        return Err(format!(
            "removing HKCU\\{RUN_KEY}\\{RUN_VALUE}: {}",
            std::io::Error::from_raw_os_error(status as i32)
        ));
    }
    Ok(())
}

pub fn autostart_manages_start() -> bool {
    false
}

pub fn autostart_start() -> Result<(), String> {
    Err("no service manager starts the daemon on Windows".to_string())
}

pub fn exposure(path: &Path) -> std::io::Result<super::Exposure> {
    std::fs::metadata(path).map(|_| super::Exposure::Private)
}

pub fn link_target(_path: &Path) -> Option<PathBuf> {
    None
}

pub fn file_id(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let file = std::fs::File::open(path)?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle stays open for the call and `info` is a valid structure to fill.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    Ok((u64::from(info.dwVolumeSerialNumber), index))
}

pub async fn stop_signal() {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
}

pub fn restrict_new_files() {}

#[cfg(test)]
pub mod testing {
    use std::path::{Path, PathBuf};

    macro_rules! root {
        () => {
            "C:"
        };
    }
    pub(crate) use root;

    pub const OPEN_DATABASES_CAN_BE_REMOVED: bool = false;

    pub fn control_address(_dir: &Path, n: usize) -> String {
        format!("msgarc-core-test-{}-{n}", std::process::id())
    }

    /// Spelled as the default `PATHEXT` of `executable_in` spells the extension, so that the path
    /// the lookup returns equals this one.
    pub fn executable(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(format!("{name}.EXE"));
        std::fs::write(&path, "").unwrap();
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
    fn arguments_are_quoted_for_the_c_runtime() {
        assert_eq!(quote("plain"), "plain");
        assert_eq!(
            quote(r"C:\Program Files\msgarc\msgarc.exe"),
            r#""C:\Program Files\msgarc\msgarc.exe""#
        );
        assert_eq!(quote(""), r#""""#);
        assert_eq!(quote(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quote(r"ends with\ "), r#""ends with\ ""#);
        assert_eq!(quote(r"dir with space\"), r#""dir with space\\""#);
    }

    #[test]
    fn the_run_key_starts_this_executable() {
        assert_eq!(
            run_key_command(Path::new(r"C:\Users\me\bin\msgarc.exe")),
            r"C:\Users\me\bin\msgarc.exe start"
        );
        assert_eq!(
            run_key_command(Path::new(r"C:\Program Files\msgarc\msgarc.exe")),
            r#""C:\Program Files\msgarc\msgarc.exe" start"#
        );
    }
}
