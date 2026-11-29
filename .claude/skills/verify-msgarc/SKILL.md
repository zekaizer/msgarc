---
name: verify-msgarc
description: Drive a real, isolated msgarc (the `msgarc` CLI, its daemon, and the MCP tools over stdio and HTTP) on Linux and capture evidence that a feature works as a user or an MCP client sees it. Use it to prove a change to ingest, search, the five MCP tools, scopes and labels, tokens, the audit log, or the embed stage and semantic search (with an embedding endpoint) end to end, beyond `cargo test`.
---

# Verify msgarc

msgarc has no GUI. Its users touch three surfaces: the `msgarc` CLI, which talks to one daemon over the control channel; MCP over stdio (`msgarc mcp`), which an MCP client starts; and MCP over Streamable HTTP, which the daemon serves at `/mcp`. This skill starts a daemon of its own with synthetic data, drives those surfaces, and writes evidence to `target/verify-msgarc/<run>/`.

Everything goes through `verify.sh` in this folder. Run it from the repository root. It is Unix only; on Windows the behavior is covered by `cargo test` (see `docs/dev/test-process.md`), not by this skill.

The feature recipes are in [features/README.md](features/README.md). Read it before you drive anything.

## Launch

```bash
RUN=$(.claude/skills/verify-msgarc/verify.sh up)
```

`up` builds the dev binaries (`cargo build --bins`; set `MSGARC_BIN_DIR` to use other ones), then creates the instance:

- `/tmp/msgarc-verify-$RUN/` (mode 0700): the configuration, the seed input, the archive, the logs and the control socket. It lives in `/tmp` and not in `$TMPDIR`, because the socket path may not exceed 107 bytes.
- Two sources from `seed/`. `chat-main` (kind `chat`) has 7 items in `팀 채팅` and `가족방`; `c5` is labeled `corp`, and `c1` ← `c2` ← `c3` is a reply chain. `work-mail` (kind `email`) has 1 item, sent to Kim Minsu with lee@corp.example copied, in the folder `Sent Items`, with one attachment, and its plugin labels the whole source `corp`.
- Three scopes. `cloud` allows no label and is the stdio default; `internal` allows `corp` and shows recipient addresses; `corp-names` allows `corp` and shows recipient names only (stdio only). `cloud` and `internal` have a fresh HTTP token each in `run.env` (`CLOUD_TOKEN`, `INTERNAL_TOKEN`). HTTP binds `127.0.0.1:0`, and the bound URL is recorded as `MCP_URL`.
- The daemon is started with `msgarc start`, and `msgarc run --wait` ingests and indexes the seed.
- With `VERIFY_EMBED_URL` set to an OpenAI-compatible endpoint (`http://host:port/v1`), the configuration also gets `[embed]`, and the seed run embeds the chunks that no label blocks. `VERIFY_EMBED_MODEL` (default `qwen3-embedding-0.6b`) and `VERIFY_QUERY_PREFIX` (TOML basic-string content, default the Qwen3 question instruction) name the model. Without it there is no `[embed]`, and `search` answers `semantic: disabled` (R23).

Ready means `up` printed the run id and exited 0: the daemon answered `status` and the seed is ingested, indexed and, with an endpoint, embedded. `up` prints the run id only. If the daemon does not start, `up` exits non-zero and names `daemon.log`. If the seed run fails, `up` removes the instance itself, keeps `up.txt`, `audit.log` and `daemon.log` in the evidence folder it names, and exits non-zero.

The seed is ingested in a fixed order, so the item ids are stable: `c1`…`c5` are 1…5, `f1` is 6, `f2` is 7, `m1` is 8.

Several runs can exist at once. Each has its own folder, socket, port and archive. Never drive an instance whose `run.env` this run did not create, and never point `MSGARC_CONTROL` or `XDG_CONFIG_HOME` at the user's own daemon.

## Doctor

```bash
.claude/skills/verify-msgarc/verify.sh doctor "$RUN"
```

It is read-only. It checks that the folder is private, the daemon answers at this run's socket with the pid that `up` recorded, `status` shows the recorded MCP URL, the binary was built from the current commit (`-dirty` included; edits under this skill folder do not count), and the archive holds the 8 seed items. With an endpoint, it also checks that `status` shows `0 chunks without a vector` and no `semantic search is unavailable` warning. Run it first, and again whenever something looks off. Any `FAIL` line means: run `down` and start a new instance; do not drive this one.

## Drive

