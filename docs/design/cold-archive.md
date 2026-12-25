# Cold archive

The decision is [ADR 0021](../adr/0021-cold-sources-keep-an-index-and-read-texts-from-the-source.md).

A cold source is searched through an index of its own and read from its files. The first is `msgarc-plugin-pst`. A source without `cold = true` works as before in every respect.

## Configuration

| Key | Where | Default | Meaning |
|---|---|---|---|
| `cold` | `[[source]]` | `false` | The source is cold. Needs a plugin with the capability `read`; the ingest says so otherwise |
| `recursive` | `[source.config]` of `msgarc-plugin-pst` | `false` | A folder in `paths` is read with its subfolders |

- A group of PST files is one cold source: one name to search by, one set of restrictions, one index file. Files that different scopes may see belong in different groups.
- The files are meant not to change. Any write to a PST file can give it another key ([PST](plugins.md#pst)), and Outlook writes to a file it has open: the next ingest then reads the file from the start, and until then its texts are unavailable. The read-only attribute prevents that. The plugin reads such a file as any other, and the attribute is not part of the key. Outlook does not open a read-only PST file ([Microsoft KB 178756](https://jeffpar.github.io/kbarchive/kb/178/Q178756)), so the file is closed in Outlook first, and looked into through a copy outside `paths`; a copy inside is a file of its own once it changed.
- A source that has items in `archive.db` cannot become cold, and a cold source cannot become hot: the ingest fails and says to use another name.
- To drop a cold source, remove its block, stop the daemon and delete its index file. `archive.db` keeps the row of the source and its runs. An index file that is deleted while its source stays configured is built again by the next ingest, under the next number: the ids of the deleted file name no item or container of the new one. Queries stop reading the deleted file at once, also while the daemon runs, and read the new one once it is built. On Windows an index file cannot be deleted while the daemon runs, because its connections hold the file open: stop the daemon first. The ingest that builds a file first removes `-wal` and `-shm` files left at its name, which SQLite would otherwise open by their names for the new file.

## Storage

- `<data folder>/cold/<n>.db` has the schema of `archive.db`. `sources.cold_no` in `archive.db` holds `n`, from 1, never used again. The file holds its `n` in `meta` under `cold_no`; a file at `cold/<n>.db` that holds another number, such as one restored from another backup, is refused: the ingest of the source and the migration at the start of the daemon fail with an error that names the file, and write nothing of the source into it. The ingest also refuses a file that holds another source, such as the file of the same number from an older backup of the archive. A tool call that the source answers fails, as do `msgarc attachment find`, `get` and `check` and `msgarc usage` on the source, and `daemon.log` names the file; the `cold` of a search and `sources` leave the file out. Deleting it lets the next ingest build it again. The source's cursor is in the cold file, in one transaction with its items; its `job_runs` rows are in `archive.db`.
- Row ids of items and containers start at `n * 2^40`. Ids stay below 2^53, the largest integer every JSON client reads exactly, for up to 8,191 cold sources.
- `items.text` is empty and `items.extra` NULL. `content_hash` is made from the text as for any item, so a second ingest sees a change.
- `item_refs` holds the places of a text: an item that arrives again with the same text and another `ref`, such as the same mail in a second file, gains a row, at most 8. An item whose text changed loses the places of the old one.
- The keyword index is written in the transaction that stores the item, from the text of the record. A `delete` record removes the index row and the `item_refs` rows of the item in the transaction that marks it deleted, and its tombstone stays ([Deletes (D2)](plugins.md#host-processing-rules)); the item arrives again with the places of its record. The index and embed stages do not run on a cold file.
- New rules, a tokenizer version or an `annotator` that differs from the stored one, or `--reannotate`, make the next ingest read the source from the start. The items stay searchable by the old categories until they arrive again; with a new tokenizer version the index starts empty.

## Reading texts

The contract is in [PROTOCOL.md](../../crates/msgarc-protocol/PROTOCOL.md), "Reading a text again": a `ref` in each `item`, and the op `read`, which takes refs one per line and answers each with a text or an error. `msgarc-plugin-pst` and, with `read = true`, `msgarc-plugin-jsonl` answer it.

- One process serves one query. Its start is the larger part of the cost on Windows, about 35 ms; a text then takes a fraction of a millisecond.
- Each answer names the `ref` it answers ([ADR 0022](../adr/0022-answers-to-read-carry-the-ref-they-answer.md)). An answer for another `ref`, such as a second line that a plugin wrote for one `ref`, ends the process: that text and the rest of the query's texts are unavailable, so that no text is shown as another item's. An answer without a `ref` is taken for the `ref` written last.
- The `ref` of `msgarc-plugin-pst` names the file by its key ([PST](plugins.md#pst)), so it stays valid when the file is moved or renamed within `paths`. A file that changed has another key: it is read again, and the refs into its old state are `unavailable`, as those into a file that is away.
- Where a mail is in several files of the group, its copies with the same text are all kept, and another one answers while a file is away.
- The items of a file that the user took out of the group for good leave the index when the index file is deleted and built again.

### Attachments of a PST group

- The bytes of an attachment stay in the PST file; `msgarc attachment get` reads them from there and no copy is kept ([PST](plugins.md#pst)).
- This holds for a PST source that is not cold as well. Mail stored before gets its refs with an ingest with `--full`.
- As for every source, the MCP tools name attachments and return no content, and the keyword index holds the names, not the content.

## Queries

1. The ids, or `source`, of a request tell which file answers it. A `search` that names a cold source together with another source is a tool error, since their rankings do not compare.
2. The conditions, scopes and the keyword search run on the index file as on `archive.db`, and the answer is the one the same items would give there, ids and the points below apart.
3. A term that needs a check against the text ([Query translation](indexing.md#query-translation), rules 3 and 5) reads the texts of the index's matches, best first or in time order, at most 1,000 in one pass.
4. The texts of the lines of the answer are read last. A text is read once in a call.

- `matches` is `at_least` where a check stopped at its bound, and a page in time order then goes on with `next_cursor`.
- A line whose text cannot be read has `text: ""` and `text_unavailable: true`. In a check such an item counts as a match, since the index took it for one.
- A search that names no source, no container and no cursor carries `cold`, the cold sources that the scope sees and that may hold matches, each with `up_to`, the number of items the index takes for matches, counted up to 10,000. It starts no plugin.
- Such a search resolves a `sender` that no sender of the archive holds against the senders of those cold sources as well ([Senders](search.md#senders)), so a sender whom only a cold source has is no tool error: the archive gives no hit, and `cold` names the source.
- `would_match` of a cold source offers no change that leaves out what names the source: the archive would answer it.
- `sources` marks a cold source with `cold: true`. Its counts come from the index file, and are 0 where the file is missing, cannot be read or is refused. The daemon names a file that cannot be read or is refused in `daemon.log`, once a query, and a missing one not at all.
- `msgarc attachment find`, `get` and `check`, and `msgarc usage`, work on a cold source that a condition names, or whose ids it names. As in any source, `msgarc usage` counts the attachments of an item deleted at the source, which come back when the source sends it again.

Measured on the two public PST files of the ADR, 11,139 mails in one cold source and the same in an ordinary one, through the CLI, with optimization, on Linux: 80 searches took 19 ms in the median from the archive and 24 ms from the cold source, and gave the same hits; where an answer reached its size limit, the cold one held one hit less, for its longer ids. 150 `context` lookups were equal and took 7 ms. The index file holds 30.1 MB of tables, 3.9 % of the PST files, where the archive grew by 64.2 MB; `archive.db` did not grow with the cold source.

## Limits and security

- `read` starts the pinned executable of the source, as an ingest does, with refs from the index only. No argument of a tool reaches a plugin.
- The plugin has 10 seconds for the texts of one query. Then it is ended, and the texts still missing are unavailable. A query on a cold source holds one of the four read connections for as long.
- A plugin that fails says why in its log file, `plugin-<source>.log`.
- A line of the audit log for a call that started a plugin carries `read=<texts>`.
- The plugin takes a `ref` whose file is not among its `paths` as `unavailable` and opens no other file.
- `prune` refuses cold items: the index is built again from the source, which would bring them back.
- A search that covers the cold sources decides `words_in_no_text`, `words_in_sender_names`, `words_in_container_names` and `would_match` from `archive.db` alone ([Procedure](search.md#procedure), step 6). A word that only a cold source's texts hold is listed as in no text, a sender name or a container name of a cold source is not listed, and no change is offered that finds items in a cold source alone; only `cold` points to such a source.
- The index file is no protection of the content: its keyword index holds every pair of syllables of the texts, and titles and names as they are.
