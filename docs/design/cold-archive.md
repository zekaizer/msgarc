# Cold archive

Status: proposed, not implemented. The decision is [ADR 0021](../adr/0021-cold-sources-keep-an-index-and-read-texts-from-the-source.md).

A cold source is searched through an index of its own and read from its files. The first is `msgarc-plugin-pst`. A source without `cold = true` works as before in every respect.

## Configuration

| Key | Where | Default | Meaning |
|---|---|---|---|
| `cold` | `[[source]]` | `false` | The source is cold. Needs a plugin with the capability `read`; the ingest says so otherwise |
| `recursive` | `[source.config]` of `msgarc-plugin-pst` | `false` | A folder in `paths` is read with its subfolders |

- A group of PST files is one cold source: one name to search by, one set of restrictions, one index file. Files that different scopes may see belong in different groups.
- A source that has items in `archive.db` cannot become cold, and a cold source cannot become hot: the ingest fails and says to use another name, or to remove the items first.

## Storage

- `<data folder>/cold/<n>.db` has the schema of `archive.db`. `sources.cold_no` in `archive.db` holds `n`, from 1, never used again. The source's cursor is in the cold file, in one transaction with its items; its `job_runs` rows are in `archive.db`.
- Row ids of items and containers start at `n * 2^40`. Ids stay below 2^53, the largest integer every JSON client reads exactly, for up to 8,191 cold sources.
- `items.text` is empty and `items.extra` NULL. `content_hash` is made from the text as for any item, so a second ingest sees a change.
- `item_refs` holds the places of a text: an item that arrives again with the same text and another `ref`, such as the same mail in a second file, gains a row, at most 8. An item whose text changed loses the places of the old one.
- The keyword index is written in the transaction that stores the item, from the text of the record. The index and embed stages do not run on a cold file.
- New rules, a tokenizer version or an `annotator` that differs from the stored one, or `--reannotate`, make the next ingest read the source from the start. The items stay searchable by the old categories until they arrive again; with a new tokenizer version the index starts empty.

## Reading texts

The contract is in [PROTOCOL.md](../../crates/msgarc-protocol/PROTOCOL.md), "Reading a text again": a `ref` in each `item`, and the op `read`, which takes refs one per line and answers each with a text or an error. `msgarc-plugin-pst` and, with `read = true`, `msgarc-plugin-jsonl` answer it.

- One process serves one query. Its start is the larger part of the cost on Windows, about 35 ms; a text then takes a fraction of a millisecond.
- The `ref` of `msgarc-plugin-pst` names the file by its key ([PST](plugins.md#pst)), so it stays valid when the file is moved or renamed within `paths`. A file that changed has another key: it is read again, and the refs into its old state are `unavailable`, as those into a file that is away.
- Where a mail is in several files of the group, its copies with the same text are all kept, and another one answers while a file is away.
- The items of a file that the user took out of the group for good leave the index when the index file is deleted and built again.

### Attachments of a PST group

- The bytes of an attachment stay in the PST file; `msgarc attachment get` reads them from there and no copy is kept ([PST](plugins.md#pst)).
- This holds for a PST source that is not cold as well. Mail stored before gets its refs with an ingest with `--full`.
- As for every source, the MCP tools name attachments and return no content, and the keyword index holds the names, not the content.

## Queries

1. The ids, or `source`, of a request tell which file answers it. A `search` that names cold and other sources together is a tool error, since their rankings do not compare.
2. The conditions, scopes and the keyword search run on the cold file as on `archive.db`.
3. Terms that need a check against the text ([Query translation](indexing.md#query-translation), rules 3 and 5) are checked on texts read in batches of 100, best candidates first, until `limit` hits hold, and for at most 1,000 texts per call.
4. The texts of the lines of the answer are read in one batch.

- `matches` is exact when no term needs the check, and otherwise `at_least` the number of items that passed it.
- A line without its text has `text: ""` and `text_unavailable: true`. An item whose check cannot be made is left out, and the answer says how many were.
- A search that names no cold source carries `cold`, a list of the cold sources that the scope sees and that hold candidates, each with `up_to`, the number of candidates before the check. It starts no plugin.
- `sources` marks a cold source with `cold: true`.

## Limits and security

- `read` starts the pinned executable of the source, as an ingest does, with refs from the index only. No argument of a tool reaches a plugin.
- A `read` that takes longer than 10 seconds is ended, and the texts still missing are `unavailable`.
- A line of the audit log for a call that started a plugin carries `read=<texts>`.
- The plugin takes a `ref` whose file is not among its `paths` as `unavailable` and opens no other file.
- `prune` refuses cold items in the first version: a removal would be forgotten with the index file.

## Steps

| Step | Content | Evidence of completion |
|---|---|---|
| 1 | `ref` and `read` in the protocol, `msgarc-plugin-pst` and `msgarc-plugin-jsonl`; files named by their hash; `recursive`; the attachments of `msgarc-plugin-pst` | A process test reads back every text and every attachment that `fetch` wrote, after the file was renamed, and gets `unavailable` without it |
| 2 | `cold`, the cold file, ingest into it | `archive.db` gains the source, its runs and no item; the cold file holds no text; a second run stores nothing |
| 3 | `search`, `context`, `range`, `sources`, `containers` on cold sources; the `cold` list; audit and limits | The answers for a source ingested hot and cold are equal, scopes included, apart from `matches` and ids |
| 4 | A real archive | Time of a search and size of the index on the owner's PST files, on Windows |
