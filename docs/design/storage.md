# Storage

## Principles

- `items` is the canonical data. FTS, chunks and vectors are derived data that can be rebuilt from it. Changing the tokenizer, the chunker or the model requires no re-ingest (NFR4).
- The schema is source-neutral. The differences between messengers and email are absorbed by `sources.kind`, the nullable column `title`, and the `extra` JSON (R17, IC4).
- Every timestamp is an integer of UTC epoch milliseconds.

## Schema

The whole schema is verified to create without errors on SQLite 3.53.1.

```sql
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;

CREATE TABLE meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE restrictions (
  id   INTEGER PRIMARY KEY CHECK (id BETWEEN 0 AND 62),  -- bit position in a mask
  name TEXT NOT NULL UNIQUE
);

CREATE TABLE sources (
  id         INTEGER PRIMARY KEY,
  name       TEXT NOT NULL UNIQUE,   -- instance name from config
  kind       TEXT NOT NULL,          -- 'chat' | 'email' | ...
  plugin     TEXT NOT NULL,
  cursor     TEXT,                   -- opaque JSON owned by the plugin
  restriction_mask INTEGER NOT NULL DEFAULT 0,  -- restrictions the plugin declared in describe
  created_at INTEGER NOT NULL,
  annotator  TEXT                    -- the plugin's annotator of the items' categories (schema 5)
);

CREATE TABLE containers (
  id               INTEGER PRIMARY KEY,
  source_id        INTEGER NOT NULL REFERENCES sources(id),
  src_container_id TEXT NOT NULL,
  name             TEXT,
  dirty_from_ms    INTEGER,          -- re-chunk from this ts; NULL = clean
  last_ts_ms       INTEGER,          -- newest item ts seen; orders the container list
  UNIQUE (source_id, src_container_id)
);

CREATE INDEX containers_last ON containers (last_ts_ms);

-- Schema 9 (ADR 0020): what names a container besides its own id.
CREATE TABLE container_keys (
  source_id    INTEGER NOT NULL REFERENCES sources(id),
  key          TEXT NOT NULL,       -- an alias a plugin stated, or the id of a container merged into this one
  container_id INTEGER NOT NULL REFERENCES containers(id),
  PRIMARY KEY (source_id, key)
) WITHOUT ROWID;
CREATE INDEX container_keys_container ON container_keys (container_id);

-- Schema 10 (ADR 0021): where the plugin of a cold source reads the text of an item. Empty in archive.db.
--   sources.cold_no INTEGER: the number of the source's index file; NULL for a source that is not cold
CREATE TABLE item_refs (
  id        INTEGER PRIMARY KEY,      -- a higher one was stated later
  item_id   INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
  ref       TEXT NOT NULL,            -- opaque, owned by the plugin
  text_hash BLOB NOT NULL,            -- of the text that was there
  UNIQUE (item_id, ref)
);

CREATE TABLE items (
  id           INTEGER PRIMARY KEY,
  source_id    INTEGER NOT NULL REFERENCES sources(id),
  container_id INTEGER NOT NULL REFERENCES containers(id),
  src_item_id  TEXT NOT NULL,
  sender_id    TEXT,
  sender_name  TEXT,
  ts_ms        INTEGER NOT NULL,     -- UTC epoch ms
  seq          INTEGER,              -- order within one ts; NULL when the source has none
  title        TEXT,                 -- email subject; NULL for chat
  text         TEXT NOT NULL,
  reply_to     TEXT,                 -- src_item_id of the parent
  extra        TEXT,                 -- JSON, plugin-specific
  content_hash BLOB NOT NULL,
  deleted_at   INTEGER,
  ingested_at  INTEGER NOT NULL,
  fts_version  INTEGER,              -- NULL = not indexed
  restriction_mask   INTEGER NOT NULL DEFAULT 0,  -- restrictions on this item only
  folder       TEXT,                 -- mail folder, such as 'Sent'; NULL for chat (schema 2)
  category      TEXT,                -- 'noise' | 'auto'; NULL = a message between people (schema 5)
  category_name TEXT,                -- the plugin's name within the class, such as 'gerrit'
  edited_ms    INTEGER,              -- when the source last edited the item; NULL: not known (schema 8)
  UNIQUE (source_id, src_item_id)
);
CREATE INDEX items_container_ts ON items (container_id, ts_ms, seq, id);
CREATE INDEX items_reply ON items (source_id, reply_to) WHERE reply_to IS NOT NULL;
CREATE INDEX items_ts ON items (ts_ms);
CREATE INDEX items_pending_fts ON items (id) WHERE fts_version IS NULL;
CREATE INDEX items_source_id ON items (source_id, id);  -- schema 11: a replay of the stored items reads a source in row order

-- Schema 8 (ADR 0019): the reactions to an item, as the plugin last stated them.
CREATE TABLE item_reactions (
  item_id     INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
  key         TEXT NOT NULL,
  who         TEXT NOT NULL,                -- 'i' || sender_id, else 'n' || sender_name: one per person
  sender_id   TEXT,
  sender_name TEXT,
  ts_ms       INTEGER,                      -- when the source says they reacted; NULL: it does not say
  observed_ms INTEGER NOT NULL,             -- when the host first stored the reaction
  pos         INTEGER NOT NULL,             -- its place in the record that last stated it
  CHECK (sender_id IS NOT NULL OR sender_name IS NOT NULL),
  PRIMARY KEY (item_id, key, who)
) WITHOUT ROWID;

-- Schema 4 (ADR 0009): removal by the user.
--   items.removed_at, items.removed_reason: set when the user removed the item
--   item_attachments.removed_at, item_attachments.removed_reason: set when the user removed the original
CREATE TABLE discards (            -- owned originals that wait for their plugin to delete them
  source_id INTEGER NOT NULL REFERENCES sources(id),
  hash      TEXT NOT NULL,
  PRIMARY KEY (source_id, hash)
) WITHOUT ROWID;

-- Schema 3 (ADR 0008): the attachments of an item, in the order the plugin sent them.
CREATE TABLE item_attachments (
  item_id    INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
  pos        INTEGER NOT NULL,
  name       TEXT NOT NULL,
  mime       TEXT,
  size       INTEGER,                      -- bytes of the original
  inline     INTEGER NOT NULL DEFAULT 0,   -- 1: shown inside the body
  content_id TEXT,
  stored     TEXT CHECK (stored IN ('owned', 'referenced')),  -- NULL: no original is kept
  ref        TEXT,                         -- opaque, owned by the plugin
  hash       TEXT,                         -- BLAKE3 of the original, hex
  CHECK (stored IS NULL OR ref IS NOT NULL),
  CHECK (stored IS NOT 'owned' OR hash IS NOT NULL),
  PRIMARY KEY (item_id, pos)
) WITHOUT ROWID;
CREATE INDEX item_attachments_hash ON item_attachments (hash) WHERE hash IS NOT NULL;

-- Schema 2 (ADR 0007): the recipients of a mail, in the order the plugin sent them.
CREATE TABLE item_recipients (
  item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
  pos     INTEGER NOT NULL,
  role    TEXT NOT NULL CHECK (role IN ('to', 'cc')),
  name    TEXT,
  address TEXT,
  CHECK (name IS NOT NULL OR address IS NOT NULL),
  PRIMARY KEY (item_id, pos)
) WITHOUT ROWID;

CREATE VIRTUAL TABLE items_fts USING fts5 (
  title,
  body,
  content = '',
  contentless_delete = 1,
  tokenize = "ascii",                    -- the host tokenizes; see indexing.md
  prefix = '1'
);

CREATE TABLE chunks (
  id              INTEGER PRIMARY KEY,
  container_id    INTEGER NOT NULL REFERENCES containers(id),
  ts_start        INTEGER NOT NULL,
  ts_end          INTEGER NOT NULL,
  part_no         INTEGER NOT NULL DEFAULT 0,
  text_hash       BLOB NOT NULL,
  chunker_version INTEGER NOT NULL
);
CREATE INDEX chunks_container_ts ON chunks (container_id, ts_start);
CREATE INDEX chunks_text_hash ON chunks (text_hash);

CREATE TABLE chunk_items (
  chunk_id INTEGER NOT NULL REFERENCES chunks(id) ON DELETE CASCADE,
  item_id  INTEGER NOT NULL REFERENCES items(id),
  PRIMARY KEY (chunk_id, item_id)
) WITHOUT ROWID;
CREATE INDEX chunk_items_item ON chunk_items (item_id);

CREATE TABLE vecs (
  text_hash BLOB NOT NULL,
  model_id  TEXT NOT NULL,
  dim       INTEGER NOT NULL,
  vec       BLOB NOT NULL,           -- f32 LE, L2-normalized
  PRIMARY KEY (text_hash, model_id)
) WITHOUT ROWID;

CREATE TABLE job_runs (
  id          INTEGER PRIMARY KEY,
  stage       TEXT NOT NULL,         -- 'ingest' | 'index' | 'embed'
  source_id   INTEGER REFERENCES sources(id),
  trigger     TEXT NOT NULL,         -- 'schedule' | 'catchup' | 'cli'
  started_at  INTEGER NOT NULL,
  finished_at INTEGER,
  status      TEXT NOT NULL,         -- 'running' | 'ok' | 'failed' | 'cancelled'
  items_in    INTEGER,
  error       TEXT,
  warnings    INTEGER NOT NULL DEFAULT 0  -- `log` records of level 'warn' that the plugin of the run wrote
);
CREATE INDEX job_runs_last ON job_runs (stage, source_id);  -- schema 12: `status` reads the latest run of each stage and source

CREATE TABLE schedule_state (
  entry           TEXT PRIMARY KEY,
  done_due_at     INTEGER,           -- latest scheduled instant that completed ok
  last_attempt_at INTEGER
) WITHOUT ROWID;

CREATE VIEW v_items AS
SELECT i.id,
       s.name AS source,
       s.kind,
       c.name AS container,
       i.sender_name AS sender,
       datetime(i.ts_ms / 1000, 'unixepoch', 'localtime') AS ts_local,
       i.title,
       i.text
FROM items i
JOIN sources s ON s.id = i.source_id
JOIN containers c ON c.id = i.container_id
WHERE i.deleted_at IS NULL;
```

