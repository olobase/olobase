-- Olobase şeması (docs/ARCHITECTURE.md §7).
-- Doğruluk kaynağı `entity.doc` (JSONB); diğer tablolar her yazmada aynı
-- transaction içinde belgeden yeniden üretilir.

CREATE EXTENSION IF NOT EXISTS pg_trgm;

CREATE SEQUENCE item_id_seq;
CREATE SEQUENCE property_id_seq;

-- Entity'nin güncel hali.
CREATE TABLE entity (
  id         TEXT PRIMARY KEY,                 -- 'E42', 'P1'
  kind       TEXT NOT NULL CHECK (kind IN ('item', 'property')),
  datatype   TEXT,                             -- yalnızca property
  rev        BIGINT NOT NULL CHECK (rev > 0),
  doc        JSONB NOT NULL,                   -- EntityDoc (id ve rev hariç)
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  CHECK ((kind = 'property') = (datatype IS NOT NULL))
);

-- Her yazma bir revizyon üretir (kural 3).
CREATE TABLE revision (
  entity_id   TEXT NOT NULL REFERENCES entity (id),
  rev         BIGINT NOT NULL,
  doc         JSONB NOT NULL,                  -- o revizyondaki tam belge
  author      TEXT NOT NULL,                   -- opak actor ('static:ayse', 'oidc:…'); kullanıcı tablosu yok
  author_name TEXT,                            -- yazma anındaki görünen ad
  comment     TEXT,
  created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (entity_id, rev)
);
CREATE INDEX revision_author ON revision (author, created_at DESC);

-- Etiket / açıklama / alias araması ve benzersizlik.
CREATE TABLE term (
  entity_id   TEXT NOT NULL REFERENCES entity (id) ON DELETE CASCADE,
  entity_kind TEXT NOT NULL,                   -- 'item' | 'property'
  lang        TEXT NOT NULL,                   -- BCP 47
  kind        TEXT NOT NULL CHECK (kind IN ('label', 'description', 'alias')),
  value       TEXT NOT NULL,                   -- özgün yazım
  norm        TEXT NOT NULL                    -- core::lang::normalize (NFC + dile duyarlı küçük harf)
);
CREATE INDEX term_entity ON term (entity_id);
CREATE INDEX term_search ON term (lang, norm text_pattern_ops);
CREATE INDEX term_trgm ON term USING gin (norm gin_trgm_ops);
CREATE UNIQUE INDEX term_property_label_unique
  ON term (lang, norm) WHERE kind = 'label' AND entity_kind = 'property';

-- Entity → entity bağlantıları; yabancı anahtar hedefin varlığını garanti eder.
CREATE TABLE entity_link (
  from_id TEXT NOT NULL REFERENCES entity (id) ON DELETE CASCADE,
  to_id   TEXT NOT NULL REFERENCES entity (id),
  PRIMARY KEY (from_id, to_id)
);
CREATE INDEX entity_link_to ON entity_link (to_id);

-- ExternalId değerleri ("Q42 bizde hangi entity?").
CREATE TABLE external_id (
  entity_id TEXT NOT NULL REFERENCES entity (id) ON DELETE CASCADE,
  property  TEXT NOT NULL REFERENCES entity (id),
  value     TEXT NOT NULL,
  PRIMARY KEY (entity_id, property, value)
);
CREATE INDEX external_id_lookup ON external_id (property, value);

-- Outbox (kural 2).
CREATE TABLE change_log (
  seq        BIGSERIAL PRIMARY KEY,
  entity_id  TEXT NOT NULL,
  rev        BIGINT NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Her türetilmiş deponun son işlediği seq (kural 7).
CREATE TABLE sync_state (
  consumer TEXT PRIMARY KEY,                   -- 'qlever', 'sub:<ad>', …
  last_seq BIGINT NOT NULL
);
