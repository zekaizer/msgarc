# Source plugins

## Form

- A plugin is a separate executable. The host starts it as a child process on every ingest and exchanges JSON Lines with it over stdin/stdout (R21).
- Reasons for this form: the host does not need to be rebuilt, a plugin crash does not take the host down, and there is no restriction on language. A script is registered as `plugin = "python"`, `args = ["x.py"]`.
- Rejected alternatives: a Rust dynamic library has no stable ABI and forces the same compiler version as the host. WASM requires designing separate host functions for file and network access.

## Protocol v1

The host writes one request line to stdin and closes it. There are two values of `op`: `describe` (self-description) and `fetch` (ingest).

```json
{"protocol": 1, "op": "fetch", "source": "chat-main", "cursor": null, "state_dir": "C:/Users/me/AppData/Local/msgarc/plugin-state/chat-main", "config": {"path": "D:/exports/chat"}}
```

The response to `describe` is one line.

```json
{"protocol": 1, "name": "jsonl", "kind": "chat", "labels": ["corp"], "capabilities": {"incremental": true, "deletes": false}}
```

The response to `fetch` is a sequence of records written to stdout, one per line.

| type | Fields | Meaning |
|---|---|---|
| `item` | see the table below | One item |
| `delete` | `id` | An item deleted at the origin |
| `cursor` | `value` | Ingest position. The host commits it together with the items received up to this point |
| `log` | `level`, `msg` | Forwarded to the daemon log |
| `done` | - | Marks normal completion. The last line |

The fields of `item` are as follows (IC5).

| Field | Required | Format | Notes |
|---|---|---|---|
| `id` | yes | string | Unique identifier within the source |
| `container.id` | yes | string | Identifier of the chat room or thread |
| `container.name` | no | string | Display name |
| `sender.id` | no | string | |
| `sender.name` | yes | string | |
| `ts` | yes | RFC 3339 string | Includes the offset |
| `seq` | no | integer | Order within one timestamp. Sources that have only minute-resolution timestamps set it |
| `text` | yes | string | Empty string allowed (items with attachments only) |
| `title` | no | string | Email subject |
| `reply_to` | no | string | `id` of the parent item. A reply in a messenger, the first post of a thread inside a room, the In-Reply-To of a mail |
| `attachments` | no | `[{name, mime, size}]` | Metadata only (D11) |
| `extra` | no | object | Source-specific information. The host only stores it |
| `labels` | no | array of strings | Sensitivity labels of this item (R26). Added to the source labels |

```json
{"type": "item", "id": "r1:8812", "container": {"id": "r1", "name": "가족방"}, "sender": {"name": "홍길동"}, "ts": "2026-11-27T19:35:00+09:00", "text": "주간회의 자료 공유합니다"}
{"type": "cursor", "value": {"last_id": 8812}}
{"type": "done"}
```

The source kind (`kind`) is declared by `describe`, and the host records it in `sources.kind` (IC4).

A source name is also the name of its state folder and of its log file `<data folder>/logs/plugin-<source name>.log`, which receives the plugin's stderr and its `log` records. A name therefore may not contain a path separator or one of `< > : " | ? *`, and may not begin or end with a dot or a space.

## Execution and format rules

The host runs an ingest in the following order.

1. It calls `describe` and checks `protocol`, `name` and `kind`. If `protocol` is not 1, or the source identity check fails, it refuses the ingest.
2. It calls `fetch` and receives the records.

Each of the two calls is a separate process. The working directory of the plugin is `state_dir`. If `plugin` in the configuration contains no path separator, the host looks the executable up in PATH. The result of the lookup is fixed to an absolute path when the configuration is read. A relative path that contains a path separator is resolved against `storage.data_dir`.

The default value of `state_dir` is `<data folder>/plugin-state/<source name>`, and the host creates it. If `state_dir` is written explicitly in the source configuration, the host puts that value into the request as is and does not create the folder. In that case the working directory is the data folder. This setting is used for remote execution.

The format rules are as follows.

