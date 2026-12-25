-- OpenID Connect sign-in providers, managed by the built-in admin from the
-- control panel. Only public settings: the panel is a public client (PKCE),
-- so there is no client secret. Changes are announced with
-- NOTIFY olobase_oidc so that every server copy reloads.
CREATE TABLE oidc_provider (
  id         UUID PRIMARY KEY,
  -- Shown on the sign-in button: "Sign in with <name>".
  name       TEXT NOT NULL,
  -- Exactly as in the provider's discovery document and the tokens' `iss`.
  issuer     TEXT NOT NULL UNIQUE,
  -- Expected in the tokens' `aud`.
  audience   TEXT NOT NULL,
  -- The panel's client at the provider.
  client_id  TEXT NOT NULL,
  scopes     TEXT NOT NULL DEFAULT 'openid profile email',
  -- Claim that identifies the person (revision author: oidc:<host>:<value>).
  id_claim   TEXT NOT NULL DEFAULT 'sub',
  -- Claim with the display name; falls back to preferred_username, email.
  name_claim TEXT NOT NULL DEFAULT 'name',
  enabled    BOOLEAN NOT NULL DEFAULT true,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
