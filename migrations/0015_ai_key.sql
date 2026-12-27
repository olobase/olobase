-- API keys of language models belong to the people who use them: everyone
-- brings their own. Admins only choose provider and model.

-- Whether using the model takes a key (local models: no).
ALTER TABLE ai_model ADD COLUMN needs_key boolean NOT NULL DEFAULT true;
UPDATE ai_model SET needs_key = api_key IS NOT NULL;
-- The shared keys are gone for good; nobody else's requests may use them.
ALTER TABLE ai_model DROP COLUMN api_key, DROP COLUMN key_hint;

-- Per address, not per model: one key serves all models of a provider, and a
-- model that gets another address does not take the key along.
CREATE TABLE ai_key (
  -- The user, as in `revision.author`.
  actor      text NOT NULL,
  base_url   text NOT NULL,
  -- AES-256-GCM, key from the configuration, bound to actor and address.
  api_key    bytea NOT NULL,
  -- The last characters of the key, to recognize it.
  key_hint   text,
  updated_at timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (actor, base_url)
);
