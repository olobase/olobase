-- API keys for scripts, importers and bots, managed by the built-in admin.
-- Only a SHA-256 digest of each key is kept; the key is shown once.
CREATE TABLE api_token (
    id           uuid PRIMARY KEY,
    -- Shown in revisions as the author `token:<name>`.
    name         text NOT NULL UNIQUE,
    digest       bytea NOT NULL UNIQUE,
    -- The first characters of the key, to recognise it in the list.
    prefix       text NOT NULL,
    expires_at   timestamptz,
    last_used_at timestamptz,
    created_at   timestamptz NOT NULL DEFAULT now()
);
