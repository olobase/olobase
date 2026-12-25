-- Sign-in through the server: the server talks to the provider (with a client
-- secret if it has one) and issues its own session token. Also GitHub, which
-- speaks OAuth 2.0 but not OpenID Connect.
ALTER TABLE oidc_provider
    ADD COLUMN kind text NOT NULL DEFAULT 'oidc' CHECK (kind IN ('oidc', 'github')),
    -- browser: the client gets the provider's access token (a JWT) itself;
    -- server: the server signs in and hands out an Olobase session token.
    ADD COLUMN flow text NOT NULL DEFAULT 'browser' CHECK (flow IN ('browser', 'server')),
    -- AES-256-GCM, key from the configuration; NULL for public clients.
    ADD COLUMN client_secret bytea;