## Column notes

- `sources.cold_no`: a cold source has its items in `cold/<cold_no>.db` below the data folder, a file with this same schema, and none in `archive.db` ([Cold archive](cold-archive.md)).
- `sources.cursor`: opaque JSON given by the plugin. The host does not interpret it.
- `items.category` and `items.category_name`: what the item is ([Categories](plugins.md#categories)). Both are NULL or both are set. `v_items.category` shows them as `class/name`. They are not part of `content_hash`: an item that arrives again with the same content and another category keeps its index row, and its container is chunked again.
- `sources.annotator`: the `annotator` that the plugin's `describe` answered when the categories of the source's items were last stated in full. When `describe` answers another one, the host replays the stored items.
- `sources.plugin`, `sources.kind`: the name and kind that `describe` answered when the source was first created. If either differs in a later run, the host refuses the ingest.
- `restrictions` and `restriction_mask`: each restriction name gets one bit position. `sources.restriction_mask` holds the restrictions the plugin declared for the whole source in `describe`. `items.restriction_mask` holds the restrictions attached to that item only. The `[[source]] restrictions` of the configuration are not stored in the DB; the daemon reads them from the configuration. A source that is not in the configuration is therefore seen only where every restriction is allowed: by the CLI and by a scope with `clearances = ["*"]`. The effective restrictions of an item are the union of these three. Chunks store no restrictions. Up to 63 restrictions can exist.
- `containers.dirty_from_ms`: marks that the chunks from this timestamp onward must be rebuilt.
- `container_keys`: a key names one container of its source, and no key is the `src_container_id` of a container of that source. An item is stored in the container that its `container.id` or one of its aliases names, by either column. Where they name several, the one with the lowest row id takes the items and the keys of the others and their `src_container_id` as a key, the chunks of the others are deleted, `dirty_from_ms` of the one that stays marks it for chunking as a whole, and the rows of the others go. The row id of a container that went names nothing afterwards: `meta` holds under `last_container_id` the highest row id given to a container, and a new container gets the next id above it and above every stored one, in the transaction that stores it. In an archive that an earlier build wrote, which lacks the key, a new container may still get the id of a container that went where that id was above every stored one.
- `containers.last_ts_ms`: the latest item timestamp seen in that container. When storing an item, the host only ever raises this value. The `containers` tool uses it to build a list ordered by recent activity.
- `items.content_hash`: blake3 over the title (empty when there is none), one zero byte, and the text, followed by the recipients and the folder when the item has any. An item without them keeps the hash it had before schema 2, and a mail that gains them on an ingest with `--full` is rewritten. It detects content changes on re-ingest. An item whose hash is unchanged keeps every stored field, including sender and time.
- `item_attachments`: one row per attachment. Before schema 3 the list was a JSON column of `items`; the migration turns it into rows, and drops a list that is not a JSON array and an element that is not an object, so that a damaged column cannot keep the archive from opening. The rows are not part of `content_hash`: an item that arrives again with the same text and another attachment list gets the new rows and is not chunked again. It is indexed again when the names of its attachments changed, since the index holds them ([What is indexed](indexing.md#what-is-indexed)). `ref` means something to the plugin of the source only.
- `items.removed_at`: set when the user removed the item. The row then holds an empty `text`, no title, sender, folder, `extra` or `reply_to`, an empty `content_hash`, and `deleted_at`; its recipients, attachments, reactions and `edited_ms` are gone. What stays, `src_item_id`, the container and `ts_ms`, recognizes the item when its source sends it again, and it is then not stored. A `deleted_at` without `removed_at` is a deletion at the source, which a later `item` record undoes. Such a row keeps its text and attachments, so `msgarc prune` and `msgarc usage` select it by the same conditions as any other item; the queries and `msgarc attachment` leave it out.
- `item_attachments.removed_at`: set when the user removed the original. `stored` and `ref` are then NULL and `hash` stays, so that the same file is recognized when the item arrives again; it stays removed.
- `discards`: an owned original goes here in the transaction that removes its last attachment in the source, and leaves when the plugin answered `discard`. An attachment of an item deleted at the source still counts as one that needs the original. A known limit: an ingest that replaces the attachment list of an item puts nothing here, so an owned original that no attachment of the source names afterwards stays with its plugin. `msgarc usage` does not count it, and a removal of the item does not reach it, since the item no longer names it.
- `item_reactions` and `items.edited_ms` (R52): what the source shows of the reactions to an item and of its last edit. Neither is part of `content_hash`, the index or a chunk. A record with `reactions` replaces the rows of its item: a row stated again keeps its `observed_ms`, which is when the run that first stored it ran, so `observed_ms` bounds from above when the reaction was made. `pos` is the place of the reaction in the record that last stated it; a line orders reactions by `coalesce(ts_ms, observed_ms)` and then `pos`. A record with `edited_ts` replaces `edited_ms`. A removed item has neither.
- `items.seq`: the order within one timestamp. The order within a container is always determined by `(ts_ms, seq, id)`. This avoids relying on insertion order for sources that give only minute-resolution timestamps.
- `items.reply_to`: the `src_item_id` of the parent item. If the parent is not in the archive, the link is left broken. Child lookups use the `items_reply` index.
- `items.fts_version`: NULL means not indexed. A value different from the current tokenizer version means the item is due for re-indexing.
- `items_fts`: contentless, so it does not store the body. Its rowid is `items.id`. Its `body` column indexes the text and the attachment names of the item ([What is indexed](indexing.md#what-is-indexed)).
- `job_runs.warnings`: how many `log` records of level `warn` the plugin of an ingest run wrote, also in a part of the run that the host discarded. A run that failed or was cancelled keeps the count it had reached. Only the count is stored: the text may quote a message, and it stays in the log file of the source ([Host processing rules](plugins.md#host-processing-rules)). The value is 0 for the index and embed stages, for a run whose plugin could not be started, and for every run recorded before schema 7.
- `vecs` is keyed by `text_hash` rather than `chunk_id` because chunks with identical content reuse their vector even after re-chunking.

## Connections and concurrency

- Connections are opened with `journal_mode=WAL`, `synchronous=NORMAL`, `busy_timeout=5000`, `foreign_keys=ON`.
- `trusted_schema=OFF` and defensive mode are turned on. Read connections also get `query_only=ON`.
- The daemon holds one write connection (dedicated to the job runner) and a pool of four read-only connections with `query_only=ON` (for the query operations). A read connection refuses a schema version other than the one the build knows; the write connection migrates first. A pooled read connection is used again only while the file at its path is the one it opened (the device and inode on Linux, the volume and file index on Win11); otherwise it is closed and another is opened, so that an index file deleted or built again is not read in its old state. rusqlite is a synchronous API, so calls are wrapped in `spawn_blocking` under tokio.
- If the DB is on a network path, only one connection is kept and it is opened with `locking_mode=EXCLUSIVE`. The reason and the cost are in [Paths](overview.md#paths-r25).
- Writes are one transaction per batch. The index and embed stages check for cancellation between batches; ingest checks between records and while the plugin is silent, so the loss on a forced termination is the one batch that was in progress (R10).

## Migrations

- The schema version is managed with `PRAGMA user_version`, and migrations are applied in order when the daemon starts. The version is 12.
- The index files of cold sources ([Cold archive](cold-archive.md#storage)) are migrated when the daemon starts, right after `archive.db`, and by each ingest of their source. A file that fails is named in `daemon.log` and left as it is; the queries that read it fail with an error that names it. A missing file is not created: the next ingest of its source builds it.
- Derived index versions are kept in `meta`: `tokenizer_version`, and `chunk_fingerprint`, which holds the chunker version with the chunk settings. If one differs from what the code and the configuration give, only that index is rebuilt.

## Querying with the sqlite3 CLI (R9, IC1)

- SQLite 3.43 or later is required (`contentless_delete`). A lower CLI version cannot open `items_fts`; the other tables and `v_items` open (measured with 3.40.1, [Phase 0](phase0-results.md)).
- The view `v_items` is provided for human reading: `id`, `source`, `kind`, `container`, `sender`, `ts_local`, `title`, `text` and `category` of every item that is not deleted. Its `id` is the `item_id` of the tools.
- Open the DB, `<data folder>/archive.db`, with `-readonly`. Editing `items` directly makes it diverge from the derived indexes. A read works while the daemon runs, except where the DB is on a network path, which the daemon locks for itself ([Connections and concurrency](#connections-and-concurrency)).
- With `-json`, `sqlite3` prints the rows as a JSON array, for a script.
- A direct read applies no scope: it sees every item, as the CLI does ([Scopes](mcp.md#scopes-and-restrictions-r26)).
- `msgarc compact` fails while another program reads the DB.
- The tools count the items a search selects and read a long text 4,000 characters per call. Counts by group, a whole text in one read and the fields that no tool returns, such as the header block a mail plugin keeps in `extra`, are read here.

```sql
-- recent items in one container
SELECT ts_local, sender, text FROM v_items
WHERE container = '가족방' ORDER BY ts_local DESC LIMIT 20;

-- keyword search by hand: 2-syllable words work as is,
-- longer words must be written as overlapping bigrams
-- (and can also match two adjacent words that share the middle syllable)
SELECT i.ts_local, i.sender, i.text
FROM items_fts f JOIN v_items i ON i.id = f.rowid
WHERE items_fts MATCH '"주간 간회 회의"';

-- items per sender, most first
SELECT sender, count(*) AS items FROM v_items
GROUP BY sender ORDER BY items DESC LIMIT 20;

-- items per month of one source
SELECT strftime('%Y-%m', ts_local) AS month, count(*) AS items FROM v_items
WHERE source = 'chat-main' GROUP BY month ORDER BY month;

-- the whole text of one item, by the item_id of a line
SELECT text FROM v_items WHERE id = 48213;

-- how many texts are longer than a line of an answer shows, and the longest;
-- length counts characters as the tools do
SELECT count(*) AS items, max(length(text)) AS longest FROM v_items
WHERE length(text) > 4000;

-- the item a citation names by source and source_item_id
SELECT i.id FROM items i JOIN sources s ON s.id = i.source_id
WHERE s.name = 'work-mail' AND i.src_item_id = 't1@example.com'
  AND i.deleted_at IS NULL;

-- the headers of a mail, as its plugin stored them
SELECT json_extract(extra, '$.headers') FROM items WHERE id = 48213;
```
