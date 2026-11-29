# Changelog

All notable changes to msgarc are recorded here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html) as [docs/dev/versioning.md](docs/dev/versioning.md) describes. `0.0.z` releases are alpha: any of them may break any contract.

## [0.0.1] - 2026-11-29

The first release.

### Added

- `msgarc`, one executable for Linux and Windows: a daemon that ingests sources through plugins on a schedule or on request, keeps a full-text index with Korean substring search, and serves the archive to LLM clients.
- CLI: `start`, `stop`, `status`, `run` (stages `ingest`, `index`, `embed`; `--source`, `--full`, `--reset-labels`, `--reembed`, `--wait`), `search` with the filters of the `search` tool, `context`, `autostart enable|disable`, `token new`, `plugin list|check`, `embed check` and `eval`.
- MCP over stdio (`msgarc mcp`) and Streamable HTTP, with protocol versions 2026-07-28 and 2025-11-25, and five tools: `search`, `context`, `range`, `sources`, `containers`. A line names its item by `source_item_id`, and lists its attachments and, for mail, its recipients and folder.
- Scopes and labels that decide what each MCP connection sees, Bearer tokens for HTTP, recipient addresses only for scopes with `show_addresses`, and an audit log without item text or queries.
- Optional semantic search through an OpenAI-compatible embedding endpoint (`[embed]`): chunks that end at sessions, length limits and label changes, an int8 vector index with f32 rescoring, and hybrid ranking with keyword search.
- The plugin protocol (JSON Lines over stdio, protocol 1) and four plugins: `msgarc-plugin-jsonl`, `msgarc-plugin-imap`, `msgarc-plugin-pop3` and `msgarc-plugin-pst`.

[0.0.1]: https://github.com/zekaizer/msgarc/releases/tag/v0.0.1
