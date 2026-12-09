-- Reactions and edit times that the source shows (ADR 0019).

ALTER TABLE items ADD COLUMN edited_ms INTEGER;  -- when the source last edited the item; NULL: not known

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
