-- Cold sources (ADR 0021). In `archive.db`, `sources.cold_no` names the file of the source's index.
-- In that file, `item_refs` holds where the plugin reads the text of each item.

ALTER TABLE sources ADD COLUMN cold_no INTEGER;
CREATE UNIQUE INDEX sources_cold_no ON sources (cold_no) WHERE cold_no IS NOT NULL;

CREATE TABLE item_refs (
  id        INTEGER PRIMARY KEY,      -- a higher one was stated later
  item_id   INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
  ref       TEXT NOT NULL,            -- opaque, owned by the plugin
  text_hash BLOB NOT NULL,            -- of the text that was there
  UNIQUE (item_id, ref)
);
