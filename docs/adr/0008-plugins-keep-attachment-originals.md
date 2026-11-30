---
status: accepted
date: 2026-11-30
---

# Plugins keep the originals of attachments, and the host keeps their metadata

## Context and Problem Statement

The archive stores the name, type and size of an attachment and nothing else (D11). An attachment cannot be opened again once its mail is gone from the server, and no command finds a mail by what is attached to it. Analysis of the content (text extraction, OCR, a model) is not wanted: the need is to keep the originals, to find them by their metadata, and to get one back as a file.

The sources differ in what an original is. A PST file is already an archive on the user's disk. A mail on an IMAP or POP3 server disappears when the server deletes it. A messenger export has its files in a folder. A plugin may also run on another machine over SSH. Who keeps the bytes, and how does the host reach them?

## Decision Drivers

- The archive outlives the source: an original survives its deletion on the server (G2).
- No second copy of what the user already keeps, such as a PST file of several gigabytes.
- The host stays free of source-specific formats; what a source is belongs to its plugin.
- A remote plugin does not send every attachment across the network during ingest.
- The stock `sqlite3` reads the metadata (R9).

## Considered Options

- The plugin keeps the originals; the host keeps metadata and asks the plugin for the bytes
- The host keeps the originals in a content-addressed store, sent as records during ingest
- The host keeps only a location and the plugin fetches from the source on request, with no copy
- The host keeps the whole original mail (`.eml`)

## Decision Outcome

Chosen option: "the plugin keeps the originals", because it is the only one that avoids a second copy of PST archives, keeps the bytes of a remote source on the remote machine, and leaves the host without a binary store or a MIME parser.

- An attachment record gains optional fields, so the protocol number stays 1: `stored` (`owned` or `referenced`), `ref`, `hash`, `inline` and `content_id`.
  - `owned`: the plugin holds a copy of its own, one per content, named by its BLAKE3 `hash`, which is then required. `referenced`: the bytes are in a file of the user's that the plugin only reads; `hash` is optional. Without `stored`, no original is kept.
  - `ref` is opaque to the host. A plugin reads every `ref` it ever wrote, also after an update.
  - An item is written only after its originals can be read back.
- A plugin that declares the capability `attachments` answers the request `attachment` with the bytes of one `ref`, or with an error that says whether the original is `gone` or only `unavailable` now. The host does not send the request to a plugin without the capability.
- The host stores attachments in their own table and compares them when an item arrives again, so that a second ingest fills them in.
- The host hands out an original only after its size and, where known, its hash match what was stored.
- The CLI lists the attachments of an item, finds attachments by item and file conditions, writes an original to a file, and checks that originals can still be read. The MCP tools are unchanged: they name attachments and return no content, and no MCP call starts a plugin.
- A plugin whose source can lose a mail keeps `owned` copies in its state folder (IMAP, POP3). A plugin whose source is a file or folder of the user's references it (`msgarc-plugin-jsonl`; PST archives, once their plugin reads attachment data).

### Consequences

- Good, because a PST archive is not copied and a remote source keeps its bytes where they are.
- Good, because the protocol number and the MCP contract stay as they are.
- Bad, because a backup of the archive now includes each plugin's state folder, which for a remote plugin is on another machine, and the files that `referenced` attachments point to.
- Bad, because a `referenced` original is lost when the user moves or deletes its file; the check command reports that and cannot repair it.
- Bad, because an original cannot be read while its plugin cannot run, such as a remote machine that is off.
- Bad, because mail stored before this change has no originals until its source is ingested again with `--full`, and mail a POP3 server already deleted never gets one.
- Bad, because the same file in two sources is kept twice.

### Confirmation

Ingest tests store, replace and keep attachments; CLI tests list, find, export and check them through `msgarc-plugin-jsonl`, including a missing file, a changed file and a `ref` that leaves the source's folder; the mail plugins' tests read back what they stored.

## Pros and Cons of the Options

### The host keeps the originals in a content-addressed store

- Good, because one folder is the whole backup and an original is always readable.
- Bad, because a PST archive is stored a second time and a remote plugin sends every byte during ingest.
- Bad, because binary records need a protocol the current plugins do not speak.

### Only a location, fetched from the source on request

- Good, because nothing is stored.
- Bad, because a mail deleted on the server is lost, which is what the archive exists to prevent.

### The host keeps the whole original mail

- Good, because it is the most faithful copy.
- Bad, because the host would parse MIME, and PST and messenger sources have no such file.
