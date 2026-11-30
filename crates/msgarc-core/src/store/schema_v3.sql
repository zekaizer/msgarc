-- Attachments as rows, with who keeps each original (ADR 0008).

CREATE TABLE item_attachments (
  item_id    INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
  pos        INTEGER NOT NULL,             -- order within the item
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

INSERT INTO item_attachments (item_id, pos, name, mime, size)
SELECT i.id, j.key, coalesce(json_extract(j.value, '$.name'), ''), json_extract(j.value, '$.mime'),
       json_extract(j.value, '$.size')
FROM items i, json_each(i.attachments) j
WHERE json_valid(i.attachments);

ALTER TABLE items DROP COLUMN attachments;
