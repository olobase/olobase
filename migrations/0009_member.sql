-- Members: people who signed in through a sign-in provider. No passwords:
-- identity stays with the provider; this is only membership and role.
CREATE TABLE member (
    id           uuid PRIMARY KEY,
    -- The revision author, e.g. `oidc:orcid.org:0000-0002-1825-0097`.
    identity     text NOT NULL UNIQUE,
    display_name text NOT NULL,
    email        text,
    -- The provider the member signed up with (kept if it is removed).
    provider_id  uuid REFERENCES oidc_provider (id) ON DELETE SET NULL,
    role         text NOT NULL DEFAULT 'editor' CHECK (role IN ('editor', 'admin')),
    status       text NOT NULL CHECK (status IN ('active', 'pending', 'disabled')),
    created_at   timestamptz NOT NULL DEFAULT now(),
    last_seen_at timestamptz
);

-- What happens when someone signs in for the first time: `open` makes them an
-- active member, `approval` a pending one until an admin approves.
ALTER TABLE oidc_provider
    ADD COLUMN signup text NOT NULL DEFAULT 'approval' CHECK (signup IN ('open', 'approval'));
