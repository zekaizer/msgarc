<p align="center">
  <img src="docs/assets/logo.svg" width="112" alt="msgarc logo: a round speech bubble that is also a magnifying glass">
</p>

<h1 align="center">msgarc</h1>

<p align="center"><strong>A personal message archive your LLM can search and cite.</strong></p>

<p align="center">
  <img alt="Status: early development" src="https://img.shields.io/badge/status-early%20development-orange">
  <img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue">
  <img alt="Platforms: Windows 11 and Linux" src="https://img.shields.io/badge/platform-Windows%2011%20%7C%20Linux-lightgrey">
</p>

msgarc keeps a continuous backup of your mail and messenger conversations on your own machine. It gives LLM clients read-only tools, over MCP, to search that archive and quote what they find together with the surrounding conversation.

> [!NOTE]
> msgarc is in early development. The daemon ingests through plugins on a schedule or on request, keeps the full-text index, starts at logon (`msgarc start`, `msgarc run`, `msgarc status`, `msgarc autostart enable`), serves the five MCP tools over stdio (`msgarc mcp`) and HTTP, with scopes, tokens and an audit log, and with `[embed]` adds semantic search through an embedding endpoint. `msgarc-plugin-imap` and `msgarc-plugin-pop3` read a mail account over IMAP or POP3, `msgarc-plugin-pst` imports archived Outlook mail from PST files, `msgarc-plugin-teams` reads Microsoft Teams messages from the cache of the Teams desktop client, and `msgarc-plugin-jira` reads the issues, comments and changes of a Jira Data Center server.

## Why

- The answer you need is somewhere in an old conversation, and in-app search does not find it. It matches whole words, in one app at a time.
- Korean makes this worse. Stock full-text tokenizers split on spaces, so a search for `회의` misses `주간회의`. msgarc indexes character bigrams, so any substring of two or more syllables matches.
- LLM clients cannot see your chats. msgarc gives them tools that return the matching messages with their source, room, sender and time, so an answer can point at what was actually said.

## How it works

```mermaid
flowchart LR
    SRC["Mail (IMAP)<br>Teams cache<br>messenger exports"] --> PLG["Source plugins"]
    PLG -->|JSON Lines| DAEMON
    subgraph DAEMON["msgarc daemon"]
        direction TB
        ING["ingest"] --> IDX["index"] --> EMB["embed<br>(optional)"]
    end
    DAEMON <--> DB[("SQLite + FTS5")]
    CLI["msgarc CLI"] -->|control channel| DAEMON
    LLM["LLM client"] -->|MCP: stdio or HTTP| DAEMON
```

- **Source plugins.** A source is a separate executable that speaks JSON Lines on stdin and stdout. It can be written in any language, and a new source is added without rebuilding msgarc.
- **One SQLite file.** Messages are the canonical data; the FTS5 index and the vectors are derived from them. The stock `sqlite3` CLI can read the archive directly.
- **Keyword search that works for Korean.** Text is normalized and split into bigrams before it reaches FTS5.
- **Optional semantic search.** Embeddings come from an OpenAI-compatible endpoint that you configure, on your own machine or on a shared server. msgarc never loads a model itself. Keyword and vector rankings are fused with reciprocal rank fusion. With embedding turned off, everything else still works.
- **MCP server.** stdio and Streamable HTTP expose the same five read-only tools: `search`, `context`, `range`, `sources`, `containers`.
- **Daemon and CLI.** One daemon owns the database, runs ingest, index and embed on a schedule, at times of the day or at an interval per source, and catches up on runs it missed. `msgarc start`, `status`, `run` and `stop` control it.
- **Scopes and restrictions.** A source or an item can carry a restriction such as `corp`. Every MCP connection belongs to a scope that lists the restrictions it is cleared for, so a client that forwards results to a cloud model can be limited to unrestricted items.
- **Categories.** A plugin says what an item is: `noise` such as spam and bounces, which a search leaves out unless asked, or `auto` such as review notices and invitations. The rules live in the plugin's configuration, and a changed rule reaches the mail already archived.

## What it is not

- It does not send or reply to messages. The archive is read-only.
- It is not a multi-user service. It is built for one person and their own LLM clients.
- It has no search GUI. The interfaces are the MCP tools and the CLI.
- Scopes are not a security boundary inside one OS account. [Security hardening](docs/design/security.md) describes what they protect against and how to deploy when a real boundary is needed.

## Privacy

- Ingest and index do not send message content to any machine other than the ones you configure.
- Embedding sends chunk text only to the endpoint named in the configuration, and restrictions can keep chosen sources out of it.
- HTTP access requires a token unless you explicitly enable anonymous loopback.
- Every query is recorded in an audit log that contains no message content.

## Roadmap

| Phase | Content |
|---|---|
| 0 | Spikes: MCP SDK over stdio and HTTP, control channel on both platforms, autostart, UNC paths, remote plugins over SSH |
| 1 | Storage, text normalization, plugin protocol, reference JSON Lines plugin, ingest, FTS index |
| 2 | Daemon, control channel, scheduler, `start` / `stop` / `status` / `run`, autostart |
| 3 | MCP over HTTP and stdio, keyword search and context tools, authentication, scopes and restrictions, audit log |
| 4 | Chunking, embedding endpoint client, vector index, hybrid search, evaluation harness |
| 5 | The first real source plugins: mail over IMAP and POP3, Outlook PST archives, and Microsoft Teams from the cache of its desktop client |

Phases 0 to 4 are done ([Phase 0 results](docs/design/phase0-results.md)). Phases 1 to 3 give a usable tool without embedding. Phase 4 is optional on top of that.

## Documentation

- [Quickstart](docs/quickstart.md): install, search a sample, connect Claude Code, add a mail account.
- [Requirements](docs/requirements.md): what msgarc must do, open decisions, risks.
- [Plugin protocol](crates/msgarc-protocol/PROTOCOL.md): the contract for writing a source plugin. `msgarc plugin protocol` prints it.
- [Design overview](docs/design/overview.md): architecture, subcommands, configuration, and links to the per-topic design files (storage, plugins, indexing, embedding, search, daemon, MCP, security, testing).
- Development: [conventions](docs/dev/conventions.md), [test process](docs/dev/test-process.md), [versioning](docs/dev/versioning.md), [public repository rules](docs/dev/public-repo.md).

## Development

A Cargo workspace with six crates: `msgarc-cli` -> `msgarc-core` -> `msgarc-protocol`, and three plugin crates on `msgarc-protocol` alone, `msgarc-plugin-mail` for the mail plugins, `msgarc-plugin-teams` for the Teams plugin and `msgarc-plugin-jira` for the Jira plugin.

```bash
cargo build
```

```bash
cargo test --workspace
```

This is a public repository for a tool that handles private messages. Fixtures, examples and docs use synthetic data only. Before the first commit in a clone, enable the hooks and create the private denylist as described in the [public repository rules](docs/dev/public-repo.md).

## License

[MIT](LICENSE)
