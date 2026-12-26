-- Language models that help write SPARQL queries, set up by an admin.
CREATE TABLE ai_model (
  id         uuid PRIMARY KEY,
  name       text NOT NULL UNIQUE,
  -- Which API the address speaks: Anthropic Messages, or OpenAI-compatible
  -- chat completions (OpenAI, Gemini, Mistral, OpenRouter, Ollama, vLLM …).
  api        text NOT NULL CHECK (api IN ('anthropic', 'openai')),
  base_url   text NOT NULL,
  model      text NOT NULL,
  -- AES-256-GCM, key from the configuration; NULL: none (local models).
  api_key    bytea,
  -- The last characters of the key, to recognize it.
  key_hint   text,
  enabled    boolean NOT NULL DEFAULT true,
  is_default boolean NOT NULL DEFAULT false,
  created_at timestamptz NOT NULL DEFAULT now(),
  updated_at timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX ai_model_default ON ai_model (is_default) WHERE is_default;
