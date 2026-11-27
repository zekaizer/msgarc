//! Control channel checks: one JSON line in, one JSON line out, with the peer verified on both sides.
//!
//! Unix: a socket file guarded by a lock file. Windows: a named pipe created as the first instance.

use crate::Result;

struct Options {
    target: String,
    payload: String,
    /// Unix: socket mode 0666 in a 0755 directory, so that another user can reach the peer check.
    open: bool,
    no_peer_check: bool,
    /// Windows: which security descriptor the pipe gets.
    sd: String,
    /// Windows: do not set PIPE_REJECT_REMOTE_CLIENTS.
    allow_remote: bool,
}

fn parse(args: &[String]) -> Result<Options> {
    let mut options = Options {
        target: String::new(),
        payload: String::new(),
        open: false,
        no_peer_check: false,
        sd: "user-owner".into(),
        allow_remote: false,
    };
    let mut positional = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--open" => options.open = true,
            "--no-peer-check" => options.no_peer_check = true,
            "--allow-remote" => options.allow_remote = true,
            "--sd" => options.sd = it.next().ok_or("--sd needs a value")?.clone(),
            other => positional.push(other.to_string()),
        }
    }
    let mut positional = positional.into_iter();
    options.target = positional.next().ok_or("missing name or path")?;
    // A bare word is shorthand for an op, so that a payload survives shells that mangle quotes.
    options.payload = match positional.next() {
        Some(json) if json.starts_with('{') => json,
        Some(op) => format!("{{\"op\":\"{op}\"}}"),
        None => "{\"op\":\"status\"}".to_string(),
    };
    Ok(options)
}

fn runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub fn serve(args: &[String]) -> Result {
    runtime()?.block_on(imp::serve(parse(args)?))
}

pub fn call(args: &[String]) -> Result {
    runtime()?.block_on(imp::call(parse(args)?))
}

pub fn whoami() -> Result {
    imp::whoami()
}

/// One line that identifies the user and privilege level of this process.
pub fn describe_self() -> String {
    imp::describe_self()
}

/// Returns the response line and, for `stop` and `crash`, the exit code the server leaves with.
fn respond(line: &str, peer: &str) -> (String, Option<i32>) {
    let request: serde_json::Value = serde_json::from_str(line).unwrap_or_default();
    let op = request["op"].as_str().unwrap_or("");
    let exit = match op {
        "stop" => Some(0),
        "crash" => Some(7),
        _ => None,
    };
    let response = serde_json::json!({"ok": true, "data": {"op": op, "peer": peer, "server_pid": std::process::id()}});
    (format!("{response}\n"), exit)
}

const REJECTED: &str =
    "{\"ok\":false,\"error\":{\"code\":\"peer\",\"message\":\"peer runs as another user\"}}\n";

#[cfg(unix)]
mod imp {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{UnixListener, UnixStream};
    use tokio::signal::unix::{SignalKind, signal};

    use super::{Options, REJECTED, respond};
    use crate::Result;

    fn uid() -> u32 {
        // SAFETY: getuid has no preconditions and cannot fail.
        unsafe { libc::getuid() }
    }

    /// `@runtime` stands for the default location: `$XDG_RUNTIME_DIR`, or `/run/user/<uid>` when it is not set.
    fn resolve(target: &str) -> PathBuf {
        if target != "@runtime" {
            return PathBuf::from(target);
        }
        let (base, source) = match std::env::var_os("XDG_RUNTIME_DIR") {
            Some(dir) => (PathBuf::from(dir), "XDG_RUNTIME_DIR"),
            None => (
                PathBuf::from(format!("/run/user/{}", uid())),
                "fallback /run/user/<uid>",
            ),
        };
        println!("runtime_dir={} ({source})", base.display());
        base.join("msgarc-spike").join("control.sock")
    }

    pub fn describe_self() -> String {
        format!(
            "uid={} XDG_RUNTIME_DIR={:?}",
            uid(),
            std::env::var_os("XDG_RUNTIME_DIR")
        )
    }

    pub fn whoami() -> Result {
        println!("{}", describe_self());
        Ok(())
    }

