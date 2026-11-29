-- Mail recipients and folders as item fields (ADR 0007).

ALTER TABLE items ADD COLUMN folder TEXT;  -- mail folder, such as 'Sent'; NULL for chat

CREATE TABLE item_recipients (
  item_id INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
  pos     INTEGER NOT NULL,                -- order within the item
  role    TEXT NOT NULL CHECK (role IN ('to', 'cc')),
  name    TEXT,
  address TEXT,
  CHECK (name IS NOT NULL OR address IS NOT NULL),
  PRIMARY KEY (item_id, pos)
) WITHOUT ROWID;
