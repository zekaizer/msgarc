-- What an item is (ADR 0010).

-- The class of the item's category, 'noise' or 'auto'. NULL: a message between people.
ALTER TABLE items ADD COLUMN category TEXT;
-- The name the plugin gave within the class, such as 'gerrit'. NULL exactly when category is.
ALTER TABLE items ADD COLUMN category_name TEXT;

-- The `annotator` of the plugin whose rules the categories of the source's items come from.
ALTER TABLE sources ADD COLUMN annotator TEXT;

DROP VIEW v_items;
CREATE VIEW v_items AS
SELECT i.id,
       s.name AS source,
       s.kind,
       c.name AS container,
       i.sender_name AS sender,
       datetime(i.ts_ms / 1000, 'unixepoch', 'localtime') AS ts_local,
       i.title,
       i.text,
       i.category || '/' || i.category_name AS category
FROM items i
JOIN sources s ON s.id = i.source_id
JOIN containers c ON c.id = i.container_id
WHERE i.deleted_at IS NULL;
