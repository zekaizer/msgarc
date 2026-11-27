//! Path handling checks: canonicalization, UNC forms, long paths, drive type.

use std::path::{Component, Path, PathBuf};

use crate::Result;

/// Prints how std sees one path.
pub fn probe(args: &[String]) -> Result {
    let raw = args.first().ok_or("paths probe <path>")?;
    let path = Path::new(raw);
    println!("given={raw}");
    println!("is_absolute={}", path.is_absolute());
    println!("first_component={:?}", path.components().next());
    println!(
        "prefix={}",
        match path.components().next() {
            Some(Component::Prefix(p)) => format!("{:?}", p.kind()),
            _ => "none".into(),
        }
    );
    println!("absolute={}", show(std::path::absolute(path)));
    println!("canonicalize={}", show(std::fs::canonicalize(path)));
    println!(
        "metadata={}",
        std::fs::metadata(path)
            .map(|m| if m.is_dir() { "dir" } else { "file" }.to_string())
            .unwrap_or_else(|e| format!("ERR {e}"))
    );
    println!("is_network={}", is_network(path));
    Ok(())
}

fn show(result: std::io::Result<PathBuf>) -> String {
    match result {
        Ok(p) => p.display().to_string(),
        Err(e) => format!("ERR {e}"),
    }
}

/// The design's rule for a network DB: the path is UNC, or its drive is a remote drive.
#[cfg(windows)]
fn is_network(path: &Path) -> String {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Prefix;
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;

    let Ok(absolute) = std::path::absolute(path) else {
        return "unknown".into();
    };
    match absolute.components().next() {
        Some(Component::Prefix(p)) => match p.kind() {
            Prefix::UNC(..) | Prefix::VerbatimUNC(..) => "yes (UNC)".into(),
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                let root: Vec<u16> = std::ffi::OsString::from(format!("{}:\\", letter as char))
                    .encode_wide()
                    .chain([0])
                    .collect();
                // SAFETY: `root` is a NUL-terminated UTF-16 string that lives across the call.
                let kind = unsafe { GetDriveTypeW(root.as_ptr()) };
                const DRIVE_REMOTE: u32 = 4;
                format!(
                    "{} (drive type {kind})",
                    if kind == DRIVE_REMOTE { "yes" } else { "no" }
                )
            }
            other => format!("unknown ({other:?})"),
        },
        _ => "unknown".into(),
    }
}

#[cfg(unix)]
fn is_network(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;

    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return "unknown".into();
    };
    // SAFETY: `c_path` is NUL-terminated and `buf` is a valid out-pointer for the duration of the call.
    let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c_path.as_ptr(), &mut buf) } != 0 {
        return format!("ERR {}", std::io::Error::last_os_error());
    }
    let magic = buf.f_type as u32;
    const NFS: u32 = 0x6969;
    const CIFS: u32 = 0xFF53_4D42;
    const SMB2: u32 = 0xFE53_4D42;
    format!(
        "{} (f_type {magic:#x})",
        if [NFS, CIFS, SMB2].contains(&magic) {
            "yes"
        } else {
            "no"
        }
    )
}

/// Creates, reads back and removes a file whose path is longer than 260 characters, without a `\\?\` prefix.
pub fn long(args: &[String]) -> Result {
    let base = PathBuf::from(args.first().ok_or("paths long <base dir>")?);
    let mut dir = base.join("long-path-check");
    let top = dir.clone();
    while dir.as_os_str().len() < 300 {
        dir.push("segment-0123456789-0123456789-0123456789");
    }
    let file = dir.join("회의록.jsonl");
    println!("path_len={}", file.as_os_str().len());
    let step = |name: &str, result: std::io::Result<String>| match result {
        Ok(detail) => println!("{name}=ok {detail}"),
        Err(e) => println!("{name}=ERR {e}"),
    };
    step(
        "create_dir_all",
        std::fs::create_dir_all(&dir).map(|()| String::new()),
    );
    step(
        "write",
        std::fs::write(&file, "한글 내용\n").map(|()| String::new()),
    );
    step(
        "read",
        std::fs::read_to_string(&file).map(|s| s.trim().to_string()),
    );
    step(
        "read_dir",
        std::fs::read_dir(&dir).map(|d| format!("{} entries", d.count())),
    );
    step(
        "spawn_cwd",
        std::process::Command::new(std::env::current_exe()?)
            .arg("whoami")
            .current_dir(&dir)
            .output()
            .map(|o| format!("exit {:?}", o.status.code())),
    );
    step(
        "remove_dir_all",
        std::fs::remove_dir_all(&top).map(|()| String::new()),
    );
    Ok(())
}
