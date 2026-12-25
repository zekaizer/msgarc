-- The items of one source in the order of their row ids, which a replay of the stored items reads
-- page by page.

CREATE INDEX items_source_id ON items (source_id, id);
