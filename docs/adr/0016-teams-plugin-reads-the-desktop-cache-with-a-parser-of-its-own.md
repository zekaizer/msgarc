---
status: accepted
date: 2026-12-04
---

# Read Teams messages from the desktop client's cache with a parser of our own, tested on a cache that Chromium wrote

## Context and Problem Statement

The first messenger source is Microsoft Teams with a work account (D1). The Graph API needs an app registration and a consent that a tenant often gives only through its administrators, and a compliance export needs an administrator. The new Teams desktop client (WebView2, 2023 and later) keeps the conversations it has synced in an IndexedDB on the user's disk: LevelDB files that hold V8-serialized values, not encrypted. How does msgarc read that cache, how are the tests fed without a real cache, and how does the user find out whether the real cache reads well?

## Decision Drivers

- No network, no account permission and no administrator.
- The archive runs where msgarc runs: one binary for Windows and Linux, nothing else installed on the PC.
- The cache belongs to a running client. Reading it must not change it.
- Test data that is synthetic, and a reader that is not only tested against a writer by the same author.
- A way for the user to judge the real cache without showing its content to anyone.

## Considered Options

- A parser of our own for LevelDB files, IndexedDB keys and V8 values, in a new plugin crate
- A plugin that runs `teamscache` (Go, MIT) and converts its JSON
- A Python plugin on `ccl_chromium_reader` (MIT)
- A LevelDB engine crate and a V8 deserializer crate, with our mapping on top
- The Graph API with delegated permissions

## Decision Outcome

Chosen option: "A parser of our own", because the three formats are published and small enough to read directly, the reader then never opens the cache as a database, and the release holds one more binary and no runtime.

- The crate `msgarc-plugin-teams` has the binary `msgarc-plugin-teams` and depends on `msgarc-protocol` only among our crates. Beyond the workspace dependencies it takes `snap` for Snappy and `crc32c` for the block checksums.
- It reads `CURRENT`, the MANIFEST, the tables, the logs and the blob files as files. It starts no LevelDB engine, takes no `LOCK` and writes nothing into the cache.
- One source reads one account of the cache, named by its `<tenantId>:<userObjectId>`. A cache that holds several accounts is read by one source for each.
- Every run reads the whole cache and writes every message of the account once. Of the copies of a message, in the databases of several display languages or in numbered stores, the one with the highest Teams `version` is written, and of copies with the same `version` the one written last, so that an older copy does not undo an edit or a deletion. A message the client purged from its cache stays in the archive; only a message that the cache marks as deleted becomes a `delete` record.
- Damage that can hide a record of the account fails its fetch, and nothing of the account is written, since a partial read could bring back an edited text or a deleted message. Damage that can hide only records of another account does not fail this one. A log record that the end of a log cuts short is not damage, since it was never committed, and a file that the client removed during the read makes the plugin read the folder again.
- The tests read a synthetic cache that Edge, the engine of WebView2, wrote from a script in the repository. The cache is committed with the script that writes it. Damage is tested on copies that a test breaks. Values are also tested on bytes that Node's V8 serializer wrote.
- `msgarc-plugin-teams --stats PATH` prints counts only: files and bytes, accounts, conversations by type, messages by type and by month, and each kind of damage. It counts damage instead of failing. It is how the user judges a real cache.
- The implementation is written from the format descriptions of LevelDB, Chromium and V8. `ccl_chromium_reader` and `teamscache` were consulted for facts about the formats; no code of theirs is included.

### Consequences

- Good, because the plugin runs wherever msgarc runs and reads a cache that the client has open.
- Good, because the test cache comes from Chromium itself, so a reader bug that our own writer would share is not hidden.
- Bad, because the Teams schema is private and has no contract. An update of the client can move a field or a store. A field the plugin needs that changes its type fails the fetch. A field or a store that moves leaves messages out, which `--stats` shows, and nothing prevents it.
- Bad, because the cache holds what the client synced, not the whole history. What the client never loaded on this PC is not there.
- Bad, because we maintain three format readers. A change of Chromium's storage format, as the Snappy wrapper of 2025 was, is ours to follow.
- Bad, because the committed cache is rewritten only by hand, on a machine with Edge.

### Confirmation

The tests run the plugin binary on the committed cache and compare the records with the content the script wrote. On the same cache, the messages the plugin writes were compared once with those `teamscache` v0.1.4 reads. The user runs `--stats` on the real cache and compares the counts with what `teamscache` reported there.

## Pros and Cons of the Options

### A plugin that runs teamscache

- Good, because the tool read the user's real cache without a skipped record.
- Bad, because the PC needs a third-party binary beside msgarc, and its output has no edit time, no delete mark and no attachments.

### A Python plugin on ccl_chromium_reader

- Good, because the library is the reference reader of the forensics community.
- Bad, because the PC needs Python and the library, and the release would no longer be binaries alone.

### A LevelDB engine crate and a V8 deserializer crate

- Good, because less code is ours.
- Bad, because an engine opens the folder as a database: it takes the lock, replays the log and may compact. The crates for V8 values and for Chromium's wrappers are young and unverified here.

### The Graph API

- Good, because it returns the whole history.
- Bad, because it needs an app registration and consent that the user of a work tenant often cannot give.
