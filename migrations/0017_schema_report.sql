-- Which properties an item has statements of: finds the types that are
-- subtypes of others without reading every item.
CREATE INDEX entity_item_property ON entity
  USING gin (jsonb_path_query_array(doc, '$.statements.keyvalue().key'))
  WHERE kind = 'item' AND NOT deleted;

-- Checks of every item a schema applies to. A schema keeps its last finished
-- check until the next one is done.
CREATE TABLE schema_report (
  id            BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  schema_id     TEXT NOT NULL,
  -- The revision of the schema that was checked.
  schema_rev    BIGINT NOT NULL,
  status        TEXT NOT NULL CHECK (status IN ('running', 'done', 'failed')),
  started_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
  -- A running check moves this on; if it stands still, the server stopped.
  updated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
  finished_at   TIMESTAMPTZ,
  -- Items to look at (some may turn out not to have the type).
  total         BIGINT NOT NULL,
  seen          BIGINT NOT NULL DEFAULT 0,
  -- Items the schema applies to, and those with a finding.
  checked       BIGINT NOT NULL DEFAULT 0,
  with_findings BIGINT NOT NULL DEFAULT 0
);
CREATE INDEX schema_report_schema ON schema_report (schema_id, id);

-- What is wrong, once per kind of problem and place in the schema.
CREATE TABLE schema_report_finding (
  id        BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
  report    BIGINT NOT NULL REFERENCES schema_report (id) ON DELETE CASCADE,
  code      TEXT NOT NULL,
  property  TEXT,
  -- Set when it is about a qualifier of `property`.
  qualifier TEXT,
  -- Set for a missing label.
  lang      TEXT,
  items     BIGINT NOT NULL
);
CREATE INDEX schema_report_finding_report ON schema_report_finding (report, id);

-- The items of a finding (not all, if there are very many).
CREATE TABLE schema_report_item (
  finding BIGINT NOT NULL REFERENCES schema_report_finding (id) ON DELETE CASCADE,
  -- Number of the item: 12 for E12.
  item    BIGINT NOT NULL,
  -- For an external ID that other items have too: the ID, and some of them.
  value   TEXT,
  same_as TEXT[],
  PRIMARY KEY (finding, item)
);
