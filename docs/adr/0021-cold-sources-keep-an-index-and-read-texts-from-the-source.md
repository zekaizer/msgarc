---
status: accepted
date: 2026-12-16
---

# Cold sources keep an index of their own, and the host reads their texts from the source

## Context and Problem Statement

A PST archive is already an archive: files on the user's disk that no longer change. An ingest copies every text of it into `archive.db` all the same, and the database grows with mail that is rarely asked for. The owner wants such files to be a cold archive: grouped, searchable, and read from the files themselves when a query needs them.

Reading the files alone does not make them searchable in useful time, and the rule so far is that `items` in the database is the canonical data and that no MCP call starts a plugin. What does msgarc keep of a cold source, where, and how does a query reach the text?

Measured on two public PST files (770 MB, 11,139 mails, builds with optimization):

| | Linux | Windows 11, in a VM |
|---|---|---|
| Read every mail of the 666 MB file | 1.2 s | not measured |
| Start a process and read 1 mail by its place | 0.6 to 1.5 ms | 33 to 41 ms |
| The same for 100 mails | 8 to 24 ms | 68 to 82 ms |
| The same for 1,000 mails | 54 to 137 ms | 302 to 334 ms |

An ingest of both files makes 63.5 MB of tables: 16.4 MB of texts, 15.2 MB of `extra`, 13.4 MB of keyword index, and the rest metadata.

## Decision Drivers

- `archive.db` does not grow with a cold source, and dropping a cold source leaves nothing to clean in it.
- Korean keyword search (R4), scopes (R26) and the MCP tools (R17) work as for any other source.
- The answer time of a search does not depend on the size of the PST files.
- The host stays free of source formats; where a text lies is the plugin's knowledge.
- An MCP client gains no way to make msgarc read a file of its choice.

## Considered Options

- An index per cold source in a file of its own; texts read from the source through the plugin
- The same index without texts, inside `archive.db`
- No index: every query reads the PST files from start to end
- An index file per cold source that also holds the texts, compressed

## Decision Outcome

Chosen option: "an index per cold source in a file of its own; texts read from the source through the plugin", because it is the only one that keeps `archive.db` as it is, keeps no second copy of the texts, and still answers from an index.

- `cold = true` on a `[[source]]` makes the source cold. A cold source is the group: its plugin reads as many files and folders as its configuration names.
- The index of a cold source is a SQLite file with the schema of `archive.db`, in the folder `cold` of the data folder. It holds the items without `text` and `extra`, their keyword index, and the places of each text. It is derived data: deleting it loses nothing that the next ingest does not build again.
- The ids of a cold source's items and containers start at a multiple of 2^40 that belongs to the source, so an id alone tells which file holds it and the arguments of the tools stay as they are.
- A plugin that declares the capability `read` adds an opaque `ref` to each item, and answers the op `read`: it stays running for one query, reads a ref per line and answers each with its text. Both are optional fields and leave the protocol number at 2.
- A query starts the plugin once at most, for `read` only, with refs the host took from the index for items the scope sees, and with limits on the number of texts and on the time. This replaces the rule that no MCP call starts a plugin.
- A search leaves cold sources out unless the request names one in `source`, and says which cold sources may hold matches.
- A text that cannot be read leaves its item in the answer without the text, marked as unavailable.
- Cold items have no chunks and no vectors. Semantic search does not cover them.

### Consequences

- Good, because the cost in `archive.db` is the row of the source and those of its runs, and a cold source costs about 4 % of its PST files instead of 8 %, in a file that can be deleted.
- Good, because `read` is also what the originals of PST attachments need.
- Bad, because a text is gone from the answers while its file is away, and a query on Windows waits about 70 ms longer.
- Bad, because the stock `sqlite3` shows no texts of cold items (R9 holds for metadata only).
- Bad, because a new tokenizer version or new mapping rules mean reading the source again: the host has no text to rebuild the index from.
- Bad, because the keyword index still holds every pair of syllables of the texts. A cold source is no protection of the content.
- Bad, because two files mean two rankings: BM25 scores of a cold source and of `archive.db` do not compare, which is why a search does not mix them.

### Confirmation

The tests run the same queries on a source ingested hot and cold and compare the answers; a test takes the file away and puts it back; the size of `archive.db` is compared before and after a cold ingest. On the owner's archive, the time of a search is measured on the Windows PC.

## Pros and Cons of the Options

### The index without texts inside `archive.db`

- Good, because one connection answers every query and rankings can be mixed.
- Bad, because `archive.db` still grows by about 4 % of the PST files, and dropping a group means deleting rows and compacting.

### No index

- Good, because nothing is stored.
- Bad, because every query reads everything: 1.2 s for 666 MB on a fast machine with the file cached, so about 40 s for 20 GB, and longer from a disk.
- Bad, because ranking, counts, `context` by id and thread merging need what an index holds.

### An index file that also holds the texts, compressed

- Good, because no query starts a plugin, a missing PST file does not matter, and a new tokenizer version needs no source. It is the simplest of the four.
- Good, because the texts compressed one by one take 7.7 MB here, 1 % of the PST files.
- Bad, because it keeps the second copy of the texts that a cold archive is meant to avoid.