```bash
# The CLI: records the command, stdout, stderr and exit code in <name>.txt.
.claude/skills/verify-msgarc/verify.sh cli "$RUN" search-cli -- search 회의

# MCP over stdio, as an MCP client that starts `msgarc mcp [--scope SCOPE]`.
.claude/skills/verify-msgarc/verify.sh mcp "$RUN" stdio-search stdio new <<'EOF'
call search {"query": "주간회의"}
call context {"item_id": 1, "before": 2, "after": 2}
EOF

# MCP over HTTP with the token of a scope: cloud, internal, none (no header) or a literal token.
.claude/skills/verify-msgarc/verify.sh mcp "$RUN" http-search http legacy internal <<'EOF'
call search {"query": "회의록"}
EOF
```

`mcp RUN NAME TRANSPORT PROTOCOL WHO [--header 'Name: value']...` reads steps from stdin: `discover`, `list`, `call <tool> <json arguments>`, and `raw <json-rpc message>`. `PROTOCOL` is `new` (2026-07-28: `_meta` on every request and, over HTTP, the `MCP-Protocol-Version`, `Mcp-Method` and `Mcp-Name` headers) or `legacy` (2025-11-25: `initialize` first). For stdio, `WHO` is the `--scope` argument; leave it empty for the default scope. Extra `--header` options apply to HTTP only.

Each step prints one line, which is also saved in `<name>.out`:

- `ok <json>`: the result. For a tool call this is the tool's answer, as the client reads it.
- `tool-error <text>`: a tool result with `isError`.
- `rpc-error <json>`: a JSON-RPC error.
- `http <status> <body>`: a non-200 HTTP answer.

The full exchange is in `<name>.mcp.txt`. Over HTTP it also records each response header whose name starts with `Mcp-` as a `<< header Name: value` line before the body.

The daemon itself can be inspected read-only with the CLI (`cli "$RUN" status -- status`). The archive is a SQLite file at `/tmp/msgarc-verify-$RUN/data/archive.db`. Read it with `python3 -I -c 'import sqlite3, sys; ...'` and open it as `file:<path>?mode=ro`; a `sqlite3` CLI may not be installed, and the daemon must stay the only writer.

## Evidence

Everything lands in `target/verify-msgarc/$RUN/`, which `/target` keeps out of git:

- `up.txt` holds the output of `start` and of the seed ingest.
- `<name>.txt` holds each CLI run.
- `<name>.out` and `<name>.mcp.txt` hold each MCP session.
- `audit.log` and `daemon.log` are copied by `verify.sh logs "$RUN"` and again by `down`.

Proof standards:

- Drive the path a user or an MCP client takes. Call the tools through `msgarc mcp` or `/mcp`. Do not call `query::Archive` from a test or read the DB in place of a tool answer.
- Capture the action and the resulting state. For a tool, that is the request and the answer in the transcript. For a scope or a token, show the same query answered differently by two scopes.
- Verify side effects too. Each tool call adds one line to `audit.log`, with the access path, the scope, the tool and the result count, and never the item text or the query. A refused HTTP request adds a `refused=` line. Copy the log with `logs` and quote the lines.
- No mocks. The plugin is the real `msgarc-plugin-jsonl` reading the seed files. The embedding endpoint is a real server the user runs, given with `VERIFY_EMBED_URL`; without one, semantic search is unreachable and `search` answers `semantic: disabled` (R23).
- A tool error is a result. A missing or hidden id answers `tool-error there is no item with id N`. Report it as such, not as a failure of the run.

## Cleanup

```bash
.claude/skills/verify-msgarc/verify.sh down "$RUN"
```

`down` copies the logs into the evidence folder and sends `msgarc stop` to this run's socket. If the daemon is still alive after 10 s, it kills the recorded pid, and only when that pid is still a process named `msgarc`. Then it removes `/tmp/msgarc-verify-$RUN/`. The evidence folder stays. Run `down` after a failed attempt as well. Never use `pkill` or `killall` by name: the user may run their own daemon.

## Helpers

- `verify.sh`: `up` (with `VERIFY_EMBED_URL` for an endpoint), `doctor RUN`, `cli RUN NAME -- ARGS...`, `mcp RUN NAME stdio|http [new|legacy] [WHO] [--header 'K: V']...`, `logs RUN`, `down RUN`.
- `mcp_client.py`: the MCP client that `verify.sh mcp` runs. Its usage is in its docstring (`python3 mcp_client.py --help`).
- `seed/chat/a.jsonl`, `seed/mail/a.jsonl`: the synthetic input, plugin protocol v1 item records. Keep them synthetic; the repository is public.