    pub async fn serve(options: Options) -> Result {
        let path = resolve(&options.target);
        let dir = path.parent().ok_or("socket path has no parent")?;
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(
            dir,
            std::fs::Permissions::from_mode(if options.open { 0o755 } else { 0o700 }),
        )?;
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("lock"))?;
        if let Err(e) = lock.try_lock() {
            return Err(format!("already running ({e})").into());
        }
        let stale = path.exists();
        if stale {
            std::fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        let mode = if options.open { 0o666 } else { 0o600 };
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))?;
        println!(
            "listening path={} mode={mode:o} stale_socket_removed={stale} uid={}",
            path.display(),
            uid()
        );
        let mut terminate = signal(SignalKind::terminate())?;
        loop {
            tokio::select! {
                _ = terminate.recv() => {
                    println!("SIGTERM: stopping");
                    std::fs::remove_file(&path)?;
                    return Ok(());
                }
                accepted = listener.accept() => {
                    let (stream, _) = accepted?;
                    let cred = stream.peer_cred()?;
                    let peer = format!("uid={} pid={}", cred.uid(), cred.pid().unwrap_or(0));
                    let (reader, mut writer) = stream.into_split();
                    let mut line = String::new();
                    // A failure on one connection must not take the server down.
                    let outcome: std::io::Result<Option<i32>> = async {
                        BufReader::new(reader).read_line(&mut line).await?;
                        if cred.uid() != uid() && !options.no_peer_check {
                            println!("rejected {peer}");
                            writer.write_all(REJECTED.as_bytes()).await?;
                            return Ok(None);
                        }
                        let (response, exit) = respond(&line, &peer);
                        writer.write_all(response.as_bytes()).await?;
                        writer.shutdown().await?;
                        println!("served {peer} request={}", line.trim());
                        Ok(exit)
                    }
                    .await;
                    let exit = outcome.unwrap_or_else(|e| {
                        println!("connection error from {peer}: {e}");
                        None
                    });
                    if let Some(code) = exit {
                        if code == 0 {
                            std::fs::remove_file(&path)?;
                        }
                        std::process::exit(code);
                    }
                }
            }
        }
    }

    pub async fn call(options: Options) -> Result {
        let path = resolve(&options.target);
        let stream = match UnixStream::connect(&path).await {
            Ok(stream) => stream,
            Err(e) => {
                println!("connect failed: {e} (kind {:?})", e.kind());
                std::process::exit(3);
            }
        };
        let cred = stream.peer_cred()?;
        println!(
            "server uid={} pid={} client uid={}",
            cred.uid(),
            cred.pid().unwrap_or(0),
            uid()
        );
        if cred.uid() != uid() && !options.no_peer_check {
            println!("refusing: the server runs as another user");
            std::process::exit(4);
        }
        let (reader, mut writer) = stream.into_split();
        writer
            .write_all(format!("{}\n", options.payload).as_bytes())
            .await?;
        let mut line = String::new();
        BufReader::new(reader).read_line(&mut line).await?;
        println!("response={}", line.trim());
        Ok(())
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::ptr::null_mut;
    use std::time::Duration;

    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW,
        ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
        SE_KERNEL_OBJECT,
    };
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, GetSidSubAuthority, GetSidSubAuthorityCount,
        GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, RevertToSelf,
        SECURITY_ATTRIBUTES, TOKEN_ELEVATION, TOKEN_INFORMATION_CLASS, TOKEN_MANDATORY_LABEL,
        TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenIntegrityLevel, TokenOwner,
        TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
    use windows_sys::Win32::System::Pipes::{
        GetNamedPipeClientProcessId, GetNamedPipeServerProcessId, ImpersonateNamedPipeClient,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentThread, OpenProcess, OpenProcessToken, OpenThreadToken,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    use super::{Options, REJECTED, respond};
    use crate::Result;

    struct Identity {
        user: String,
        /// The owner that objects created with this token get by default.
        owner: String,
        elevated: bool,
        integrity: u32,
    }

    impl std::fmt::Display for Identity {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "user={} default_owner={} elevated={} integrity={:#x}",
                self.user, self.owner, self.elevated, self.integrity
            )
        }
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    /// Copies a NUL-terminated UTF-16 string and frees it with `LocalFree`.
    ///
    /// SAFETY: `text` must be a NUL-terminated string allocated with `LocalAlloc`.
    unsafe fn take_local_string(text: *mut u16) -> String {
        let mut len = 0;
        // SAFETY: the caller guarantees NUL termination.
        while unsafe { *text.add(len) } != 0 {
            len += 1;
        }
        // SAFETY: `len` code units were just read from `text`.
        let copy = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
        // SAFETY: the caller guarantees a `LocalAlloc` allocation.
        unsafe { LocalFree(text.cast()) };
        copy
    }

    fn sid_string(sid: PSID) -> String {
        let mut text = null_mut();
        // SAFETY: `sid` comes from a token or security descriptor that is alive during the call.
        if unsafe { ConvertSidToStringSidW(sid, &mut text) } == 0 {
            return format!("ERR {}", io::Error::last_os_error());
        }
        // SAFETY: on success the function returns a LocalAlloc'ed NUL-terminated string.
        unsafe { take_local_string(text) }
    }

    /// Returns the token information in a buffer aligned for the structures that are read from it.
    fn token_info(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> io::Result<Vec<u64>> {
        let mut len = 0u32;
        // SAFETY: a null buffer with length 0 asks for the required size.
        unsafe { GetTokenInformation(token, class, null_mut(), 0, &mut len) };
        let mut buffer = vec![0u64; (len as usize).div_ceil(8)];
        // SAFETY: `buffer` holds at least `len` writable bytes.
        if unsafe { GetTokenInformation(token, class, buffer.as_mut_ptr().cast(), len, &mut len) }
            == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(buffer)
    }

    fn identity(token: HANDLE) -> io::Result<Identity> {
        let user = token_info(token, TokenUser)?;
        let owner = token_info(token, TokenOwner)?;
        let elevation = token_info(token, TokenElevation)?;
        let label = token_info(token, TokenIntegrityLevel)?;
        // SAFETY: each buffer was filled by GetTokenInformation for the matching class and is aligned to 8.
        unsafe {
            let label_sid = (*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
            let last = u32::from(*GetSidSubAuthorityCount(label_sid)) - 1;
            Ok(Identity {
                user: sid_string((*user.as_ptr().cast::<TOKEN_USER>()).User.Sid),
                owner: sid_string((*owner.as_ptr().cast::<TOKEN_OWNER>()).Owner),
                elevated: (*elevation.as_ptr().cast::<TOKEN_ELEVATION>()).TokenIsElevated != 0,
                integrity: *GetSidSubAuthority(label_sid, last),
            })
        }
    }

    fn own_identity() -> io::Result<Identity> {
        let mut token = null_mut();
        // SAFETY: the pseudo handle of the current process is always valid.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let result = identity(token);
        // SAFETY: `token` was opened above.
        unsafe { CloseHandle(token) };
        result
    }

    fn process_user(pid: u32) -> String {
        // SAFETY: plain FFI calls; every handle that is opened is closed below.
        unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process.is_null() {
                return format!("ERR OpenProcess: {}", io::Error::last_os_error());
            }
            let mut token = null_mut();
            let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token);
            let error = io::Error::last_os_error();
            CloseHandle(process);
            if opened == 0 {
                return format!("ERR OpenProcessToken: {error}");
            }
            let result = identity(token)
                .map(|i| i.user)
                .unwrap_or_else(|e| format!("ERR {e}"));
            CloseHandle(token);
            result
        }
    }

    /// Must run after the first read from the pipe, and with no await before the thread reverts.
    fn client_identity(pipe: HANDLE) -> io::Result<Identity> {
        // SAFETY: `pipe` is the server end of a connected pipe; the thread reverts before returning.
        unsafe {
            if ImpersonateNamedPipeClient(pipe) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut token = null_mut();
            let opened = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token);
            let error = io::Error::last_os_error();
            RevertToSelf();
            if opened == 0 {
                return Err(error);
            }
            let result = identity(token);
            CloseHandle(token);
            result
        }
    }

    /// Returns the owner SID and the SDDL of the owner and DACL of a pipe handle.
    fn pipe_security(pipe: HANDLE) -> (String, String) {
        let mut owner: PSID = null_mut();
        let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
        let wanted = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        // SAFETY: the out-pointers are valid; `descriptor` is freed below.
        let status = unsafe {
            GetSecurityInfo(
                pipe,
                SE_KERNEL_OBJECT,
                wanted,
                &mut owner,
                null_mut(),
                null_mut(),
                null_mut(),
                &mut descriptor,
            )
        };
        if status != 0 {
            let error = format!("ERR {}", io::Error::from_raw_os_error(status as i32));
            return (error.clone(), error);
        }
        let owner_text = sid_string(owner);
        let mut sddl = null_mut();
        // SAFETY: `descriptor` is the valid descriptor returned above.
        let converted = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                descriptor,
                SDDL_REVISION_1,
                wanted,
                &mut sddl,
                null_mut(),
            )
        };
        let sddl_text = if converted == 0 {
            format!("ERR {}", io::Error::last_os_error())
        } else {
            // SAFETY: on success the function returns a LocalAlloc'ed NUL-terminated string.
            unsafe { take_local_string(sddl) }
        };
        // SAFETY: `descriptor` was allocated by GetSecurityInfo.
        unsafe { LocalFree(descriptor) };
        (owner_text, sddl_text)
    }

    fn pipe_name(target: &str) -> String {
        if target.starts_with(r"\\") {
            target.to_string()
        } else {
            format!(r"\\.\pipe\{target}")
        }
    }

    fn create_server(
        name: &str,
        first: bool,
        sd: &str,
        user: &str,
        allow_remote: bool,
    ) -> io::Result<NamedPipeServer> {
        let mut options = ServerOptions::new();
        options
            .first_pipe_instance(first)
            .reject_remote_clients(!allow_remote);
        let sddl = match sd {
            "default" => return options.create(name),
            "user" => format!("D:P(A;;GA;;;{user})"),
            "user-owner" => format!("O:{user}D:P(A;;GA;;;{user})"),
            "everyone" => "D:P(A;;GA;;;WD)".to_string(),
            other => return Err(io::Error::other(format!("unknown --sd {other}"))),
        };
        let sddl = wide(&sddl);
        let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: `sddl` is NUL-terminated and `descriptor` is a valid out-pointer.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        // SAFETY: `attributes` points to a valid SECURITY_ATTRIBUTES for the duration of the call.
        let result = unsafe {
            options
                .create_with_security_attributes_raw(name, (&raw mut attributes).cast::<c_void>())
        };
        // SAFETY: `descriptor` was allocated by the conversion above.
        unsafe { LocalFree(descriptor) };
        result
    }

    pub fn describe_self() -> String {
        own_identity()
            .map(|i| i.to_string())
            .unwrap_or_else(|e| format!("ERR {e}"))
    }

    pub fn whoami() -> Result {
        println!("{}", describe_self());
        Ok(())
    }

    pub async fn serve(options: Options) -> Result {
        let name = pipe_name(&options.target);
        let me = own_identity()?;
        println!("server {me}");
        let mut server =
            match create_server(&name, true, &options.sd, &me.user, options.allow_remote) {
                Ok(server) => server,
                Err(e) => {
                    println!("create failed: {e}");
                    return Err("already running, or the name is taken".into());
                }
            };
        let (owner, sddl) = pipe_security(server.as_raw_handle());
        println!(
            "listening name={name} sd_mode={} pipe_owner={owner} sddl={sddl}",
            options.sd
        );
        loop {
            server.connect().await?;
            let next = create_server(&name, false, &options.sd, &me.user, options.allow_remote)?;
            let mut connection = std::mem::replace(&mut server, next);
            let mut line = String::new();
            if let Err(e) = BufReader::new(&mut connection).read_line(&mut line).await {
                println!("connection error before the request: {e}");
                continue;
            }
            if line.is_empty() {
                println!("client closed without a request");
                let _ = connection.disconnect();
                continue;
            }
            let handle = connection.as_raw_handle();
            let mut pid = 0u32;
            // SAFETY: `handle` is the connected server end and `pid` is a valid out-pointer.
            unsafe { GetNamedPipeClientProcessId(handle, &mut pid) };
            let client = client_identity(handle);
            let peer = match &client {
                Ok(identity) => format!("{identity} pid={pid}"),
                Err(e) => format!("ERR {e} pid={pid}"),
            };
            let same_user = client.is_ok_and(|identity| identity.user == me.user);
            let (response, exit) = if same_user || options.no_peer_check {
                println!("served {peer} request={}", line.trim());
                respond(&line, &peer)
            } else {
                println!("rejected {peer}");
                (REJECTED.to_string(), None)
            };
            if let Err(e) = connection.write_all(response.as_bytes()).await {
                println!("connection error while answering: {e}");
            }
            // The client closes after reading; disconnecting earlier could drop the unread response.
            let _ =
                tokio::time::timeout(Duration::from_secs(2), connection.read(&mut [0u8; 1])).await;
            let _ = connection.disconnect();
            if let Some(code) = exit {
                std::process::exit(code);
            }
        }
    }

    pub async fn call(options: Options) -> Result {
        let name = pipe_name(&options.target);
        let me = own_identity()?;
        println!("client {me}");
        let mut client_options = ClientOptions::new();
        client_options.security_qos_flags(SECURITY_IDENTIFICATION);
        let mut client = match client_options.open(&name) {
            Ok(client) => client,
            Err(e) => {
                println!("connect failed: {e}");
                std::process::exit(3);
            }
        };
        let handle = client.as_raw_handle();
        let (owner, sddl) = pipe_security(handle);
        let mut pid = 0u32;
        // SAFETY: `handle` is the connected client end and `pid` is a valid out-pointer.
        unsafe { GetNamedPipeServerProcessId(handle, &mut pid) };
        println!(
            "pipe_owner={owner} sddl={sddl} server_pid={pid} server_user={}",
            process_user(pid)
        );
        if owner != me.user && !options.no_peer_check {
            println!("refusing: the pipe owner is not the current user");
            std::process::exit(4);
        }
        client
            .write_all(format!("{}\n", options.payload).as_bytes())
            .await?;
        let mut line = String::new();
        BufReader::new(&mut client).read_line(&mut line).await?;
        println!("response={}", line.trim());
        Ok(())
    }
}
