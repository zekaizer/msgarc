//! The control channel on Windows: a named pipe that only the user can open (Phase 0, spike 7).
//!
//! The pipe is created as the first instance, owned by the user, with an access list that names only the
//! user, and it rejects remote clients. A client checks that the pipe is owned by its own user before it
//! sends anything; the daemon reads the client's user from the pipe after the first line.

use std::ffi::c_void;
use std::io::{self, BufRead, Write};
use std::os::windows::io::AsRawHandle;
use std::ptr::null_mut;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    EqualSid, GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    RevertToSelf, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::System::Pipes::{ImpersonateNamedPipeClient, WaitNamedPipeW};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, OpenProcessToken, OpenThreadToken,
};

use super::control::{ConnectError, ListenError, MAX_REQUEST_BYTES};

const ERROR_FILE_NOT_FOUND: i32 = 2;
const ERROR_ACCESS_DENIED: i32 = 5;
const ERROR_PIPE_BUSY: i32 = 231;
const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address(String);

impl std::fmt::Display for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A full name (`\\.\pipe\x`) is taken as it is; a bare name is put under `\\.\pipe\`.
pub fn parse_address(text: &str) -> Address {
    if text.starts_with(r"\\") {
        Address(text.to_string())
    } else {
        Address(format!(r"\\.\pipe\{text}"))
    }
}

/// `\\.\pipe\msgarc-<user>`. The owner check, not the name, keeps other users out.
pub fn default_address() -> Address {
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".to_string());
    parse_address(&format!("msgarc-{user}"))
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// The user SID of a token, as bytes, so that it outlives the token buffer.
fn token_user(token: HANDLE) -> io::Result<Vec<u8>> {
    let mut len = 0u32;
    // SAFETY: a null buffer with length 0 asks for the required size.
    unsafe { GetTokenInformation(token, TokenUser, null_mut(), 0, &mut len) };
    let mut buffer = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: `buffer` holds at least `len` writable bytes and is aligned for TOKEN_USER.
    if unsafe { GetTokenInformation(token, TokenUser, buffer.as_mut_ptr().cast(), len, &mut len) }
        == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the buffer was filled for TokenUser; the SID it points to lies inside the buffer.
    let sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    Ok(sid_bytes(sid))
}

fn sid_bytes(sid: PSID) -> Vec<u8> {
    // SAFETY: `sid` is a valid SID; GetLengthSid reads its header.
    let len = unsafe { windows_sys::Win32::Security::GetLengthSid(sid) } as usize;
    // SAFETY: the SID is `len` bytes long.
    unsafe { std::slice::from_raw_parts(sid.cast::<u8>(), len) }.to_vec()
}

fn own_user() -> io::Result<Vec<u8>> {
    let mut token = null_mut();
    // SAFETY: the pseudo handle of the current process is always valid.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let user = token_user(token);
    // SAFETY: `token` was opened above.
    unsafe { CloseHandle(token) };
    user
}

fn sid_string(sid: &[u8]) -> io::Result<String> {
    let mut text = null_mut();
    // SAFETY: `sid` holds a valid SID; on success the result is a LocalAlloc'ed NUL-terminated string.
    if unsafe { ConvertSidToStringSidW(sid.as_ptr() as PSID, &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut len = 0;
    // SAFETY: the string is NUL-terminated.
    while unsafe { *text.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: `len` code units were just read; the string is freed exactly once.
    let copy = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
    unsafe { LocalFree(text.cast()) };
    Ok(copy)
}

fn same_sid(a: &[u8], b: &[u8]) -> bool {
    // SAFETY: both hold valid SIDs.
    unsafe { EqualSid(a.as_ptr() as PSID, b.as_ptr() as PSID) != 0 }
}

/// The owner of a pipe handle. A pipe created by another user, or by an elevated process without an
/// explicit owner, has a different one.
fn pipe_owner(pipe: HANDLE) -> io::Result<Vec<u8>> {
    let mut owner: PSID = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: the out-pointers are valid; `descriptor` is freed below and `owner` points into it.
    let status = unsafe {
        GetSecurityInfo(
            pipe,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let bytes = sid_bytes(owner);
    // SAFETY: `descriptor` was allocated by GetSecurityInfo.
    unsafe { LocalFree(descriptor) };
    Ok(bytes)
}

pub struct Listener {
    name: String,
    next: NamedPipeServer,
    user: Vec<u8>,
    sddl: Vec<u16>,
}

fn create(name: &str, first: bool, sddl: &[u16]) -> io::Result<NamedPipeServer> {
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
    let mut options = ServerOptions::new();
    options
        .first_pipe_instance(first)
        .reject_remote_clients(true);
    // SAFETY: `attributes` is a valid SECURITY_ATTRIBUTES for the duration of the call.
    let server = unsafe {
        options.create_with_security_attributes_raw(name, (&raw mut attributes).cast::<c_void>())
    };
    // SAFETY: `descriptor` was allocated by the conversion above.
    unsafe { LocalFree(descriptor) };
    server
}

pub async fn listen(address: &Address) -> Result<Listener, ListenError> {
    let user =
        own_user().map_err(|e| ListenError::Other(format!("reading the current user: {e}")))?;
    let sid = sid_string(&user)
        .map_err(|e| ListenError::Other(format!("reading the current user: {e}")))?;
    // The user owns the pipe and is the only entry of its access list (Phase 0: an elevated process
    // would otherwise make the Administrators group the owner).
    let sddl = wide(&format!("O:{sid}D:P(A;;GA;;;{sid})"));
    match create(&address.0, true, &sddl) {
        Ok(next) => Ok(Listener {
            name: address.0.clone(),
            next,
            user,
            sddl,
        }),
        Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED) => Err(ListenError::AlreadyRunning),
        Err(e) => Err(ListenError::Other(format!(
            "creating the pipe {}: {e}",
            address.0
        ))),
    }
}

impl Listener {
    pub async fn accept(&mut self) -> io::Result<Connection> {
        self.next.connect().await?;
        let following = create(&self.name, false, &self.sddl)?;
        let pipe = std::mem::replace(&mut self.next, following);
        Ok(Connection {
            pipe: BufReader::new(pipe),
            same_user: false,
            daemon_user: self.user.clone(),
        })
    }

    pub fn close(self) {}
}

pub struct Connection {
    pipe: BufReader<NamedPipeServer>,
    same_user: bool,
    daemon_user: Vec<u8>,
}

/// The user of the client at the other end. Impersonation needs a message read from the pipe first.
fn client_user(pipe: HANDLE) -> io::Result<Vec<u8>> {
    // SAFETY: `pipe` is the connected server end; the thread reverts before returning.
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
        let user = token_user(token);
        CloseHandle(token);
        user
    }
}

impl Connection {
    pub async fn read_request(&mut self) -> io::Result<String> {
        let mut line = String::new();
        (&mut self.pipe)
            .take(MAX_REQUEST_BYTES as u64)
            .read_line(&mut line)
            .await?;
        // Impersonation is per thread and nothing awaits between it and the revert.
        self.same_user = client_user(self.pipe.get_ref().as_raw_handle())
            .is_ok_and(|user| same_sid(&user, &self.daemon_user));
        Ok(line.trim_end_matches(['\r', '\n']).to_string())
    }

    pub fn peer_is_same_user(&self) -> bool {
        self.same_user
    }

    pub async fn send(&mut self, line: &str) -> io::Result<()> {
        let pipe = self.pipe.get_mut();
        pipe.write_all(format!("{line}\n").as_bytes()).await?;
        pipe.flush().await
    }

    /// Waits for the client to close its end; disconnecting first could drop an unread answer.
    pub async fn finish(mut self) {
        let mut rest = [0u8; 64];
        let _ = tokio::time::timeout(Duration::from_secs(2), self.pipe.read(&mut rest)).await;
        let _ = self.pipe.get_ref().disconnect();
    }
}

pub struct Client {
    reader: io::BufReader<std::fs::File>,
    writer: std::fs::File,
}

pub fn connect(address: &Address) -> Result<Client, ConnectError> {
    use std::os::windows::fs::OpenOptionsExt;

    let mut attempts = 0;
    let file = loop {
        // Identification level: a process that took the pipe name cannot act with this user's rights.
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(&address.0)
        {
            Ok(file) => break file,
            Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) => {
                return Err(ConnectError::NotRunning);
            }
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempts < 10 => {
                attempts += 1;
                let name = wide(&address.0);
                // SAFETY: `name` is NUL-terminated.
                unsafe { WaitNamedPipeW(name.as_ptr(), 1000) };
            }
            Err(e) => return Err(ConnectError::Io(e)),
        }
    };
    let owner = pipe_owner(file.as_raw_handle()).map_err(ConnectError::Io)?;
    let me = own_user().map_err(ConnectError::Io)?;
    if !same_sid(&owner, &me) {
        return Err(ConnectError::OtherOwner);
    }
    let writer = file.try_clone().map_err(ConnectError::Io)?;
    Ok(Client {
        reader: io::BufReader::new(file),
        writer,
    })
}

impl Client {
    pub fn send(&mut self, line: &str) -> io::Result<()> {
        self.writer.write_all(format!("{line}\n").as_bytes())
    }

    pub fn read_line(&mut self) -> io::Result<Option<String>> {
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => Ok(None),
            Ok(_) => Ok(Some(line.trim_end_matches(['\r', '\n']).to_string())),
            // The daemon disconnected after its last line.
            Err(e) if e.raw_os_error() == Some(109) => Ok(None),
            Err(e) => Err(e),
        }
    }
}
