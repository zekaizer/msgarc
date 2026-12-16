# msgarc

A personal message archive your LLM can search and cite. Rust workspace under `crates/`: `msgarc-cli` -> `msgarc-core` -> `msgarc-protocol`.

## Always

- This repository is public and the tool handles private messages. Commit synthetic data only; real data, real configs and private terms stay under `.local/`. Never bypass the hooks with `--no-verify`.
- By default run only the tests of what changed (`cargo test -p <crate> <filter>`). The full suite is required before `main` is pushed.
- Platform-specific code lives only in the `platform` module of `msgarc-core`.

## Read before you act

| When | Read |
|---|---|
| Writing fixtures, examples, docs, commit or PR text; setting up a clone | `docs/dev/public-repo.md` |
| Running or adding tests; pushing | `docs/dev/test-process.md` |
| Writing Rust code; adding a crate, module or dependency; considering an ADR | `docs/dev/conventions.md` |
| Bumping the version, tagging a release, judging whether a change is breaking | `docs/dev/versioning.md` |
| Measuring search or the MCP tools, changing the evaluation corpus | `eval/README.md` |
| Looking up a requirement ID or its status | `docs/requirements.md` |
| Working on a module | its design file below |

| Module or area | Design file |
|---|---|
| Overall structure, subcommands, exit codes, `config`, `platform`, paths, phase plan | `docs/design/overview.md` |
| `store` | `docs/design/storage.md` |
| `plugin`, `msgarc-protocol`, `msgarc-plugin-jsonl` | `docs/design/plugins.md`; the contract itself is `crates/msgarc-protocol/PROTOCOL.md` |
| `text`, index stage | `docs/design/indexing.md` |
| `embed`, chunking, embed stage | `docs/design/embedding.md` |
| `search` | `docs/design/search.md` |
| Cold sources (`cold = true`), reading texts from the source | `docs/design/cold-archive.md` |
| `daemon`, `control` | `docs/design/daemon.md` |
| `mcp` | `docs/design/mcp.md` |
| Authentication, file permissions, plugin execution, limits, audit log | `docs/design/security.md` |
| Which test proves which requirement | `docs/design/testing.md` |
| Measured behavior of the MCP SDK, pipes, sockets, UNC paths, SSH and Python on Windows | `docs/design/phase0-results.md` |
