# msgarc verification map

This folder is the maintained source for verifying what msgarc users see. Read this index before driving the app, then use the matching feature file as the recipe. Every command runs from the repository root, with `V=.claude/skills/verify-msgarc/verify.sh`.

## Baseline preconditions

- `RUN=$($V up)` started an instance of this run, and `$V doctor "$RUN"` prints only `ok` lines.
- The archive holds the seed of `../seed/`. Item ids: `c1`…`c5` are 1…5, `f1` is 6, `f2` is 7, `m1` is 8. Container ids: `팀 채팅` is 1, `가족방` is 2, `회의록 공유` is 3.
- Scopes: `cloud` allows no restriction and is the stdio default; `internal` allows `corp` and shows recipient addresses; `corp-names` allows `corp` and shows recipient names only. `c5` and all of `work-mail` (`m1`) are restricted `corp`.
- The CLI sees everything; MCP sees its scope.
- Never drive an instance that this run did not start.
- The baseline has no `[embed]`: `search` answers `semantic: disabled`. [Semantic search](./semantic-search.md) needs an instance started with `VERIFY_EMBED_URL` and an endpoint the user runs.
- The baseline reads its seed with `msgarc-plugin-jsonl`. [Mail sources](./mail-sources.md) needs an instance started with `VERIFY_MAIL=imap`, `pop3` or `pst`, which has its own seed and ids.

## Driving conventions

- Start every recipe from the baseline. A recipe that changes the instance (stops the daemon, re-ingests) says so, and runs last or on an instance of its own.
- Name every capture after the feature and step, such as `search-stdio-new`, so that the evidence file says what it proves.
- Treat every command as literal. Keep the JSON arguments and the Korean query text as written.
- Stable handles are tool names, argument names, item and container ids of the seed, CLI subcommands, and status line prefixes (`daemon: running, pid `, `mcp: `). Do not match on log timestamps or on the order of keys in JSON.

## Proof and skip reporting

- A tool proof is the request and the answer from `<name>.mcp.txt`, plus the matching `audit.log` line.
- A CLI proof is `<name>.txt` with command, stdout, stderr and exit code.
- A scope or token proof shows the same request answered by two scopes, or the refusal and its audit line.
- Record the feature ID and the entry point (CLI, stdio new, stdio legacy, HTTP new, HTTP legacy) with every artifact.
- Report an entry point you could not reach with the attempted command and the unmet precondition. Do not report it as verified through another entry point.

## Feature entry contract

Each feature file starts with an H1 title and one paragraph describing the user-visible behavior. It then uses exactly four H2 sections in this order.

1. `Sub-features` lists short IDs with one line for each behavior.
2. `How to get to it (user POV)` lists every user entry point.
3. `Driving it with verify.sh` starts with `Preconditions:` and uses labeled bullets that pair each user action with an exact command and observable result.
4. `Gotchas` lists traps that can waste or invalidate a verification run.

## Features

- [Ingest and index](./ingest-and-index.md): `msgarc run`, the plugin, progress and the result report, `status`.
- [Search and context](./search-and-context.md): `search` by CLI and MCP, then `context` around a hit and along a reply thread.
- [Browse the archive](./browse.md): `sources`, `containers` and `range` with cursors.
- [Scopes, tokens and the audit log](./scopes-tokens-audit.md): what each scope sees, HTTP authentication and refusals, the audit lines.
- [Semantic search and the embed stage](./semantic-search.md): chunking and embedding, `semantic: ok` and fused hits, `embed check`, `eval`, `--reembed`. It needs an embedding endpoint and an instance of its own.
- [Mail sources](./mail-sources.md): the IMAP, POP3 and PST plugins: what a mail becomes, recipients and folders by scope, the next run, what the plugins send to the server, misconfigured sources, `--stats`. It needs an instance of its own per plugin.
- [Daemon lifecycle](./daemon-lifecycle.md): `status`, `stop`, exit code 3 without a daemon. It ends the instance.
