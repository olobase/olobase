-- Admins set up providers, not single models: everyone chooses among the
-- models that the provider offers for their own API key.
ALTER TABLE ai_model RENAME TO ai_provider;
ALTER INDEX ai_model_pkey RENAME TO ai_provider_pkey;
ALTER INDEX ai_model_name_key RENAME TO ai_provider_name_key;
ALTER INDEX ai_model_default RENAME TO ai_provider_default;

-- `model` is the default one. The models people may choose; NULL: all.
ALTER TABLE ai_provider ADD COLUMN models text[];
-- A server of one's own was set up with one model in mind.
UPDATE ai_provider SET models = ARRAY[model] WHERE NOT needs_key;