- Requests and records are UTF-8. One line is one record. Both LF and CRLF line endings are accepted.
- A line cannot exceed 8MB.
- The host ignores unknown fields in a record. An unknown `type` is treated as a failure.
- The host sets the environment variable `PYTHONUTF8=1` when it runs a plugin. Python 3.13 on Windows uses the system code page for pipe input and output. Without this value a plugin that prints Korean text fails with an encoding error on code page 1252, and on code page 949 it exits with code 0 and emits bytes that are not UTF-8. With the value set, both streams are UTF-8 ([Phase 0](phase0-results.md#4-utf-8-output-from-a-python-plugin)).
- A line that is not valid UTF-8 is a validation failure, like a line that is not JSON. The exit code does not reveal this case.

## Incremental ingest and state (R1, R2, R10)

A plugin starts fresh on every run and holds no state. The host keeps how far the ingest has got as a cursor and returns it in the request of the next run.

**Cursor contract.** Each side keeps one rule.

- Before emitting cursor C, the plugin emits every item that it would not emit if it were restarted from C.
- The host stores a cursor and the items received before it in one transaction. A state in which items preceding the stored cursor are missing therefore cannot occur.

Only the plugin interprets the cursor value. The host stores the value in `sources.cursor` and returns it unchanged.

**Commit points.** The host changes stored state only in the following three cases.

| Event | Host behavior |
|---|---|
| A `cursor` record is received | Commits the items received so far and the cursor |
| `done` is received, the output ends and the plugin exits with code 0 | Commits the items received after the last `cursor`. Does not change the cursor |
| Failure (validation failure, abnormal exit, no-output timeout) | Discards the items received after the last commit |

Items committed at `done` are outside the cursor, so they arrive again in the next run. The host filters duplicates, so the result is the same. A plugin that does not want to resend them emits a `cursor` right before `done`.

**Full re-ingest.** `msgarc run ingest --source NAME --full` sends `null` instead of the cursor, for that run only. The plugin emits everything from the beginning again; the host skips items that already exist and updates only the changed ones. The first `cursor` received during the re-ingest overwrites the stored cursor. If the re-ingest is interrupted midway, the next normal run continues from that point.

**State outside the cursor.** The host tells the plugin a folder dedicated to the source through `state_dir` in the request. The plugin keeps refreshed authentication tokens and caches in that folder. The ingest position is kept only in the cursor. The host cannot bind files in `state_dir` into the same transaction as the items, so if the position were kept in that folder, items would be lost when the plugin dies. Even if the folder is deleted, the plugin must be able to continue the ingest from the cursor alone.

**Deletion.** The host deletes only the items that the plugin names with a `delete` record. It does not delete items that are no longer seen in a re-ingest. If past records disappeared because the export range shrank or the user left a chat room, that would go against the purpose of finding old conversations (P1).

**Source identity.** When the host first creates a source, it records the `name` and `kind` from `describe` in `sources.plugin` and `sources.kind`. If either differs in a later run, the host refuses the ingest and records the reason in `job_runs`. This check prevents the accident of handing over a cursor made by a different plugin, and also prevents the source kind from changing midway (IC4). To change the plugin, give the source a new name.

**Verified behavior (2026-11-27).** A simulation that mimics the host's commit rules with SQLite was run. The cursor, full re-ingest and synthetic id rows of the table in [Test strategy](testing.md) turn this check into tests.

- The process was killed and rerun at every record boundary of the plugin output. All 10 items were stored.
- The items right before `done` were stored, and the count did not change when they arrived again in the next run.
- Receiving everything again without a cursor did not change the count.
- With input that uses synthetic ids, when the cursor split a batch of items with the same timestamp, one of the identical messages disappeared. Only 3 of 4 items were stored. With the cursor placed on the batch boundary, all 4 were stored.

**Long-running plugins.** A source that has no export and must be watched continuously needs a plugin that does not end. The commit rules are based on the `cursor` record, so the same record stream can be used as is. It is enough to add `watch` to `op`. This is decided when the messenger is chosen (D1).

## Host processing rules

- **Transaction boundary**: the host commits at a `cursor` record and at `done`. The rules are in [Incremental ingest and state](#incremental-ingest-and-state-r1-r2-r10) above.
- **Validation**: if a line is not JSON, a required field is missing, or `ts` cannot be parsed, the run fails. A line that is not UTF-8, a line over the size limit, and an unknown `type` are also failures.
- **Failure handling (R22)**: on any one of a validation failure, a non-zero exit code, an exit without `done`, or a no-output timeout, the host discards the items received after the last commit and records the run as failed in `job_runs`. Items and the cursor that were already committed stay as they are.
- **Duplicates (R2)**: the host upserts on `(source_id, src_item_id)`. If both `content_hash` and the labels are the same, it changes nothing. If labels were added, it adds them to `label_mask`. No re-indexing or re-chunking is needed. Removed labels are applied only in a run given `--reset-labels`.
- **Edits (D2)**: if `content_hash` differs, the host overwrites the body, resets `fts_version` to NULL, and lowers the container's `dirty_from_ms` to the timestamp of that item. Edit history is not preserved.
- **Deletes (D2)**: a `delete` record fills `deleted_at` (tombstone), resets `fts_version` to NULL, and lowers the container's `dirty_from_ms` to the timestamp of that item. The row is kept; the item is removed from the FTS rows and from the chunks. If a deleted item arrives again as an `item`, the host clears `deleted_at` and revives it in the same way.
- **Per-source isolation**: if the ingest of one source fails, the ingest of the other sources and the later stages continue. The run is left as failed and the scheduler retries it.
- **Termination and timeout**: the timeout measures the time without output, not the total run time (`idle_timeout_minutes`). This avoids killing a long initial ingest that is making progress. On daemon shutdown or timeout, the host terminates the plugin process tree. On Windows it binds the plugin to a Job Object so that children are cleaned up as well. On Linux it sends SIGTERM to the process group and, if the group does not end, SIGKILL.
- **stderr**: sent to a per-plugin log file.

## Plugin authoring rules

A plugin author follows these rules.

- Emit a cursor after emitting every item that the cursor covers. In a bulk ingest, emit one about every 1,000 items.
- For a source without unique identifiers, build `id` deterministically. A text export file is such a source. The same input must always produce the same `id`. For example, take a hash of the container, timestamp, sender and text, and append an ordinal within the same hash.
- The items in one container that share the same timestamp are called a batch. A plugin that uses synthetic `id` or `seq` does not split a batch. It places the cursor only on a batch boundary, and on restart it reads from the beginning of the last batch. Starting in the middle of a batch renumbers the ordinals from 0, so an `id` collides with that of a different message.
- Put into the cursor the identifying information of the target that the cursor points at. For a file, that is the path and a hash of its leading part. If the target has changed, emit from the beginning again. This rule prevents the accident of skipping to the old position after the path in the configuration was changed.
- For a source in which items arrive late or are edited afterwards, re-emit an overlapping recent range on every run. The host filters duplicates.
- For a source that cannot do incremental ingest, emitting everything every time is allowed. It is only slower; the result is the same.
- When changing the format of `cursor.value`, keep reading the old format too. If it cannot be read, exit with an error and point the user to a `--full` re-ingest.
- Do not put passwords and tokens in `[source.config]`. The configuration file is plain text. Read secrets from environment variables or the operating system's credential store, and keep refreshed tokens in `state_dir`.
- Write only records to stdout. Emit diagnostics to stderr or as `log` records.
- Write stdout as UTF-8. Set the encoding explicitly in code instead of leaving it to the runtime's default.
- If a write to stdout fails, exit immediately. It means the host has aborted the ingest. In remote execution this is the only way the plugin learns of the abort.
- Express sensitivity only through labels: `labels` in `describe` for the whole source, `labels` in `item` for a single item. Filtering is done by the host.

## Mapping by source kind (R17, NFR4)

| Concept | chat | email |
|---|---|---|
| Container | Chat room | Thread |
| `title` | none | Subject |
| `sender` | Sender | From |
| Recipients | none | `extra.to`, `extra.cc` |
| `reply_to` | Reply target | In-Reply-To |
| Body | Short messages | Long bodies, including quoted replies |

Adding email involves three tasks: removing the quoted body of earlier mails (the plugin's responsibility), splitting long bodies (handled by the chunker), and per-source evaluation queries (RISK3).

## Links between items (R24)

| Relation | Representation | Lookup |
|---|---|---|
| Same chat room, same mail thread | Container | `context`, `range`, the `container_id` filter |
| Reply | `reply_to` | `thread` of `context` |
| Thread inside a chat room (Slack style) | `reply_to` pointing at the first post of the thread | `thread` of `context` |
| Mail folders and labels | `extra` | none |
| Same person across sources | none | none |

- Containers have one level. Chat rooms and mail threads sit on the same level.
- A `thread` lookup follows `reply_to` up through the ancestors to the end, and goes down through the descendants with the `items_reply` index. If a parent is not in the archive, it stops there.
- Grouping mail into threads (interpreting the References header) is the plugin's responsibility. The host uses the `container.id` given by the plugin as is.
- A two-level structure that promotes in-room threads or mail folders to containers, and linking the same person across sources, are not included. They are added as requirements if they become necessary.

## Test plugin

`msgarc-plugin-jsonl` is built along with the host. It reads the `*.jsonl` files in a given folder and emits their lines as they are. The integration tests use it as their input. It also works as a production plugin for a source whose export files only need to be converted to JSONL.

- An input line is a record of protocol v1 (`item` or `delete`). The plugin passes the bytes on unchanged and adds the `cursor` and `done` records. A broken line, a line that is not UTF-8 and a line over the size limit therefore reach the host exactly as they are in the file. The tests produce these cases by writing such lines.
- The plugin reads files in name order and expects them to grow only at the end. A last line without a line ending may still be being written. The plugin emits it only when it is already a complete JSON value, and the cursor stays in front of it either way, so the next run reads it again.
- The cursor holds the name of the current file, its size, a hash of its first 4096 bytes (of the whole file while it is shorter), and the line number. If the file is gone, shorter, or its head differs, the plugin starts from the beginning again. The plugin skips a file added later whose name sorts before the cursor file, so give new files later names.

| `[source.config]` key | Default | Meaning |
|---|---|---|
| `path` | required | The folder with the `*.jsonl` files |
| `kind` | `"chat"` | The source kind that `describe` answers |
| `labels` | `[]` | The labels that `describe` answers |
| `cursor_every` | 1000 | A cursor follows at least this many lines |
| `synthetic_ids` | false | The lines are items without `id`. The plugin builds the `id` from a hash of container, time, sender and text, plus an ordinal among identical lines of one batch. The plugin places a cursor only between batches |

For tests, `fail_after_records`, `stall_after_records` with `stall_seconds`, `omit_done`, `line_after_done` and `describe_protocol` make the plugin exit, stall or break the contract at a chosen record.

## Remote execution (SSH)

When the daemon and the source are on different machines, `ssh` is used as the plugin command. An example is a setup where the daemon runs on a Linux server and the messenger export files are on a Win11 PC. A plugin receives the request on stdin and emits records on stdout, so the protocol passes through an SSH connection unchanged. The host runs `ssh` exactly like any other plugin.

```toml
[[source]]
name      = "work-chat"
plugin    = "ssh"
args      = ["-T", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", "-o", "ServerAliveInterval=30", "win11-pc", 'C:\Tools\msgarc\msgarc-plugin-jsonl.exe']
state_dir = 'C:\Tools\msgarc\state\work-chat'   # a folder on the remote host

[source.config]
path = '\\nas\exports\chat'                     # resolved on the remote host
```

- When `state_dir` is written in the configuration, the host puts that value into the request as is and does not create the folder. The folder is on the remote machine and the plugin creates it.
- Environment variables set by the host do not cross SSH. A remote plugin must set the stdout encoding to UTF-8 in code.
- Authentication uses SSH keys. `BatchMode=yes` makes `ssh` fail instead of asking for a password. Without this option it hangs at the password prompt until the no-output timeout.
- If the remote machine is off or the connection drops, `ssh` exits with a non-zero code. The host records only the ingest of that source as failed. The items received up to the last commit remain, and the next run continues from that cursor.
- On timeout or daemon shutdown, the host terminates the local `ssh` process. The remote plugin must exit by itself when a write to stdout fails or stdin ends. The Windows OpenSSH server does not end a remote process that does neither: such a process was still alive 34 seconds after the connection ended.
- Only zero versus non-zero is reliable in the exit code of a remote plugin. With PowerShell as the remote default shell, every non-zero code arrives as 1.
- The remote command is interpreted by the shell of the remote machine. Quote paths that contain spaces by the rules of that shell.
- Message bodies cross between the machines over the SSH connection. Both machines are ones the user wrote in the configuration, so this conforms to NFR2.
- To use the key for this purpose only, pin the command that the key may run in `authorized_keys` on the remote machine.

Three things were measured in [Phase 0](phase0-results.md#6-plugin-execution-over-ssh) against OpenSSH for Windows 9.5. With `-T`, stdin and stdout pass byte for byte, with PowerShell and with `cmd.exe` as the default shell. The remote process is not cleaned up by the server; it ends only through the rule above. Command pinning with `command="...",restrict` in `authorized_keys` works: the pinned command runs whatever the client asks for, and pty and port forwarding requests are refused.

The opposite direction is covered in [Transports](mcp.md#transports-c5-ic2). For an MCP client on Win11 to use a daemon on Linux, it runs `ssh <host> msgarc mcp`, or the HTTP bind address is opened.
