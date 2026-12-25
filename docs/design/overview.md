# msgarc design overview

This is the implementation design for msgarc. It satisfies the requirements in [`../requirements.md`](../requirements.md). Requirement IDs appear in parentheses.

Documents:

- [storage.md](storage.md): SQLite schema, connections and concurrency, migrations, querying with the `sqlite3` CLI.
- [plugins.md](plugins.md): source plugin form, protocol v2, incremental ingest, host processing rules, authoring rules, remote execution over SSH.
- [indexing.md](indexing.md): normalization, tokenization, and query translation for FTS, with prototype results.
- [embedding.md](embedding.md): chunking, the embedding endpoint contract, endpoint probing, backfill, vector storage and the vector index.
- [search.md](search.md): search procedure, result format, degraded behavior.
- [daemon.md](daemon.md): startup, job runner, scheduler, control channel, autostart, logs.
- [mcp.md](mcp.md): transports, protocol version, bind and authentication, scopes and restrictions, tools.
- [security.md](security.md): threat model, isolated deployment, authentication, file permissions, plugin execution, limits, audit log.
- [testing.md](testing.md): mapping from requirements to tests.

## Scope

- The design documents cover: process structure, storage schema, the source plugin contract, indexing, chunking, embedding, search, the daemon, scheduling, the control CLI, MCP, security hardening, testing, and the phase plan.
- The source plugins released with msgarc are in [plugins.md](plugins.md): the mail plugins (R20) under [Mail plugins](plugins.md#mail-plugins), the plugin for the first messenger, Microsoft Teams (D1, R50), under [Teams plugin](plugins.md#teams-plugin), and the plugin for Jira Data Center (R51) under [Jira plugin](plugins.md#jira-plugin).
- Status values: **Fixed** is set by the requirements, **Proposed** is a choice made by this design, and **Needs verification** is to be confirmed in Phase 0 or before the relevant phase starts.

## Decision summary

| Item | Decision | Requirements | Status |
|---|---|---|---|
| Process | A single daemon owns the DB, the schedule, MCP HTTP, and control | R12 | Proposed |
| Control channel | Local-only channel + JSON Lines. Named pipe on Win11, Unix domain socket on Linux | R13-R15, IC3 | Proposed |
| stdio MCP | A thin client that attaches to the daemon. The daemon is required | C5, IC2, D5 | Proposed |
| MCP protocol version | Based on 2026-07-28. Legacy clients are also accepted, without sessions | C5, C7, IC2 | Fixed, verified in Phase 0 |
| Schedule | Built into the daemon, daily at configured times or at an interval, for all sources or one, missed runs are made up | R11, R16, R40 | Proposed |
| Storage | Single SQLite file, canonical data separated from derived indexes | C2, R9 | Fixed + Proposed |
| Paths | Every path setting accepts UNC paths. If the DB is on the network, it is opened with an exclusive lock | R25, R9 | Proposed, verified in Phase 0 on a share of the same machine |
| Platforms | The daemon runs on Win11 and Linux. Everything that differs by platform lives in one place, the `platform` module | C3 | Fixed + Proposed |
| Remote plugins | `ssh` is used as the plugin command to run a plugin on another PC. The protocol is unchanged | R21, NFR2 | Proposed, verified in Phase 0 |
| Visibility | Plugins and configuration mark sensitivity with restrictions, and the host filters by scope | R26 | Proposed |
| Security hardening | HTTP requires a token unless anonymous loopback is explicitly enabled. The control channel verifies its peer. Automatically, plugin restrictions are only ever added. When a boundary is needed, the daemon is placed on another machine or account | R19, R27, R28 | Proposed |
| Korean indexing | Application-side bigram preprocessing + contentless FTS5 | R4 | Proposed, verified by prototype |
| Source plugins | Separate executable + JSON Lines over stdin/stdout | R21, R22, IC5 | Proposed |
| Links between items | One level of containers + reply relation (`reply_to`) | R24 | Proposed |
| Embedding | Optional feature. A served endpoint is called over HTTP. Shared serving and local serving are used the same way, and the host does not load a model | R5, R23, C6, D3 | Fixed + Proposed |
| Vector search | Stored as f32 BLOBs. An int8 index is loaded into memory only when searching, scanned exhaustively, and re-scored with f32. Filters and scope are applied before scoring | R5, R26 | Proposed, verified with proxy vectors |
| Endpoint probing | Input length, batch limit, and throughput are measured with requests. Vectors made from truncated input are not stored | R32, NFR5 | Proposed |
| Fusion | BM25 and vector ranks are fused with RRF | R4, R5 | Proposed |
| Autostart | Current-user Run registry key on Win11, systemd user service on Linux | R12, D6 | Proposed, verified in Phase 0 |

## Architecture

### Process structure

```mermaid
flowchart TD
    CLI["msgarc CLI"] -->|control channel| CTL
    STDIO["msgarc mcp (stdio)"] -->|control channel| CTL
    HC["MCP client (HTTP)"] -->|Streamable HTTP| MH
    subgraph DAEMON["msgarc daemon"]
        CTL["Control server"]
        MH["MCP HTTP"]
        SCH["Scheduler"]
        RUN["Job runner"]
        SR["Search"]
        SCH --> RUN
        CTL --> RUN
        CTL --> SR
        MH --> SR
    end
    RUN -->|JSON Lines| PLG["Source plugin (separate process)"]
    RUN --> DB[("SQLite")]
    SR --> DB
    SQL["sqlite3 CLI"] -.->|read-only| DB
```

- The daemon is the only process that opens the DB file. Write contention is structurally absent.
- The CLI and stdio MCP only send requests to the daemon. The search logic, the embedding client, and the vector index exist once, in the daemon.
- The `sqlite3` CLI opens the DB directly, read-only (R9).

### Subcommands

| Command | Behavior | Needs daemon |
|---|---|---|
| `msgarc start` | Starts the daemon as a detached process and returns once the control channel is open | - |
| `msgarc daemon` | Runs the daemon in the foreground. For debugging; `start` calls it internally. The systemd unit on Linux also runs this command | - |
| `msgarc stop` | Stops the daemon (R15) | Yes |
| `msgarc status [--json]` | The daemon's pid, the state of embedding, where MCP over HTTP listens, running and queued jobs, the last run of each stage and source, next scheduled time (R13), and a warning for each name of `self_names` that no item of its source has as a sender. The line of a last run ends with `, N warnings` when the plugin of that run wrote `log` records of level `warn`, as in `last: ingest chat-main ok (cli) at 2026-11-27T02:31:10+09:00, 259 items, 2 warnings`. `--json` prints the same state as one JSON object: `pid`, `http`, `embed`, `running`, `queued`, `last`, `next` and `unmatched_self_names`. Every entry of `last` has the number `warnings`, 0 for a run without any | Yes |
| `msgarc run [STAGE...] [--source NAME] [--full] [--reset-restrictions] [--reannotate] [--reembed] [--wait]` | Runs stages immediately (R14). STAGE is `ingest`, `index`, or `embed`; all of them if omitted. `--full` ignores the cursor and ingests from the beginning. `--reset-restrictions` replaces the restrictions a plugin attached with the declarations of this ingest. `--reannotate` has the plugins state the category of every stored item again, and the aliases of its container ([Categories](plugins.md#categories)). `--reembed` deletes the vectors of the current model and rebuilds them. With `--wait` the command returns when the job ended and prints one line per source and stage. The line of a source whose plugin wrote `log` records of level `warn` says how many and where their text is: `ingest chat-main: 259 items, 2 warnings (see plugin-chat-main.log in logs in the data folder)` | Yes |
| `msgarc search [QUERY] [--order relevance\|oldest\|newest] [--cursor CURSOR] [--limit N] [--any] [--source NAME]... [--kind KIND]... [--container ID]... [--sender TEXT] [--recipient TEXT] [--folder TEXT] [--category CATEGORY]... [--from WHEN] [--to WHEN] [--json]` | CLI search with the arguments of the `search` tool, unrestricted by scope; without `QUERY` it lists what the filters select. One line per item that matched, hit by hit with the anchor of each hit first: item id, time, container, sender, text, then `(edited)` where the source edited the item, and its reactions by key, earliest first, as `{ok 3: 김서연, 정민준; like 1}`: each key with how many reacted and the names the line has, and `N more keys` for the keys it leaves out (R52). `--json` gives the times. Then a line for each hit too large for one answer, with the `msgarc context` command that reads it, `(matches: N)` where the lines show fewer, or `(matches: at least N)`, and `(more with --cursor CURSOR)` where a page in time order reads on. `--json` prints the answer of the `search` tool instead, in its [result format](search.md#result-format), on one line. For evaluation, debugging and scripts | Yes |
| `msgarc context ITEM_ID [--before N] [--after N] [--thread] [--offset N] [--json]` | The items around one item, or its reply thread, as the `context` tool returns them, in the line format of `search`. `--offset` starts the text of the item at that character, to read a long text on. `--json` prints the answer of the `context` tool instead, on one line | Yes |
| `msgarc attachment list ITEM_ID [--json]`, `msgarc attachment find [--source NAME]... [--kind KIND]... [--container ID]... [--item ID]... [--sender TEXT] [--folder TEXT] [--from WHEN] [--to WHEN] [--name TEXT] [--mime TEXT] [--inline] [--min-size BYTES] [--stored] [--limit N] [--json]` | The attachments of one item, or those that meet conditions on their items and on the files, newest item first (R35). One line per attachment: item id, place in the item, time, source, sender, name, type, size, and whether the original is kept. `--json` prints one JSON object instead, whose `attachments` holds the rows: each with `item_id`, `pos`, `ts`, `source` and `name`, and where they apply `sender`, `container`, `title`, `folder`, `mime`, `size`, `stored` (`owned` or `referenced`), `hash`, and `inline` as `true` | Yes |
| `msgarc attachment get ITEM_ID POS [--out DIR]` | Writes the original of one attachment into a folder, after its size and hash matched the item (R36). The file name is made safe for the folder, and an existing file is not replaced | Yes |
| `msgarc attachment check [item conditions] [--json]` | Reads every kept original again and lists those that are gone, unreachable or changed. Exits with 1 when there is one. `--json` prints one JSON object instead: `checked`, `ok` and `problems`, each problem with `item_id`, `pos`, `name`, `source`, `problem` (`gone`, `unavailable`, `changed`, `not_found` or `failed`) and `detail` | Yes |
| `msgarc usage [--by source\|sender\|folder\|mime\|month] [item conditions] [--limit N] [--json]` | The attachments of the selected items, also of those deleted at their source, by group, those with the most bytes first, and a total: items, attachments, originals a plugin owns, and their bytes. An original that several attachments share counts for each. `--json` prints one JSON object instead: `rows`, the groups, and `total`, each with `key`, `items`, `attachments`, `kept` and `bytes` | Yes |
| `msgarc prune items [item conditions] --reason TEXT [--dry-run] [--json]` | Removes the items that meet the conditions, also those deleted at their source, with their attachments, for good (R37). At least one condition is required. A request longer than the megabyte the daemon reads, such as one with very many `--item` ids, is refused with exit code 2. `--json` prints the report as one JSON object instead: `dry_run`, `items`, `attachments`, `originals`, `bytes`, `shared`, `referenced` and `pending`, with `freed` except in a dry run and `problems` when a plugin could not delete | Yes |
| `msgarc prune attachments [item conditions] [--name TEXT] [--mime TEXT] [--inline] [--min-size BYTES] --reason TEXT [--dry-run] [--json]` | Removes the originals of the attachments that meet the conditions, also of items deleted at their source; the items stay (R38). `--dry-run` reports the counts and the bytes and removes nothing. Exits with 1 when a plugin could not delete. `--json` prints the report as `prune items` does | Yes |
| `msgarc compact` | Rebuilds the archive file without the space of removed rows (`VACUUM`) and empties the write-ahead log. It needs free space of about the size of the archive, and fails while a query or another program reads the archive | Yes |
| `msgarc plugin list`, `msgarc plugin check NAME [--fetch]`, `msgarc plugin protocol` | Lists plugins; checks the contract by calling `describe` and prints its answer: the name, protocol, kind and restrictions, each capability (`incremental`, `deletes`, `attachments`, `discard`, `annotate`, `read`) and the `annotator`, and with `--fetch` fetches from the start up to the plugin's first cursor or its end and prints the items and deletes counted and the time taken, storing nothing; prints the contract a plugin has to keep | No |
| `msgarc autostart enable`, `msgarc autostart disable` | Registers or unregisters autostart at logon | No |
| `msgarc token new --scope NAME` | Creates an HTTP token for a scope. The token is printed once, together with the `token_sha256` line to put in the configuration | No |
| `msgarc embed check` | Measures and reports the embedding endpoint's dimension, usable input length, batch limit, throughput and reproducibility, and whether `chunk.max_chars` fits | No |
| `msgarc eval --queries FILE` | Reports recall@10 and MRR of keyword, semantic, and hybrid search side by side for an evaluation query set | Yes |
| `msgarc mcp [--scope NAME]` | stdio MCP server. Launched by the MCP client. `--scope` selects the scope | Yes |

### Exit codes

| Code | Meaning |
|---|---|
| 0 | Success |
| 1 | Failure (including job failure) |
| 2 | Usage error |
| 3 | The daemon is not running (IC3) |

### Platforms (C3)

The daemon and the CLI provide the same features on Win11 and Linux. The configuration format, the DB format, the plugin protocol, the control channel messages, and the MCP tools are the same on both platforms. The table below lists every difference, and in code they live only in the `platform` module.

| Item | Win11 | Linux |
|---|---|---|
| Control channel | Named pipe `\\.\pipe\msgarc-<user>`. Its security descriptor names the current user as owner and as the only entry of the access list | Unix domain socket `$XDG_RUNTIME_DIR/msgarc/control.sock`. Permissions are 0600 |
| Single instance | The pipe is created as first-instance only | The lock file is taken first, then the socket is created |
| Staying resident | `msgarc start` launches a detached process without a console | A systemd user service runs `msgarc daemon`. Starting with `msgarc start` without the service also works |
| Autostart | Current-user Run registry key | systemd user service |
| Config folder | `%APPDATA%\msgarc` | `$XDG_CONFIG_HOME/msgarc`. Defaults to `~/.config/msgarc` |
| Data folder | `%LOCALAPPDATA%\msgarc` | `$XDG_DATA_HOME/msgarc`. Defaults to `~/.local/share/msgarc` |
| Child process cleanup | Job Object | SIGTERM to the process group, then SIGKILL if it does not exit |
| Stop request | `stop` on the control channel, Ctrl+C in a foreground `msgarc daemon` | `stop` on the control channel, SIGTERM, SIGINT |
| Network DB detection | The path is UNC or the drive type is remote | The filesystem type is NFS or CIFS |

- Release archives are built for `x86_64-pc-windows-msvc` and `x86_64-unknown-linux-musl`; development and CI build for the host, `x86_64-unknown-linux-gnu` on Linux. SQLite is built into the executable on both platforms, so that nothing depends on the distribution's SQLite version.
- On Linux, a stop request received as a signal takes the same path as `stop`. A running job stops at its last commit and the next run continues from there (R10, R15).
- On Linux, a socket file left behind by an abnormal exit is removed and recreated by the daemon that holds the lock file.
- If `XDG_RUNTIME_DIR` is not set, `/run/user/<uid>` is used. A client started without the variable finds the socket this way ([Phase 0](phase0-results.md#linux-unix-domain-socket)). Whether `sshd` sets the variable in a non-interactive session is not measured.
- The socket path cannot exceed 107 bytes. If the resolved path is longer, the daemon refuses to start and names the path.
- R9 on Linux: if the distribution's `sqlite3` is older than 3.43, it cannot query `items_fts` directly, because it does not know the `contentless_delete` option. Queries on `items` and `v_items` work. Measured with `sqlite3` 3.40.1 ([Phase 0](phase0-results.md#linux-checks)).

### File layout

The default locations of the config folder and the data folder are in the table in [Platforms](#platforms-c3). The layout below them is the same on both platforms.

| Path | Content |
|---|---|
| `<config folder>/config.toml` | Configuration |
| `<data folder>/archive.db` | DB (including WAL files) |
| `<data folder>/archive.db.lock` | Held by the daemon, the process that writes the DB. The operating system releases it when the process ends |
| `<data folder>/logs/daemon.log` | The daemon log |
| `<data folder>/logs/` | Daemon logs, plugin stderr |
| `<data folder>/plugins/` | Plugin executables (recommended location) |
| `<data folder>/plugin-state/<source name>/` | State the plugin keeps for itself (tokens, cache), and the originals of attachments it owns |

The data folder is changed with `storage.data_dir` and the DB location with `storage.db`. Both must be absolute paths, after variables are expanded. A relative path would depend on the folder msgarc starts in. On Windows, UNC paths are also accepted. Keeping the DB on a local disk is recommended. The behavior when the DB is on a network share is described in [Paths](#paths-r25). Do not place the DB on a path reached through WSL's `/mnt/c`.

### Paths (R25)

Every path setting in the configuration accepts a UNC path (`\\server\share\...`) exactly as it accepts a drive path.

| Path setting | UNC | Notes |
|---|---|---|
| Paths inside `[source.config]` | Supported | The host passes the value to the plugin unchanged |
| `plugin` executable | Supported | |
| `storage.data_dir` | Supported | Base location for logs and the plugin state folders |
| `storage.db` | Supported, with restrictions | See below |

The rules for handling paths are as follows.

- The host preserves paths as the user wrote them. It does not emit paths with the `\\?\` prefix to plugins, logs, or CLI output. Rust's `std::fs::canonicalize` adds this prefix on Windows and replaces a mapped drive letter with the UNC path behind it, so it is not used. Where an absolute path is needed, the host uses `std::path::absolute`, which adds no prefix and also works for a path that does not exist yet ([Phase 0](phase0-results.md#5-unc-path-handling)).
- Both backslash notation (`\\server\share`) and slash notation (`//server/share`) are accepted.
- Paths longer than 260 characters are accepted for files and folders. The exception is a plugin's working directory (`state_dir`): Windows refuses to start a process in a directory whose path is that long, so the host refuses to start a plugin whose working folder (the default state folder, or the data folder when `state_dir` is set) is that long, and the run of that source fails with the reason.
- A plugin that is a `cmd.exe` script cannot have a UNC working directory; `cmd.exe` falls back to the Windows directory. For such a plugin `state_dir` must be on a drive path.
- On a Linux daemon, `storage.db` and `storage.data_dir` are POSIX paths. UNC paths are meaningful in the path settings of a Windows daemon and in values passed to plugins that run on Windows.
- Environment variables are written as `${VAR}` on both platforms. On Windows, `%VAR%` is also accepted.
- In TOML, paths are written as single-quoted literal strings. In double-quoted strings every backslash has to be escaped.
- The daemon runs in the user session, so it accesses shares with the user's credentials. This is one more reason the daemon is not a Windows service.
- UNC paths are recommended over network drives mapped to a drive letter. A mapped drive may not be attached yet right after logon.
- If a share is unreachable, only the ingest of that source fails. The host records the failure and the scheduler retries.

**DB on a network share.** The SQLite documentation states that WAL does not work on network filesystems, because WAL uses shared memory. There is one exception. If `locking_mode=EXCLUSIVE` is set before the first access, SQLite does not use shared memory.

- If `storage.db` is a UNC path or is on a network drive, the host keeps a single connection and opens the DB with an exclusive lock. On Linux, it opens the DB the same way when the DB is on an NFS or CIFS mount.
- There are three costs. While the daemon runs, the `sqlite3` CLI cannot open the DB; in this configuration R9 is satisfied only after the daemon is stopped. Queries open read connections of their own, which cannot be opened while the writer holds the exclusive lock, so search does not answer in this configuration (see [Open items](#open-items)). If the network drops, the running job fails.
- Verified on a local filesystem on both platforms and, on Windows, on a share reached by UNC path and by mapped drive: a WAL DB opened with an exclusive lock created no `-shm` file, and a second process was refused with "database is locked" ([Phase 0](phase0-results.md#5-unc-path-handling)). The share was on the same machine; a share on another machine is not measured.
- The recommended configuration keeps the DB local and puts only source data and plugins on UNC.

### Configuration file

```toml
[storage]
data_dir = "%LOCALAPPDATA%/msgarc"         # Windows example; omit both keys to use the platform default
db       = "%LOCALAPPDATA%/msgarc/archive.db"

[[schedule]]
name   = "nightly"
at     = ["02:30"]                        # local time, daily
stages = ["ingest", "index", "embed"]
retry_after_minutes = 30

[[schedule]]
name          = "chat-poll"
every_minutes = 15                        # instead of at: every 15 minutes, counted from the hour
source        = "chat-main"               # optional; ingest only this source
stages        = ["ingest", "index"]

[[source]]
name    = "chat-main"                     # instance name, unique
plugin  = "plugins/msgarc-plugin-jsonl.exe"
args    = []
restrictions  = ["corp"]                        # optional; added to the plugin's own restrictions
self_names = ["홍길동"]                    # optional; the sender names under which you write in this source
enabled = true
cold = false                              # true: an index of its own, texts read from the source (cold-archive.md)
idle_timeout_minutes = 10                 # kill the plugin after this long without output
[source.config]                           # passed to the plugin verbatim
path = '\\nas\exports\chat'              # UNC path in a TOML literal string

[chunk]                                   # used only when embed is enabled
session_gap_minutes = 30
max_chars           = 1200

[embed]
enabled    = true                         # false: keyword search only, the endpoint is never called
base_url   = "http://127.0.0.1:8080/v1"    # shared server or a local serving process
model      = "qwen3-embedding-0.6b"        # the name the endpoint expects
batch_size = 16
clearances = []                         # restrictions that may be sent to the endpoint; every [embed] key is listed in embedding.md

[mcp.http]
enabled       = true
bind          = "127.0.0.1:7801"
# anonymous_loopback_scope = "cloud"                   # opt-in: tokenless loopback requests get this scope

[mcp.stdio]
default_scope = "cloud"                   # scope for `msgarc mcp` without --scope

[[mcp.scope]]
name         = "cloud"                    # a client that forwards results to a cloud LLM
clearances = []                         # sees unrestricted items only
token_sha256 = "<hex>"                    # printed by `msgarc token new --scope cloud`

[[mcp.scope]]
name         = "internal"
clearances = ["corp"]
token_sha256 = "<hex>"
show_addresses = true                     # answers carry mail recipients' addresses; names only when false (default)
```

`self_names` lists the sender names under which the user writes in a source, as the source stores them. Each is a string with a character that a sender name can match; an empty or blank one is refused with its line. `sources` returns them with the source to a scope that sees it, each name that a visible item has as a sender, and a client passes one as the `sender` of `search` to find what the user wrote (R49, [ADR 0015](../adr/0015-a-source-names-the-users-own-senders-and-sources-tells-them.md)). `msgarc status` warns for a name that no item of the source has as a sender, compared as `sender` compares.

The example is not exhaustive. The remaining `[embed]` keys are in [embedding.md](embedding.md#serving-only-c6-d3), the per-source `state_dir` in [plugins.md](plugins.md#execution-and-format-rules), the per-source `env` and `secrets` in [Plugin execution](security.md#plugin-execution), and `audit.log_queries` in [Audit log](security.md#audit-log).

A key or table that msgarc does not know, at the top level as in any table, makes the configuration fail with its name, so the daemon does not start. A misspelt `[[sources]]` therefore cannot leave every source out unnoticed. Only `[source.config]` takes any key, since the plugin reads it.

## Module layout

The repository is a Cargo workspace with six crates under `crates/`. The dependency direction is `msgarc-cli` -> `msgarc-core` -> `msgarc-protocol`. `msgarc-plugin-mail`, with the binaries `msgarc-plugin-imap`, `msgarc-plugin-pop3` and `msgarc-plugin-pst`, `msgarc-plugin-teams`, with the binary `msgarc-plugin-teams`, and `msgarc-plugin-jira`, with the binary `msgarc-plugin-jira`, depend on `msgarc-protocol` only.

- `msgarc-protocol` (lib): the plugin protocol v2 record types and their serialization rules, and the plugin's side of the lines: reading the request, writing one flushed line. It depends on `serde` and `serde_json` only. It is used by the host's `plugin` module and by plugins written in Rust.
- `msgarc-core` (lib): every module in the table below. It returns typed errors and knows nothing about exit codes or argument parsing. Running the daemon and running the stdio MCP bridge are library functions that the CLI calls.
- `msgarc-cli`: two binaries. `msgarc` parses arguments (`clap`), maps each subcommand to one core call, converts errors to the exit codes 0/1/2/3, and formats output for people. `msgarc-plugin-jsonl` is the reference and test plugin; of our crates it uses only `msgarc-protocol`. It lives in this package so that integration tests can find it through `CARGO_BIN_EXE_msgarc-plugin-jsonl`, which Cargo provides only for binaries of the same package.

Tests that need a real plugin process live in `crates/msgarc-cli/tests/`, those of the mail plugins in `crates/msgarc-plugin-mail/tests/`, those of the Teams plugin in `crates/msgarc-plugin-teams/tests/`, and those of the Jira plugin in `crates/msgarc-plugin-jira/tests/`. `msgarc-core` tests inject fakes through traits and spawn no process.

| Module | Crate | Responsibility |
|---|---|---|
| `config` | `msgarc-core` | Parsing and validating the configuration file |
| `store` | `msgarc-core` | Schema, migrations, queries |
| `text` | `msgarc-core` | Normalization, tokenization, query translation (pure functions) |
| `plugin` | `msgarc-core` | Protocol types (from `msgarc-protocol`), process execution, record validation |
| `pipeline` | `msgarc-core` | The `ingest`, `index`, and `embed` stages. Chunking runs inside `embed` |
| `embed` | `msgarc-core` | The `Endpoint` trait with its HTTP implementation, the `Embedder` over it, model change detection |
| `search` | `msgarc-core` | Keyword search, the int8 vector index (`search::vector`) and the daemon's semantic search service (`search::semantic`); `query` fuses the rankings |
| `query` | `msgarc-core` | The five read operations behind the MCP tools and `msgarc search`: arguments, the scope filter, answer shapes and response limits |
| `attachment` | `msgarc-core` | Finding attachments by item and file conditions, and reading an original from its plugin with the check against the item |
| `prune` | `msgarc-core` | Removal by the user, the list of originals for the plugins to discard, and `usage` |
| `daemon` | `msgarc-core` | Runtime, schedule loop, job runner, control server |
| `scheduler` | `msgarc-core` | When a schedule entry is due: pure functions over a clock reading and the stored state |
| `control` | `msgarc-core` | Control channel client |
| `mcp` | `msgarc-core` | Tool definitions, HTTP mount, stdio bridge |
| `clock` | `msgarc-core` | The wall clock behind a trait |
| `platform` | `msgarc-core` | Gathers everything that differs by platform in one place: the control channel, process detaching, autostart, child process cleanup, default folders, and network path detection. It has a Windows implementation and a Unix implementation |

| Purpose | Dependency |
|---|---|
| SQLite + FTS5 | `rusqlite` (`bundled`) |
| Async runtime, named pipe, Unix socket | `tokio` |
| MCP | `rmcp`. A version that supports 2026-07-28 |
| HTTP | `axum`. A loop of its own serves the connections with `hyper` and `hyper-util` (and `tower` to wrap the router), because `axum::serve` sets no timer and so no header read timeout |
| Calling the embedding endpoint | `ureq` with rustls ([ADR 0003](../adr/0003-embeddings-from-an-openai-compatible-endpoint.md)) |
| The mail plugins (crate `msgarc-plugin-mail`, binaries `msgarc-plugin-imap`, `msgarc-plugin-pop3` and `msgarc-plugin-pst`) | `imap` (exact alpha version, no default features), `rustls` with ring, `webpki-roots`, `mail-parser` with `full_encoding`, `jiff` to check times as the host reads them; POP3 by a client of its own; `outlook-pst` for PST, `encoding_rs` for its code pages, and `pstsmith` to write test files ([ADR 0004](../adr/0004-imap-mail-plugin-on-rust-imap-and-mail-parser.md), [ADR 0005](../adr/0005-pop3-plugin-beside-imap-in-one-mail-plugin-crate.md), [ADR 0006](../adr/0006-pst-plugin-on-outlook-pst-with-pstsmith-fixtures.md)) |
| The Teams plugin (crate `msgarc-plugin-teams`, binary `msgarc-plugin-teams`) | `snap` for Snappy, `crc32c` for the LevelDB checksums, `jiff` to check times as the host reads them; LevelDB files, IndexedDB records and V8 values by readers of its own ([ADR 0016](../adr/0016-teams-plugin-reads-the-desktop-cache-with-a-parser-of-its-own.md)) |
| The Jira plugin (crate `msgarc-plugin-jira`, binary `msgarc-plugin-jira`) | `ureq` with rustls and ring, the client of the embed stage; `jiff` to read Jira's times and check them as the host reads them; `blake3` for the scope of its cursor; Jira's wiki markup by a converter of its own; `rustls` and `ring`, the versions ureq uses, for a TLS server of the tests and the certificate it makes ([ADR 0017](../adr/0017-jira-plugin-reads-jira-data-center-over-rest-v2-with-ureq.md)) |
| Normalization | `unicode-normalization` |
| Hash | `blake3` |
| Configuration and serialization | `toml`, `serde`, `serde_json` |
| CLI | `clap` (in `msgarc-cli`) |
| Time | `jiff` |
| Logging | Append-only files written by the daemon (`daemon.log`, `audit.log`). `tracing` is a candidate once the files need rotation |
| Tool argument schemas | `schemars` |
| HTTP tokens | `sha2`, `getrandom` |
| Tests | `proptest` |

The decisions are recorded in `docs/adr/`, from the plugin protocol (0001), the MCP SDK (0002) and the embedding endpoint (0003) on.

## Phase plan

| Phase | Content | Evidence of completion |
|---|---|---|
| Phase 0 (spike) | Minimal rmcp server over stdio + HTTP (2026-07-28 and legacy clients, connecting with the latest Claude Code), named pipe and Unix socket round trip, autostart registration method, UTF-8 output from a Python plugin, UNC path handling, plugin execution over SSH, peer verification on the control channel | The result of running each of the seven |
| Phase 1 | `store`, `text`, `plugin`, the jsonl plugin, `ingest`, FTS `index`, foreground execution | The tests for R1-R4, R22, and R10 of the ingest and index stages pass |
| Phase 2 | Daemon, control channel on both platforms, scheduler, `start`, `stop`, `status`, `run`, autostart | The R11-R16 and IC3 tests pass on Win11 and Linux |
| Phase 3 | MCP over HTTP and stdio, keyword search, `context`, `range`, `sources`, `containers`, bind and authentication, scopes and restrictions, token issuance, limits, audit log | R6-R8, R18, R19, R23, R24, R26, IC2 pass; called from a real client |
| Phase 4 | First build `embed check` and measure the endpoint's dimension, input length, batch limit, and throughput. Then chunking, the HTTP embedder, model change detection, the int8 index and re-scoring, hybrid search, the evaluation harness | R5 measurements; the R10 test of the embed stage passes; the R29, R30, and R32 tests pass; re-scoring accuracy confirmed with real-model vectors |
| Phase 5 | The first real source plugins: mail over IMAP and POP3, and Outlook PST archives (D8, R20). Then the first messenger, Microsoft Teams, from the cache of its desktop client (D1, R50) | The R20 tests pass against fake IMAP and POP3 servers and synthetic PST files, and the R50 tests on a synthetic cache that Edge wrote; `msgarc` ingests and searches a real mailbox or archive and a real Teams cache |
| Phase 6 | Cold sources: PST groups searched through an index of their own and read from their files ([cold-archive.md](cold-archive.md)) | The R53-R55 tests pass; the owner's PST files are searched on Windows |

Phase 0 is complete. The results, and what they changed in this design, are in [Phase 0 results](phase0-results.md).

Phase 2 is complete. `start`, `daemon`, `stop`, `status`, `run` and `autostart enable|disable` work as the table above describes; `run` takes the stages `ingest` and `index` with `--source`, `--full`, `--reset-restrictions` and `--wait`. The R11-R16 and IC3 tests pass on Linux and on Win11.

Phase 3 is complete. The daemon answers the five tools on the control channel, `msgarc mcp [--scope NAME]` serves them on stdio, and with `[mcp.http]` the daemon serves them over Streamable HTTP. `msgarc search` asks the daemon. `msgarc token new --scope NAME` creates HTTP tokens. Scopes, restrictions, the limits and the audit log work as [mcp.md](mcp.md) and [security.md](security.md) describe. The R6-R8, R18, R19, R23, R24, R26, R27 and IC2 tests pass on Linux and on Win11, and Claude Code 2.1.332 ran a search followed by a context lookup over stdio and HTTP, with the new protocol version and with `MCP_PROTOCOL_NEGOTIATION=legacy`.

Phase 5 is in progress. `msgarc-plugin-imap` reads an IMAP account as [plugins.md](plugins.md#mail-plugins) describes, and its R20 tests pass against a fake IMAP server. `msgarc` with the plugin ingested a GreenMail server over TLS with a private CA (`ca_file`): a thread across `INBOX` and `Sent` became one container, EUC-KR mail was decoded, the next run fetched only the new mail, and `context` with `thread` followed the replies. `msgarc-plugin-pop3` reads the maildrop of a POP3 account, and its R20 tests pass against a fake POP3 server; with `msgarc`, it ingested GreenMail over TLS, fetched only the new mail on the next run, and left every mail on the server. `msgarc-plugin-pst` reads Outlook PST archives in place, and its R20 tests pass on PST files that pstsmith writes; with `msgarc`, two overlapping archives of one source were stored with the shared mail once, a second run read nothing, and `context` with `thread` followed a reply from one file to another. A real mailbox or archive has not been ingested yet; for an archive, `msgarc-plugin-pst --stats` on the real files is the first step. That is the remaining evidence for mail. `msgarc-plugin-teams` reads the cache of the Teams desktop client in place, as [plugins.md](plugins.md#teams-plugin) describes, and its 103 unit tests and 15 process-level tests pass on Linux; the process-level tests run it on a synthetic cache that Edge wrote. Their Win11 result is not recorded yet. On that cache the plugin and `teamscache` v0.1.4, a third-party reader, agree on all 19 messages: the same ids, sender names and times. They differ where expected, in the `delete` the plugin writes for the message the cache marks deleted and in the text of quoted replies and emoji. With `msgarc`, the cache was ingested as two sources, one per account, of 18 items and 1 item; a second run changed nothing; keyword search found a Korean message and the last text of an edited message, and not its earlier text; `context` with `thread` followed a channel reply to its post and a quoted reply to the message it quotes. `teamscache` read the real cache of a running client without skipping a record, but `msgarc-plugin-teams --stats` has not been run on a real cache. That run is the remaining evidence for Teams. `msgarc-plugin-jira` reads the issues, comments and kept changes of one Jira Data Center server over REST v2, as [plugins.md](plugins.md#jira-plugin) describes. Its 174 unit tests and 39 process-level tests pass on Linux: the unit tests run its paging against an in-memory model of Jira whose index can lag its database, with edits between pages and runs killed at every line, and the process-level tests run it against a fake Jira server. With `msgarc`, it read a public Jira Data Center 10.3 anonymously: 226 issues, 425 comments and 637 changes, equal to the counts Jira gives, and a moved issue was found by its old key. The owner's server, read with a token, has not been read yet; that is the remaining evidence for Jira.

Phase 4 is complete. With `[embed]` set, `msgarc run` adds the embed stage after the index stage: it chunks the conversations, sends the chunks that `embed.clearances` allows to an OpenAI-compatible endpoint, most recent first, and stops on a changed model or an input length the endpoint does not read. `msgarc run embed --reembed` builds the vectors again, `msgarc embed check` measures an endpoint, and `msgarc eval --queries FILE` scores the keyword, semantic and hybrid rankings. `search` fuses the keyword and semantic rankings and answers `semantic: unavailable` with keyword hits when the endpoint or the model fails. The R5, R10 (embed stage), R23, R29, R30, R32 and NFR5 tests pass on Linux and on Win11. Against a local llama.cpp server with Qwen3-Embedding-0.6B (Q8_0, CPU), hybrid search raised recall@10 over the lines of the hits from 0.695 to 0.897 on the synthetic corpus and from 0.633 to 0.780 on LoCoMo, and the int8 index with f32 rescoring held 1.000 of the exact top 10 over 44 and 1,978 query vectors; [eval/README.md](../../eval/README.md#semantic-search) has the numbers.

Phase 1 is complete. It provides these subcommands of the table above: `run` with the stages `ingest` and `index` and the flags `--source`, `--full` and `--reset-restrictions`, `search QUERY [--limit N]`, `plugin list` and `plugin check`. In Phase 1, `msgarc run` worked in the calling process; Phase 2 moved it into the daemon, which holds the lock file `<db>.lock` while it runs. [testing.md](testing.md#implemented-so-far) lists the tests for Phase 1. They pass on Linux and on Win11.

Phases 1-3 alone give a tool that is usable without embedding (R23). Phase 4 is an optional feature on top of that.

Phase 1 can be verified with the jsonl plugin alone, but real data arrives only with Phase 5. Once the messenger is chosen, Phase 5 may be moved ahead of Phase 2.

## Open items

| ID | Content | How to close |
|---|---|---|
| U1 | Order of magnitude of the conversation volume | Check the size of the export files. Feeds into vector memory and the NFR3 figures |
| U7 | Model name, API format, authentication, input limit, and rate limit of the shared serving | Check the endpoint's documentation, or make one call |
| U2 | GPU memory of the local serving machine and the actual usage of the candidate models | Check Task Manager; run local serving once |
| D14 | Which source's bodies are sent to which endpoint | Owner decision. Can be restricted with `embed.clearances` |
| R32, NFR5 | Proposed requirements for embedding | Approve the Proposed items (R32, NFR5) in the [requirements](../requirements.md) |
| U3 | Search evaluation query set | Write 20-30 queries from real conversations. A synthetic corpus with 44 questions and its harness are in [eval/](../../eval/README.md); they measure the MCP tools but do not stand in for real conversations |
| Jira on the owner's server | `msgarc-plugin-jira` read a public Jira Data Center 10.3 anonymously through `msgarc`, with the counts Jira gives. The owner's server has not been read: a token, rate limits, restricted comments and security levels were checked against the documentation and a fake server only, and that Jira's index catches up with an edit within the index lag, `index_lag_seconds`, is not measured | Ingest the owner's server with a token through `msgarc` |
| Teams on a real cache | `msgarc-plugin-teams --stats` has not been run on a real cache. The fields of the Teams schema come from third-party tools and one paper, not from a contract, and whether the real client moves values into blob files or writes numbered stores such as `replychains-2` is not known | Run `--stats` on the real cache, compare its counts with those `teamscache` reported there, then ingest it |
| D3 | Embedding model | With shared serving, the serving side decides. Qwen3-Embedding-0.6B was measured locally on CPU ([eval/README.md](../../eval/README.md#semantic-search)); if local serving allows a choice, compare candidates with `msgarc eval` |
| Mails attached as messages in PST files | `msgarc-plugin-pst` describes them and cannot hand them out: they have no bytes of their own, only properties | Write them as `.eml` if they are asked for; [microsoft/outlook-pst-rs#82](https://github.com/microsoft/outlook-pst-rs/issues/82) concerns opening them |
| R22 interpretation | Partial success in units of `cursor` records | Approve the R22 interpretation note in the [requirements](../requirements.md) |
| U8 | The clients to attach to scopes other than `cloud`, and their protocol versions | Confirm when the clients are chosen. If they speak the new protocol version, remove legacy client acceptance |
| U5 | Whether the PC is on at the scheduled time | Check the power settings. If it sleeps, add a wake timer |
| R11, R23, R24 | Proposed requirement changes and additions | Approve the Proposed items (R11, R23, R24) in the [requirements](../requirements.md) |
| R26, P2, G3, RISK7 | The priority and wording of R26, the problem and goal items, acceptance of the limits of scopes | Confirm the items marked To confirm (R26, P2, G3, RISK7) in the [requirements](../requirements.md) |
| Container levels | Whether to promote threads inside a room, or mail folders, to containers | The current design has one level. If needed, add a parent column to `containers` |
| Same-person linking | Linking one person's messenger account and mail address | Not in the current design. If needed, add it as a requirement |
| Resident plugins | Sources that have no export and must be watched continuously | Add `watch` to the protocol when a source needs it. The first messenger does not: `msgarc-plugin-teams` reads the client's cache on every run (D1) |
| Conflict between R25 and R9 | With the DB on UNC, the `sqlite3` CLI cannot open it while the daemon runs | Decide whether to keep the DB local or accept this restriction |
| Share on another machine | Exclusive-lock WAL and plugin execution were measured on a share of the same machine only | Repeat `spike-platform sqlite lock` against a share on another machine |
| Remote execution, network drop | What happens to a remote plugin when the network drops was not produced; only the end of the local `ssh` process was | Measure with a firewall rule, or rely on `ServerAliveInterval` and the no-output timeout |
| Log rotation | `daemon.log` and `audit.log` grow without bound | Rotate daily once their size matters |
| Cost of one search | The `sender` filter, the substring checks and the per-row checks of `mode: any` run in the host over every FTS match, in BM25 order, until `limit` hits are kept. A common term with a sender filter that matches little reads every match; four such calls hold all read connections. Semantic search checks its candidates 200 at a time in the database until 100 pass, so a sender filter that matches little checks every vector of the filtered chunks | The evaluation sets hold no such query: the median search took 1.6 ms on the synthetic corpus and 13 ms on LoCoMo. Measure one on real data; move `sender` into SQL or bound the rows read |
| Batch size after a refusal | A batch the endpoint refuses as too large halves the batch size for the rest of the run, so a server that limits a request by its total size can bring a run down to one chunk per request | Chunks stay within the measured input length, so only a limit on the request's size does this. If a server shows it, find the batch size once, as `embed check` does, instead of halving on every refusal |
| DB on a network path, queries | With the DB on a network path only one connection exists, and it belongs to the job runner; the read connections of the queries fail to open | Share the write connection with the queries between batches, as [Paths](#paths-r25) intends, when the DB is put on a share |
| `XDG_RUNTIME_DIR` over SSH | Whether `sshd` on Linux sets the variable in a non-interactive session | Run `ssh <linux host> 'echo $XDG_RUNTIME_DIR'`. The fallback works either way |
| Limits of scopes | Within one account, processes with the same user privileges and the `sqlite3` CLI cannot be blocked | When a boundary is needed, use [Isolated deployment](security.md#isolated-deployment). Decide which deployment to use |
| R19, R27, R28 | Proposed requirements for security hardening | Approve the Proposed items (R19, R27, R28) in the [requirements](../requirements.md) |

## References

- SQLite FTS5 Extension — https://sqlite.org/fts5.html
- fastembed-rs — https://github.com/Anush008/fastembed-rs (reviewed, not adopted; embedding is unified on serving)
- Qwen3-Embedding-0.6B model card — https://huggingface.co/Qwen/Qwen3-Embedding-0.6B
- rmcp — https://docs.rs/crate/rmcp, https://github.com/modelcontextprotocol/rust-sdk
- MCP 2026-07-28 changelog — https://modelcontextprotocol.io/specification/2026-07-28/changelog
- MCP 2026-07-28 Streamable HTTP — https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http
- Claude Code MCP documentation — https://code.claude.com/docs/en/mcp
- Claude Code skills documentation — https://code.claude.com/docs/en/skills
- SEP-2640 Skills Extension — https://modelcontextprotocol.io/seps/2640-skills-extension (reviewed, not adopted)
- MCP Skills extension overview — https://modelcontextprotocol.io/extensions/skills/overview
- Blog post on how Claude Code handles MCP skills — https://stacktoheap.com/blog/2026/11/27/skills-over-mcp-skillwell/ (secondary source)
- lindera-sqlite — https://docs.rs/lindera-sqlite (reviewed, not adopted)
