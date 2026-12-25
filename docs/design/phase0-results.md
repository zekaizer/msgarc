# Phase 0 results

Phase 0 of the [phase plan](overview.md#phase-plan) runs seven spikes before any product code is written. This file records what was run on 2026-11-28, what came out, and what the results change in the design. The spike code is in [`spikes/phase0/`](../../spikes/phase0/); it is a Cargo workspace of its own and is not part of the msgarc build.

## Environment

| | |
|---|---|
| Linux | Ubuntu 26.04, systemd 259, OpenSSH 10.2p1 (client), Python 3.14.4, rustc 1.99.1 |
| Windows | Windows 11 Pro build 26200 in a VM, OpenSSH for Windows 9.5p2 (server), Python 3.13.15, rustc with the MSVC toolchain |
| Crates | rmcp 3.12.0, axum 0.8.9, tokio 1.54.1, rusqlite 0.43.0 with bundled SQLite 3.54.1, windows-sys 0.61.2 |
| MCP client | Claude Code 2.1.332, on Linux |

Every Windows command ran in an OpenSSH session of an administrator account. Such a session holds an elevated token: high integrity, and the Administrators group as the default owner of new objects. A second, standard account was created for the tests and removed afterwards. It ran through scheduled tasks and through one automatic logon, with a medium-integrity token.

## Summary

| # | Spike | Result |
|---|---|---|
| 1 | rmcp server over stdio and HTTP | Works with 2026-07-28 clients and legacy clients, without sessions. Claude Code connects in both modes on both transports |
| 2 | Named pipe and Unix socket round trip | Works on both platforms, including single instance and stale socket recovery |
| 3 | Autostart registration | The systemd user unit and the current-user Run key both work. The Run key needs no elevation |
| 4 | UTF-8 output from a Python plugin | Without `PYTHONUTF8=1` the output is broken on both code pages tested. With it the output is valid UTF-8 |
| 5 | UNC path handling | Works with `std::path::absolute`; `canonicalize` must not be used. Exclusive-lock WAL works on a share |
| 6 | Plugin execution over SSH | Bytes pass unchanged in both directions. Command pinning works. A silent remote process is not cleaned up |
| 7 | Peer verification on the control channel | Works on both platforms. On Windows the pipe must be created with an explicit owner |

## What the results change

These are the points where the design needed a correction or an addition. The design files carry them from this commit on.

1. **`tools/list` cache hints are not set by the SDK as designed.** The `#[tool_handler]` macro of rmcp generates a `list_tools` that answers `ttlMs` 0 and `cacheScope` `public`. The design wants one hour and `private`, so msgarc writes `list_tools` itself.
2. **The named pipe needs an explicit owner.** A pipe created by an elevated process is owned by the Administrators group, not by the user, so the client's owner check fails for the same user. The security descriptor must name the user as owner.
3. **A Unix socket path is limited to 107 bytes.** The default location is far below that; a long `XDG_RUNTIME_DIR` is not.
4. **An error on one control connection must not end the daemon.** The first version of the spike server exited with a broken-pipe error when a client hung up before reading the answer.
5. **A plugin's working directory is limited to 260 characters on Windows**, although file access through long paths works. A `cmd.exe`-based plugin cannot have a UNC working directory at all.
6. **`msgarc start` does not work inside a Windows OpenSSH session.** The detached process is killed when the session ends. If it leaves the session's job object it survives, but then the `ssh` command does not return. Phase 2 resolved this: created with `CreateProcessW` without handle inheritance and outside the job object, the daemon survives and `ssh` returns.
7. **With PowerShell as the remote default shell, the exit code of a remote plugin is reduced to 0 or 1.** Only zero versus non-zero is reliable across shells.
8. **A remote plugin that neither reads nor writes survives a dropped connection.** The rule that a remote plugin must exit when a write fails is confirmed and is the only cleanup there is.
9. **An HTTP bind beyond loopback needs rmcp's host allowlist.** rmcp accepts only loopback `Host` values by default and checks `Origin` only when an allowlist is configured.

## 1. rmcp server over stdio and HTTP

`spikes/phase0/mcp` is a server with two tools. `probe.py` drives it as a 2026-07-28 client and as a 2025-11-25 client.

**The four questions of [mcp.md](mcp.md#protocol-version-2026-07-28).**

- rmcp 3.12.0 on crates.io contains protocol version 2026-07-28 and `server/discover`. The features used are `server`, `macros`, `transport-io` and `transport-streamable-http-server`, with the default features off.
- The configuration that accepts legacy clients without sessions is `with_legacy_session_mode(false)` and `with_json_response(true)`. With it, a legacy `initialize` is answered without an `Mcp-Session-Id`, and the following `tools/list` and `tools/call` succeed without one.
- The server answers `server/discover` on stdio. A 2026-07-28 client can call `tools/list` and `tools/call` on stdio with no `initialize`.
- Claude Code 2.1.332 connects with the new protocol version on both transports. On HTTP and on stdio it sent `server/discover`, `tools/list` and `tools/call`, each carrying version 2026-07-28 and no session. With `MCP_PROTOCOL_NEGOTIATION=legacy` it sent `initialize` with 2025-11-25, `notifications/initialized`, `tools/list` and `tools/call`, and both transports worked again. The `Authorization: Bearer` header from its configuration arrived on every HTTP request. Tool results with Korean text arrived unchanged.

**Mounting on axum 0.8.** `StreamableHttpService::new(factory, session_manager, config)` is a tower service; `Router::new().nest_service("/mcp", service)` mounts it.

**The 27 checks of `probe.py`** pass on Linux and on Windows.

| Area | Observed |
|---|---|
| New protocol, HTTP | `server/discover` lists five supported versions. `tools/list` works without `initialize`. The answer is one `application/json` body. No session id is issued. A `tools/call` whose `Mcp-Name` header differs from the body is rejected with status 400 and error code -32020 |
| Legacy, HTTP | `initialize` negotiates 2025-11-25 with no session id. `notifications/initialized` is answered with 202. A request with no version header at all is accepted |
| stdio | Both protocol generations work. The process exits with code 0 when stdin closes |
| Results | 2026-07-28 results carry `resultType: complete`; legacy results do not, and they carry no cache hints |
| HTTP guards | A foreign `Origin` is answered with 403 once an allowlist is set, and a loopback `Origin` is accepted. A foreign `Host` is answered with 403. `GET` (the SSE stream) is answered with 405; Claude Code in legacy mode tries it once and carries on |

## 2 and 7. Control channel and peer verification

`spike-platform control serve` and `control call` exchange one JSON line each way.

### Linux: Unix domain socket

| Check | Observed |
|---|---|
| Round trip | Works. The socket has mode 0600 in a directory of mode 0700 |
| Second instance | The lock file is held, so the second daemon exits with "already running" |
| Abnormal exit | After `kill -9` the socket file remains and a client gets "connection refused". The next daemon takes the lock, removes the stale socket and starts |
| No daemon | The client gets "no such file" and exits with code 3 |
| `stop` and SIGTERM | Both end the daemon with exit code 0 and remove the socket |
| Path length | A 107-byte path binds. A 108-byte path is refused |
| No `XDG_RUNTIME_DIR` | A client started without the variable finds the socket through `/run/user/<uid>` |

Peer verification was tested from a container that shares the socket directory and runs as another uid.

| Setup | Observed |
|---|---|
| Default permissions | `connect` fails with "permission denied" |
| Socket 0666, directory 0755, client check on | The client reads the daemon's uid with `SO_PEERCRED`, sees another user and sends nothing |
| Same, client check off | The daemon reads the client's uid with `SO_PEERCRED` and answers with an error |

### Windows: named pipe

The security descriptor decides whether the client's owner check can work.

| Security descriptor of the pipe | Owner | Access list | Owner check by the same user |
|---|---|---|---|
| None | Administrators group | SYSTEM and Administrators full, Everyone and Anonymous read | Fails |
| Access list only | Administrators group | The user, full | Fails |
| Owner and access list | The user | The user, full | Passes |

| Check | Observed |
|---|---|
| Second instance | Creating the pipe again as first instance fails with "access is denied" (error 5), for the same user and for another user |
| No daemon | The client gets "file not found" (error 2) and exits with code 3 |
| Another user as client | "Access is denied" at open, with all three descriptors |
| Remote path `\\localhost\pipe\<name>` | Refused with error 5 when the pipe rejects remote clients. Accepted when that flag is off, so the flag is what blocks it |
| Another user takes the name first | That user created the pipe open to everyone. Our daemon then cannot start (error 5). Our client sees that the pipe owner is another user and sends nothing. With the check off, the request reached the other user's process |
| Daemon-side check | The daemon impersonates the client after the first read and reads the user SID from the thread token. A client that opened the pipe at identification level is still identified. A client of another user is answered with an error |
| A standard user's daemon | An elevated administrator of another account cannot open its pipe (error 5) |

## 3. Autostart

### Linux: systemd user service

The unit of [daemon.md](daemon.md#autostart-d6) was registered with `systemctl --user enable --now`.

| Event | Observed |
|---|---|
| Daemon exits with code 7 | Restarted after `RestartSec` |
| `kill -9` | Restarted |
| `stop` on the control channel, exit code 0 | Not restarted; the unit is inactive with result `success` |
| `systemctl --user stop` | SIGTERM, exit code 0 |

### Windows: Run key

- A standard user with a medium-integrity token wrote `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` with `reg add`. No elevation was involved.
- At that user's next logon the command ran in the interactive session, not elevated. It started the daemon as a detached process without a console, and the daemon kept running after the launcher exited. The same user reached it over the pipe.
- The launcher is a console program. It had a console window handle; the window was not visible at the moment of the check. Whether a window flashes at logon was not observed.

### Windows: starting over SSH

| How the daemon process is created | Daemon after the session ends | `ssh` command |
|---|---|---|
| Detached, new process group | Killed | Returns |
| Same, leaving the session's job object | Alive | Does not return |
| Same, with the standard handles not inheritable | Alive | Does not return |

The session shell runs inside a job object. Why `ssh` waits in the last two cases was not analyzed.

## 4. UTF-8 output from a Python plugin

`plugins/naive.py` uses text-mode stdin and `print()`. `plugins/careful.py` reconfigures both streams to UTF-8 in code. The host is `spike-platform run-plugin`, which reads stdout as bytes.

| System code page | Plugin | Environment | Observed |
|---|---|---|---|
| 1252 | naive | Nothing set | Exit code 1 with `UnicodeEncodeError`, no output |
| 949 | naive | Nothing set | Exit code 0. The Korean body is in code page 949, so the line is not valid UTF-8 |
| 1252 and 949 | naive | `PYTHONUTF8=1` | Valid UTF-8. The Korean path in the request is read correctly. The line ends with CRLF |
| 1252 and 949 | naive | `PYTHONIOENCODING=utf-8` | Same as above |
| 1252 and 949 | careful | Nothing set | Valid UTF-8, the line ends with LF |
| 1252 and 949, through SSH | naive | `PYTHONUTF8=1` on the host side | Same as nothing set: the variable does not cross SSH |

On code page 949 the failure is silent: the plugin exits with code 0. The host must therefore reject a line that is not valid UTF-8 rather than rely on the exit code.

## 5. UNC path handling

The share was the administrative share of the system drive, reached through the loopback address.

| Input | `std::path::absolute` | `std::fs::canonicalize` |
|---|---|---|
| `C:\dir` | `C:\dir` | `\\?\C:\dir` |
| `C:/dir` | `C:\dir` | `\\?\C:\dir` |
| `C:\dir\sub\..` | `C:\dir` | `\\?\C:\dir` |
| `\\server\share\dir` | unchanged | `\\?\UNC\server\share\dir` |
| `//server/share/dir` | `\\server\share\dir` | `\\?\UNC\server\share\dir` |
| `S:\` (mapped to the share) | `S:\` | `\\?\UNC\server\share\dir` |
| A path that does not exist | Works | Error |

- Both the backslash and the slash form parse as a UNC prefix.
- Network detection: a UNC prefix, or `GetDriveTypeW` returning 4 for a mapped drive. A local drive returns 3.
- Long paths: a 331-character drive path and a 343-character UNC path were created, written, read, listed and removed through `std::fs`, with `LongPathsEnabled` off and no `\\?\` prefix written by the caller. Starting a process with such a directory as working directory failed with error 267.
- An executable and a Python script on the share ran, with the working directory on the share.
- `cmd.exe` with a UNC working directory printed "UNC paths are not supported" and fell back to the Windows directory.

**Exclusive-lock WAL.** `locking_mode=EXCLUSIVE` was set before the first access, then `journal_mode=WAL`, then 1000 rows were inserted.

| DB location | Files while open | Second process | After close |
|---|---|---|---|
| Linux, local | DB and `-wal`, no `-shm` | "database is locked" | DB only; reads 1000 rows |
| Windows, local | Same | Same | Same |
| Windows, UNC path | Same | Same | Same |
| Windows, mapped drive | Same | Same | Same |

## 6. Plugin execution over SSH

The daemon side was Linux and the remote side was Windows.

**Bytes.** 9,000,000 pseudo-random bytes that contain every byte value were sent in each direction with `ssh -T`. The SHA-256 on the receiving side matched in both directions, with PowerShell 7.6.6 and with `cmd.exe` as the remote default shell. With a pty (`-tt`) the data was altered, so `-T` is required.

**Running a plugin.** `careful.py` returned a valid record through `ssh`. A path with spaces worked in double quotes under both shells.

**Exit code.** With `cmd.exe` as the default shell, exit code 7 arrived as 7. With PowerShell it arrived as 1, unless the remote command ends with `; exit $LASTEXITCODE`.

**Failures.** An unknown host key with `StrictHostKeyChecking=yes` and `BatchMode=yes` failed with "Host key verification failed" and no prompt. An unreachable host failed after the connect timeout.

**The local `ssh` process ends while the remote process runs** (SIGKILL and SIGTERM gave the same result).

| Remote process | After 2 s | After 34 s |
|---|---|---|
| Writes a line to stdout every second | Gone: the write failed | Gone |
| Blocks reading stdin | Gone: stdin ended | Gone |
| Sleeps, touches neither stream | Alive | Alive |

**Command pinning.** A key was added to the `authorized_keys` of the standard user with `command="...",restrict`, and only that key was offered.

| Request with the pinned key | Observed |
|---|---|
| Another command | The pinned command ran. The request was available in `SSH_ORIGINAL_COMMAND` |
| 9,000,000 bytes on stdin | The pinned command received them unchanged |
| No command | The pinned command ran |
| A pty | "PTY allocation request failed" |
| Local port forwarding | The forwarded connection was closed without data |
| The same key for another account | "Permission denied" |

## Linux checks

- `sqlite3` 3.40.1 (Debian 12) opened a DB written by SQLite 3.54.1 that contains a contentless-delete FTS5 table. `items` and `v_items` could be queried and `.tables` listed everything. A query on `items_fts` failed with `unrecognized option: "contentless_delete"`.
- The systemd user service and the socket lookup without `XDG_RUNTIME_DIR` are in the sections above.
- On Ubuntu 26.04.1 with systemd 259 and the default `KillUserProcesses=no` (2026-12-25), `sshd` sets `XDG_RUNTIME_DIR=/run/user/<uid>` in a non-interactive session. A daemon that `msgarc start` started in such a session, without linger or the unit, kept the session in the state `closing` after the connection ended: `/run/user/<uid>` and the socket stayed for the 60 s observed, and `msgarc status` and `msgarc stop` from a later session reached the daemon. Once it had stopped, logind removed the user and the directory.

## Not run

| Item | Reason | What is known instead |
|---|---|---|
| A share on another machine | Only the loopback share was available | The loopback share goes through the SMB client |
| A network drop during a remote plugin run | Only the end of the local `ssh` process was produced | - |
| A non-elevated process and an elevated process of the same administrator account | The scheduled task with limited run level still received an elevated token | With the owner named in the descriptor, both tokens carry the same user SID |
| Command pinning in `administrators_authorized_keys` | That file on the test machine is read-only on purpose | Pinning in a standard user's `authorized_keys` works |
| Claude Code on Windows as the MCP client | Not installed on the test machine | `probe.py` passes on Windows |
| `sftp` with the pinned key | It returned no listing; the cause was not analyzed | - |
| Task Scheduler logon trigger | The Run key works, so the alternative was not needed | Registering a task for a standard user needed the batch logon right |

## How to run the spikes again

```bash
cd spikes/phase0 && cargo build
```

```bash
python3 mcp/probe.py target/debug/spike-mcp
```

The header of `platform/src/main.rs` lists the subcommands of `spike-platform`. The scripts under `windows/` expect the workspace at `C:\spike\phase0`, an elevated session, and a second local standard user that has the batch logon right. `ssh/linger.sh` takes the SSH host as an argument.
