-- What names a container besides its own id (ADR 0020).

CREATE TABLE container_keys (
  source_id    INTEGER NOT NULL REFERENCES sources(id),
  key          TEXT NOT NULL,       -- an alias a plugin stated, or the id of a container merged into this one
  container_id INTEGER NOT NULL REFERENCES containers(id),
  PRIMARY KEY (source_id, key)
) WITHOUT ROWID;
CREATE INDEX container_keys_container ON container_keys (container_id);
