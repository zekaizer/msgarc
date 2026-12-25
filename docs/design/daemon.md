# Daemon

## Startup and single instance

- `msgarc start` launches `msgarc daemon` as a detached process, waits until it can connect to the control channel, and then returns (R12). If the daemon exits before it answers, `start` shows the reason that the daemon wrote to its log. On Linux under systemd, systemd runs `msgarc daemon` directly.
- The detached process inherits no handle of the starter, so a starter whose output is a pipe returns at once. On Linux it runs in a session of its own, so closing the starter's terminal sends it no SIGHUP. On Win11 it is created with `CreateProcessW` without handle inheritance, without a console, and outside the starter's job object where the job allows it.
- On Win11, `msgarc start` also works inside an OpenSSH session: `ssh` returns, and the daemon outlives the session (measured in Phase 2; [Phase 0](phase0-results.md#windows-starting-over-ssh) had found the opposite with handle inheritance). A daemon started there runs in session 0, outside the user's desktop.
- One daemon runs per control address. On Win11 the named pipe is created as first-instance-only. On Linux the daemon takes the lock file `control.sock.lock` and then opens the socket. If a daemon already exists, the new one exits with "already running".
- One daemon works on an archive. After the control address and the check of the permissions, the daemon takes the lock file `<db>.lock`, so a second daemon with another address but the same archive exits as well. A lock file that another user can change is refused as such, also while a process holds it.
- The environment variable `MSGARC_CONTROL` names another control address: an absolute socket path on Linux, a pipe name on Win11. The tests use it, and it allows a second daemon with its own configuration and archive. While it is set, `msgarc start` does not go through systemd.
- Startup order: read the configuration → on Linux set umask 077 → take the control address → check the permissions of the configuration, the data folder, the DB with its folder and the files beside it ([File permissions](security.md#file-permissions)) → take the archive lock → open the DB and run migrations, then those of every index file of a cold source ([Migrations](storage.md#migrations)) → mark `job_runs` rows left in `running` as `failed` (interrupted) → register new schedule entries → control server → MCP HTTP → scheduler.
- If HTTP is enabled and no scope has a token, the daemon refuses to start (R19). A configuration that binds to loopback and sets `anonymous_loopback_scope` is the exception.

## Configuration changes

- The daemon reads the configuration once at startup. After changing the configuration, restart with `msgarc stop` and `msgarc start`.
- A source's `name` is its identifier. If the name changes, the host treats it as a new source and ingests from the beginning. The same items are then stored twice, under the old name and the new name. Do not rename sources.
- Setting `enabled = false` only stops ingest. Items already stored remain and are searchable, under the restrictions the source's block declares.
- Removing a source's block from the configuration stops ingest too, and its items remain, but the restrictions and the `self_names` of the block are gone with it: they are not stored. The items are then seen only by the CLI and by a scope with `clearances = ["*"]`. To retire a source, keep its block and set `enabled = false`; to let scopes see the items of a removed source again, put its block back with `enabled = false`.
- A schedule entry's `name` is also an identifier. If the name changes, it is registered as a new entry.
- Source restrictions, `self_names` and scopes in the configuration take effect as soon as the daemon restarts. No re-ingest is needed. Restrictions declared by a plugin take effect at the next ingest.

## Job runner

- The stages are `ingest` (sequential per source), `index` (FTS) and `embed` (re-chunking + embedding). They always run in this order. If embedding is disabled, `embed` is skipped.
- Stages do not depend on each other's output. `index` does not need to know about chunks, and `embed` does its own re-chunking, so running it alone converges to the same state.
- `msgarc prune` and `msgarc compact` are jobs as well ([ADR 0009](../adr/0009-the-user-removes-items-and-originals.md)): they write the archive, so they wait for a running job and no ingest runs beside them. A removal commits what it removed together with the list of originals to discard, then asks the plugins. After removing items it runs the index stage, so that their words leave the index at once. After every ingest of a source the runner sends that source's list again, which also deletes what a plugin kept again of removed mail.
- Only one job runs at a time. A request whose stages, source and flags equal those of a queued or running job joins that job and gets its result. Stages are idempotent, so the result is the same.
- Each stage finds its own unprocessed rows, so re-running is the recovery wherever a run was interrupted (R10).
- A source whose ingest fails fails only its own run, also when its plugin cannot be started at all, for example because its state folder cannot be made. `job_runs` and `status` show that run with the reason, the other sources and the later stages still run, and the job ends as failed.
- The ingest of a source counts the `log` records of level `warn` that its plugin writes ([Host processing rules](plugins.md#host-processing-rules)). The count is recorded with the run in `job_runs.warnings`, also when the run then fails or is cancelled. `status` shows it in the line of the last run, and `run --wait` in the line of the source with the name of the plugin's log file, both only when it is not 0. `status --json` carries it as `warnings` in every entry of `last`, 0 included.
- A job that panics ends as failed with the reason `the job panicked: <message>`. The reason goes to `daemon.log` and to every client that waits for the job, and the runs of the job still marked `running` in `job_runs` are marked failed with it. The transaction the job had open rolls back, and a plugin the job was running is ended with its process tree. For its schedule entries it counts as a failed run, and the runner goes on with the next job.
- A panic outside a job, in the runner's own handling of the queue and of the schedule entries, ends the runner. The daemon then stops as on a stop request, writes `daemon failed: the job runner ended without a stop request: it panicked: <message>` to `daemon.log` and exits with exit code 1, so that a service manager starts it again (systemd with `Restart=on-failure`). A client that waits for the job the runner had taken gets no answer and is cut off when the daemon exits.
- Every run of a stage is recorded in `job_runs`. This is the verification evidence for R11 and R14. `prune` and `compact` are jobs without a row there: they leave lines in the daemon log, and `prune` in the audit log.
- The ingest of a source ends with the replay of its stored items when the rules of its plugin changed, or when the run has `--reannotate` ([Categories](plugins.md#categories)). The replay belongs to the run of that source: when it fails, the run is recorded as failed, what was fetched stays, and the next run replays from the start.
- On a stop request, the job runner sets a cancel flag. The ingest stage sees it between records, also while a plugin writes nothing and while a plugin that closed its output has not exited; it ends the plugin and discards what came after the last cursor, which arrives again in the next run. The index stage sees it between batches. The run is recorded as `cancelled`, and the stages not yet started are skipped (R15). Queued jobs are dropped, and a client that waits for one gets the error "the daemon stopped before the job started". A client that waits for the running job gets its report, marked as cancelled. The plugins that queries start, to read or check originals or to read the texts of a cold source, and those that discard originals see the same flag and are ended with their process tree: reading an original fails as cancelled, and the texts of a cold source not read by then are unavailable, as after its [time limit](cold-archive.md#limits-and-security). The daemon exits after the runner has stopped, the open connections have sent their answers and the queries have ended, or three seconds after the stop request, whichever comes first. A job still running then ends with the process at its last commit, as a killed one does: its runs stay `running` until the next start marks them failed (interrupted), and the next run recovers (R10, R15).

## Scheduler (R11, R16, R40, NFR1)

- A schedule entry is due either at times of the day (`at`) or at an interval (`every_minutes`). It sets exactly one of the two.
- For each schedule entry, the scheduler computes the most recent scheduled time before now (`due`).
- If `done_due_at < due`, the entry runs. On success, `done_due_at = due`.
- On failure, only `last_attempt_at` is updated and the entry is retried after `retry_after_minutes`. When the next `due` arrives, the scheduler moves on to that one. `retry_after_minutes` takes a number of minutes above 0, 30 by default, and at most 307445734561825860, so that the wait in seconds fits in 64 bits; a larger one is refused as too large.
- The loop wakes at intervals of at most 60 seconds and re-reads the wall clock. After the PC resumes from sleep or the clock changes, a missed schedule is picked up right away.
- Schedules missed while the daemon was down are caught up at the next startup by the same rule. However many were missed, the entry runs once.
- `at` takes `HH:MM` or `HH:MM:SS` in local time. A time that a clock change skips runs once, right after the gap; a repeated time runs at its first occurrence. The scheduler reads the time zone at every look, as `status` does, so when the time zone of the system changes, the entries run at their times in the new zone without a restart. The change shows within about six minutes: the time zone of the system is read again after at most five.
- `every_minutes` takes a number of minutes, 1 or more and at most 153722867280912, so that its length in milliseconds fits an `i64`. The entry is due at every multiple of that length counted from 1970-01-01 00:00 UTC, so 15 means :00, :15, :30 and :45 of every hour, and the times do not depend on when the daemon started or on the time zone. The rules above apply unchanged: an interval that passed while the PC slept or the daemon was down runs once, and a failed run is retried after `retry_after_minutes` or at the next multiple, whichever comes first.
- `source` names one source, and the ingest stage of the entry then reads only that source (R40). Without it the entry ingests every enabled source. An entry with `source` lists `ingest` in `stages`. An entry whose source is disabled does not run and `status` does not show it; the log says so at startup.
- The job runner runs one job at a time, so an entry that comes due while another job runs waits for it. An entry has at most one job queued or running: intervals that pass in the meantime do not pile up.
- The attempt is recorded before the work and the completed time after a successful run, both in `schedule_state`. A run counts as failed when any source failed, so a retry runs the whole entry again.
- `embed` in `stages` runs the embed stage. Without `[embed]` the stage is skipped (R23): an entry that lists only `embed` still comes due, does nothing and counts as done.
- The daemon does not wake the PC. If the PC is asleep at the scheduled time, the entry runs after it wakes. Whether this breaks the verification of NFR1 depends on U5 (overnight power state). If needed, a wake timer in Task Scheduler is set up separately.
- When a schedule entry is first registered, `done_due_at` is set to the current `due`. The entry does not run right after registration; it runs from the next scheduled time. To run immediately, use `msgarc run`.
- D7: the default configuration puts all three stages in one schedule entry. To run ingest and index more often, or one source at an interval of its own, add `[[schedule]]` entries.

## Control channel (R13-R15, IC3)

- The transport is a local-only channel. On Win11 it is the named pipe `\\.\pipe\msgarc-<user>` with an ACL that grants access to the current user only. On Linux it is the Unix domain socket `$XDG_RUNTIME_DIR/msgarc/control.sock`, created with mode 0600. The daemon creates a missing folder of the socket with mode 0700 and leaves the mode of an existing one as it is; if another user can change that folder ([File permissions](security.md#file-permissions)), the daemon refuses to start. The content carried on both channels is the same.
- An error on one connection (a client that hangs up, a malformed line) ends that connection only. The daemon keeps serving. A line it cannot read is answered with the error code `bad_request`.
- A client has five seconds after it connects to send its request line; then the daemon closes the connection.
- An accept error that is not about one connection, such as a process out of file descriptors, is logged, and the daemon waits one second before it accepts again, on the control channel and on HTTP alike.
- A client that leaves while it waits for a job does not stop the job.
- The HTTP port is not used for control because changing the bind address to the LAN would expose the control functions as well.
- The daemon and the CLI each check that the other runs as the same user. The method is in [Authentication and channels](security.md#authentication-and-channels).
- The format is JSON Lines. Each connection sends one request line and receives one or more response lines.

```json
{"op": "status"}
{"ok": true, "data": {"pid": 4242, "http": {"address": "127.0.0.1:7801"}, "embed": {"model_id": "qwen3-embedding-0.6b/1024/3f9a", "remaining": 4200, "per_minute": 36.0}, "running": {"stage": "embed", "done": 1200, "total": 5400}, "queued": 0, "last": [{"stage": "ingest", "source": "chat-main", "trigger": "schedule", "status": "ok", "finished_at": "2026-11-27T02:31:10+09:00", "items": 259, "warnings": 2}], "next": [{"entry": "nightly", "at": "2026-11-28T02:30:00+09:00"}]}}
```

| op | Arguments | Purpose |
|---|---|---|
| `status` | - | R13 |
| `run` | `stages`, `source`, `full`, `reset_restrictions`, `reannotate`, `reembed`, `wait` | R14. With `full`, ingest runs without a cursor. With `wait`, progress is streamed line by line. The error codes are `unknown_source` for a source that is missing or disabled and `embedding_off` for the `embed` stage or `reembed` without `[embed]`; a run of all stages without `[embed]` skips the embed stage |
| `stop` | - | R15 |
| `eval` | `queries`: the questions of an evaluation set, in the format of `eval/corpus/queries/` | `msgarc eval`. The keyword, semantic and hybrid rankings of each question in its scope, and the vector index against an exact scan |
| `query` | `tool` (`search`, `context`, `range`, `sources` or `containers`), `args` as the [MCP tool](mcp.md#tools) takes them, `scope`, `via` (`cli` or `stdio`) | CLI search, stdio MCP. Without `scope`, `cli` sees everything and `stdio` gets `mcp.stdio.default_scope`. The answer is `{"ok": true, "data": {"result": ...}}`; the error codes are `bad_argument`, `not_found`, `unknown_scope` and `failed` |
| `prune` | `request`: what to remove, items or originals, with the conditions, the reason and whether it is a dry run | `msgarc prune` (R37, R38). Answered when the removal ended |
| `usage` | `selector`, `by`, `limit` | `msgarc usage`: the attachments of the selected items by group |
| `compact` | - | `msgarc compact` |
| `attachment` | `command`: list, find, get or check | `msgarc attachment` (R35, R36). Only the CLI asks |

- An error response is `{"ok": false, "error": {"code": "...", "message": "..."}}`.
- If the CLI fails to connect to the control channel, it prints "the daemon is not running (<address>); start it with `msgarc start`" and exits with exit code 3 (IC3).
- `status` opens a read connection of its own, so it answers while a job holds the write connection. With the DB on a network path, where only one connection is possible, `status` fails while a job runs.
- Each query runs on one of four read-only connections, off the runtime thread; a fifth waits for one to be free. Queries therefore answer while a job holds the write connection.
- `status` shows where MCP over HTTP listens (`mcp: http://<address>/mcp`) and, when that is beyond loopback, a warning. With `[embed]`, it shows before that `embed: <model_id or not run yet>, <n> chunks without a vector`, the chunks per minute of the last run that embedded any, and `warning: semantic search is unavailable: <reason>` when it is. The last-run line of the embed stage counts chunks.
- `status` warns `warning: self_names of source "<source>": no item has a sender whose name holds "<name>"` for each name of a source's `self_names` that the sender name of no item of that source holds, compared as `sender` compares. Every item but a deleted one counts, whatever its restrictions, and a source without items warns for each of its names. The answer carries them in `unmatched_self_names`.

## Autostart (D6)

`msgarc autostart enable` registers autostart and `msgarc autostart disable` removes it. The registration mechanism differs per platform.

**Win11.**

- `msgarc start` is registered under the current user's Run registry key (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`). It is a per-user key and needs no elevation: a standard user wrote it, and at the next logon the command ran in that user's session and left the daemon running ([Phase 0](phase0-results.md#windows-run-key)).
- A Task Scheduler logon trigger is not the default for this reason: there is a reported case where creating a logon-trigger task with `schtasks` was denied access and was resolved from an administrator prompt. Whether this still holds on Win11 is not verified.
- A Windows service is not used for this reason: a service runs in session 0, which makes it awkward to access files under the user profile (export folders, configuration) and the per-user pipe. For personal use, a process in the user session is the right fit.

**Linux.**

- `autostart enable` writes `~/.config/systemd/user/msgarc.service` and runs `systemctl --user enable --now msgarc`. The unit runs `msgarc daemon` directly.

```ini
[Unit]
Description=msgarc daemon

[Service]
ExecStart=/home/me/.local/bin/msgarc daemon
Restart=on-failure
RestartSec=30

[Install]
WantedBy=default.target
```

- `ExecStart` holds the absolute path of the `msgarc` binary that ran `autostart enable`.
- A daemon stopped with `msgarc stop` exits with exit code 0, so systemd does not restart it. systemd restarts it only after an abnormal exit.
- If the unit is registered, `msgarc start` calls `systemctl --user start msgarc`. This keeps the daemon from being started separately outside systemd.
- A user service runs while that user has a login session. Running without a login requires `loginctl enable-linger <user>`. `autostart enable` only prints this command as guidance and does not run it.
- A daemon that `msgarc start` starts in an SSH session without the unit stays reachable after the session ends while logind's `KillUserProcesses` is `no`, the default of Debian and Ubuntu: logind keeps the session, and with it `XDG_RUNTIME_DIR` and the socket, until the daemon stops ([Linux checks](phase0-results.md#linux-checks)). With `yes`, logind ends the processes of the session at logout, as `logind.conf(5)` says, and the daemon with them.
- A system service is not used for the same reason as a Windows service. The configuration, the data and the control channel are all owned by the user.

## Logs

- The daemon appends timestamped lines to `<data folder>/logs/daemon.log`: start, stop, each job with its trigger and counts, and errors. Item bodies are not logged, nor the body of an answer of the embedding endpoint ([embedding.md](embedding.md)); only counts and identifiers are.
- Every panic of the daemon process, in a job or elsewhere, is written to `daemon.log` as `thread '<name>' panicked at <file>:<line>:<column>: <message>` before it goes to the standard error, which a detached daemon does not keep.
- `<data folder>/logs/audit.log` is the audit log of [security.md](security.md#audit-log).
- Neither file is rotated yet.
