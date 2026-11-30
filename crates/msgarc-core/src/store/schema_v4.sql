-- Removal by the user (ADR 0009).

-- Set when the user removed the item. It never comes back, whatever the source sends.
ALTER TABLE items ADD COLUMN removed_at INTEGER;
ALTER TABLE items ADD COLUMN removed_reason TEXT;

-- Set when the user removed the original of the attachment; `stored` and `ref` are then NULL.
ALTER TABLE item_attachments ADD COLUMN removed_at INTEGER;
ALTER TABLE item_attachments ADD COLUMN removed_reason TEXT;

-- Owned originals that no attachment needs any more, until their plugin has deleted them.
CREATE TABLE discards (
  source_id INTEGER NOT NULL REFERENCES sources(id),
  hash      TEXT NOT NULL,
  PRIMARY KEY (source_id, hash)
) WITHOUT ROWID;
