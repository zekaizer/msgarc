# Changelog

All notable changes to msgarc are recorded here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html) as [docs/dev/versioning.md](docs/dev/versioning.md) describes. `0.0.z` releases are alpha: any of them may break any contract.

## [Unreleased]

## [0.0.2] - 2026-11-30

### Added

- Attachments keep their originals where the source plugin stores them ([ADR 0008](docs/adr/0008-plugins-keep-attachment-originals.md)). `msgarc-plugin-imap` and `msgarc-plugin-pop3` keep one copy per content in their state folder, whatever its size unless `attachment_max_bytes` sets a limit (`attachments = false` turns keeping off), and `msgarc-plugin-jsonl` reads files below its folder.
- `msgarc attachment list|find|get|check`: list and find attachments by conditions on their items and files, write an original to a file after checking it against the item, and report originals that are gone, unreachable or changed.
- Plugin protocol: the optional attachment fields `stored`, `ref`, `hash`, `inline` and `content_id`, the capabilities `attachments` and `discard`, and the requests `attachment` and `discard`.
- `msgarc prune items|attachments` removes items, or the originals of attachments, for good ([ADR 0009](docs/adr/0009-the-user-removes-items-and-originals.md)): by conditions, with a reason, and with `--dry-run`. What was removed does not come back when its source sends it again. `msgarc usage` shows what holds the attachments and their bytes, and `msgarc compact` returns the space of removed rows to the file system.
- Categories ([ADR 0010](docs/adr/0010-items-carry-a-category-that-plugins-assign-from-the-record.md)): an item says what it is, as `noise/NAME` for what nobody looks up again or `auto/NAME` for what a machine sent, or nothing for a message between people. `search` and `msgarc search` leave `noise` out unless `category` names it, and take `category` to restrict a search; a line shows the category of its item. `noise` is not embedded.
- The mail plugins state categories by rules of `[source.config]` (`categories`: by header, sender, subject and folder) and by built-in ones for spam flags, bounces, automatic replies, review notices and invitations (`default_categories = false` turns them off). `msgarc-plugin-jsonl` takes `categories` by sender and text.
- Plugin protocol: the optional item field `category`, the capability and request `annotate`, and `annotator` in `describe`. When a plugin's rules change, the host replays the stored items of its source, so the categories of the whole archive follow; `msgarc run ingest --reannotate` asks for it.
- `[[schedule]]` entries take `every_minutes` instead of `at`, to run at an interval, and `source`, to ingest one source only, so that each source is read as often as it needs.

### Changed

- **Breaking**: labels are called restrictions, and what a scope or the embedding endpoint may see is its clearances ([ADR 0011](docs/adr/0011-labels-become-restrictions-and-clearances-in-protocol-2.md)). In the configuration, `labels` of `[[source]]` and of a plugin's `[source.config]` is `restrictions`, and `allow_labels` of `[[mcp.scope]]` and `[embed]` is `clearances`; `--reset-labels` is `--reset-restrictions`. The daemon refuses the old keys.
- **Breaking**: the plugin protocol is version 2. `labels` of `describe` and of an item is `restrictions`. A plugin that answers protocol 1 is refused, and so is a line with a field `labels`, such as an item of an export written for version 1.
- **Breaking**: the database schema is version 6. Attachments are rows of the new table `item_attachments`; the JSON column `items.attachments` is gone. `items` and `item_attachments` gain `removed_at` and `removed_reason`, and the table `discards` is new. `items` gains `category` and `category_name`, `sources` gains `annotator`, and `v_items` shows the category. The table `labels` is `restrictions` and the columns `label_mask` are `restriction_mask`. The migrations run when the daemon starts and cannot be undone.
- The chunker version is 4: the first embed stage after the update chunks every container again. A chunk whose text stays the same keeps its vector.
- Mail already in the archive gets originals with `msgarc run ingest --source NAME --full`.

## [0.0.1] - 2026-11-29

The first release.

### Added

- `msgarc`, one executable for Linux and Windows: a daemon that ingests sources through plugins on a schedule or on request, keeps a full-text index with Korean substring search, and serves the archive to LLM clients.
- CLI: `start`, `stop`, `status`, `run` (stages `ingest`, `index`, `embed`; `--source`, `--full`, `--reset-labels`, `--reembed`, `--wait`), `search` with the filters of the `search` tool, `context`, `autostart enable|disable`, `token new`, `plugin list|check`, `embed check` and `eval`.
- MCP over stdio (`msgarc mcp`) and Streamable HTTP, with protocol versions 2026-07-28 and 2025-11-25, and five tools: `search`, `context`, `range`, `sources`, `containers`. A line names its item by `source_item_id`, and lists its attachments and, for mail, its recipients and folder.
- Scopes and labels that decide what each MCP connection sees, Bearer tokens for HTTP, recipient addresses only for scopes with `show_addresses`, and an audit log without item text or queries.
- Optional semantic search through an OpenAI-compatible embedding endpoint (`[embed]`): chunks that end at sessions, length limits and label changes, an int8 vector index with f32 rescoring, and hybrid ranking with keyword search.
- The plugin protocol (JSON Lines over stdio, protocol 1) and four plugins: `msgarc-plugin-jsonl`, `msgarc-plugin-imap`, `msgarc-plugin-pop3` and `msgarc-plugin-pst`.

[0.0.2]: https://github.com/zekaizer/msgarc/releases/tag/v0.0.2
[0.0.1]: https://github.com/zekaizer/msgarc/releases/tag/v0.0.1
