-- Şemalar (docs/ARCHITECTURE.md §6 "Şemalar"): `kind = 'schema'`, ID'ler `S1`, `S2`.
ALTER TABLE entity DROP CONSTRAINT entity_kind_check;
ALTER TABLE entity ADD CONSTRAINT entity_kind_check
  CHECK (kind IN ('item', 'property', 'schema'));

CREATE SEQUENCE schema_id_seq;

-- Şema anahtarları: property anahtarlarından ayrı bir ad alanı, aynı kurallar
-- (bir anahtar bir kez verildiyse kalıcı olarak o şemayı gösterir).
CREATE TABLE schema_key (
  key       TEXT PRIMARY KEY,
  schema_id TEXT NOT NULL REFERENCES entity (id)
);
CREATE INDEX schema_key_schema ON schema_key (schema_id);
