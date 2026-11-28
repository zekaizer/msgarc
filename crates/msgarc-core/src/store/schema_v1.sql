
CREATE TABLE meta (
  key   TEXT PRIMARY KEY,
  value TEXT NOT NULL
) WITHOUT ROWID;

CREATE TABLE labels (
  id   INTEGER PRIMARY KEY CHECK (id BETWEEN 0 AND 62),  -- bit position in a mask
  name TEXT NOT NULL UNIQUE
);

CREATE TABLE sources (
  id         INTEGER PRIMARY KEY,
  name       TEXT NOT NULL UNIQUE,   -- instance name from config
  kind       TEXT NOT NULL,          -- 'chat' | 'email' | ...
  plugin     TEXT NOT NULL,
  cursor     TEXT,                   -- opaque JSON owned by the plugin
  label_mask INTEGER NOT NULL DEFAULT 0,  -- labels the plugin declared in describe
  created_at INTEGER NOT NULL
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
  attachments  TEXT,                 -- JSON [{name,mime,size}]
  extra        TEXT,                 -- JSON, plugin-specific
  content_hash BLOB NOT NULL,
  deleted_at   INTEGER,
  ingested_at  INTEGER NOT NULL,
  fts_version  INTEGER,              -- NULL = not indexed
  label_mask   INTEGER NOT NULL DEFAULT 0,  -- labels on this item only
  UNIQUE (source_id, src_item_id)
);
CREATE INDEX items_container_ts ON items (container_id, ts_ms, seq, id);
CREATE INDEX items_reply ON items (source_id, reply_to) WHERE reply_to IS NOT NULL;
CREATE INDEX items_ts ON items (ts_ms);
CREATE INDEX items_pending_fts ON items (id) WHERE fts_version IS NULL;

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
  error       TEXT
);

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
