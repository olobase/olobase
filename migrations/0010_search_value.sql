-- Searchable statement values (strings, external IDs, texts), written with
-- the entity like `term`. `norm` comes from core (language-aware; strings
-- and external IDs without a language).
CREATE TABLE search_value (
  entity_id TEXT NOT NULL REFERENCES entity (id) ON DELETE CASCADE,
  property  TEXT NOT NULL,
  lang      TEXT,
  value     TEXT NOT NULL,
  norm      TEXT NOT NULL
);
CREATE INDEX search_value_entity ON search_value (entity_id);
CREATE INDEX search_value_trgm ON search_value USING gin (norm gin_trgm_ops);

-- One-off jobs the server runs at start (in Rust), then deletes.
CREATE TABLE pending_job (name TEXT PRIMARY KEY);
INSERT INTO pending_job (name) SELECT 'search_value' WHERE EXISTS (SELECT 1 FROM entity);
