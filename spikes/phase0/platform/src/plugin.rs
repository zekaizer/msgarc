//! Plugin execution checks: environment, encodings, byte exactness, lingering processes.

use std::io::{Read, Write};
use std::process::{Command, Stdio};

use sha2::{Digest, Sha256};

use crate::Result;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Runs a command the way the host would run a plugin and reports what came back on stdout, byte for byte.
pub fn run_plugin(args: &[String]) -> Result {
    let split = args.iter().position(|a| a == "--").ok_or("missing --")?;
    let (options, command) = (&args[..split], &args[split + 1..]);
    let mut cmd = Command::new(command.first().ok_or("missing command")?);
    cmd.args(&command[1..]);
    let mut stdin_text = String::new();
    let mut it = options.iter();
    while let Some(option) = it.next() {
        let value = it.next().ok_or("option needs a value")?;
        match option.as_str() {
            "--env" => {
                let (k, v) = value.split_once('=').ok_or("--env K=V")?;
                cmd.env(k, v);
            }
            "--unset" => {
                cmd.env_remove(value);
            }
            "--cwd" => {
                cmd.current_dir(value);
            }
            "--stdin" => stdin_text = value.clone(),
            "--stdin-file" => stdin_text = std::fs::read_to_string(value)?,
            other => return Err(format!("unknown option {other}").into()),
        }
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("piped");
    stdin.write_all(stdin_text.as_bytes())?;
    drop(stdin);
    let output = child.wait_with_output()?;
    println!("exit={:?}", output.status.code());
    println!("stdout_len={}", output.stdout.len());
    println!("stdout_sha256={}", hex(&Sha256::digest(&output.stdout)));
    println!(
        "stdout_utf8={}",
        if std::str::from_utf8(&output.stdout).is_ok() {
            "valid"
        } else {
            "invalid"
        }
    );
    println!(
        "stdout_hex_head={}",
        hex(&output.stdout[..output.stdout.len().min(96)])
    );
    println!(
        "stdout_text={}",
        String::from_utf8_lossy(&output.stdout[..output.stdout.len().min(400)]).trim_end()
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    println!("stderr_last={}", stderr.lines().last().unwrap_or(""));
    Ok(())
}

/// Deterministic bytes: every value from 0 to 255 in a fixed pseudo-random order, including NUL, CR, LF and 0x1A.
fn pattern(len: usize) -> Vec<u8> {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

/// Writes `count` pattern bytes to stdout. With `--expect`, prints the digest instead of the bytes.
pub fn emit(args: &[String]) -> Result {
    let count: usize = args.first().ok_or("emit <byte count>")?.parse()?;
    let bytes = pattern(count);
    if args.get(1).map(String::as_str) == Some("--expect") {
        println!(
            "len={} sha256={}",
            bytes.len(),
            hex(&Sha256::digest(&bytes))
        );
    } else {
        let mut out = std::io::stdout().lock();
        out.write_all(&bytes)?;
        out.flush()?;
    }
    Ok(())
}

/// Prints the length and digest of everything read from stdin.
pub fn digest() -> Result {
    let mut bytes = Vec::new();
    std::io::stdin().lock().read_to_end(&mut bytes)?;
    println!(
        "len={} sha256={}",
        bytes.len(),
        hex(&Sha256::digest(&bytes))
    );
    if let Ok(original) = std::env::var("SSH_ORIGINAL_COMMAND") {
        println!("ssh_original_command={original}");
    }
    Ok(())
}

/// Stays alive after writing its pid, to see what a dropped connection does to a remote plugin.
///   write: writes a line to stdout every second and exits when a write fails
///   read:  blocks on stdin and exits at end of input
///   sleep: touches neither stream
pub fn linger(args: &[String]) -> Result {
    let pid_file = args.first().ok_or("linger <pid file> write|read|sleep")?;
    std::fs::write(pid_file, std::process::id().to_string())?;
    match args.get(1).map(String::as_str) {
        Some("write") => loop {
            let mut out = std::io::stdout().lock();
            if writeln!(out, "tick").and_then(|()| out.flush()).is_err() {
                std::fs::write(format!("{pid_file}.exit"), "write failed")?;
                return Ok(());
            }
            drop(out);
            std::thread::sleep(std::time::Duration::from_secs(1));
        },
        Some("read") => {
            let mut sink = Vec::new();
            let result = std::io::stdin().lock().read_to_end(&mut sink);
            std::fs::write(
                format!("{pid_file}.exit"),
                format!("stdin ended: {result:?}"),
            )?;
            Ok(())
        }
        Some("sleep") => {
            std::thread::sleep(std::time::Duration::from_secs(600));
            Ok(())
        }
        _ => Err("linger <pid file> write|read|sleep".into()),
    }
}

/// Starts this binary again as a process that has no console and outlives the caller.
pub fn start_detached(args: &[String]) -> Result {
    // `--marker <file>` records who started this and whether a console window was shown for it.
    let args = match args {
        [flag, file, rest @ ..] if flag == "--marker" => {
            std::fs::write(
                file,
                format!("{}\n{}\n", crate::control::describe_self(), console_state()),
            )?;
            rest
        }
        _ => args,
    };
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        let breakaway = std::env::var_os("SPIKE_BREAKAWAY").is_some();
        if std::env::var_os("SPIKE_NO_INHERIT").is_some() {
            use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
            use windows_sys::Win32::System::Console::{
                GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
            };
            // std passes bInheritHandles=TRUE, so the child would otherwise hold the caller's pipes open.
            for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                // SAFETY: plain FFI calls on this process's own standard handles.
                unsafe { SetHandleInformation(GetStdHandle(id), HANDLE_FLAG_INHERIT, 0) };
            }
        }
        cmd.creation_flags(
            DETACHED_PROCESS
                | CREATE_NEW_PROCESS_GROUP
                | if breakaway {
                    CREATE_BREAKAWAY_FROM_JOB
                } else {
                    0
                },
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let child = cmd.spawn()?;
    println!("started pid={}", child.id());
    Ok(())
}

#[cfg(windows)]
fn console_state() -> String {
    use windows_sys::Win32::System::Console::GetConsoleWindow;
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible;

    let mut session = 0u32;
    // SAFETY: plain FFI calls; `session` is a valid out-pointer and a null window handle is checked first.
    unsafe {
        ProcessIdToSessionId(std::process::id(), &mut session);
        let window = GetConsoleWindow();
        let visible = !window.is_null() && IsWindowVisible(window) != 0;
        format!(
            "session={session} console_window={} visible={visible}",
            !window.is_null()
        )
    }
}

#[cfg(unix)]
fn console_state() -> String {
    String::new()
}
