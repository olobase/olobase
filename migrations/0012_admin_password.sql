-- The admin password when it was changed through the API. At most one row.
-- It holds only while the configuration still has the hash it replaced: a
-- new OLOBASE_ADMIN_PASSWORD_HASH (a forgotten password) wins over it.
CREATE TABLE admin_password (
  only_row   boolean PRIMARY KEY DEFAULT true CHECK (only_row),
  -- argon2id PHC string.
  hash       text NOT NULL,
  -- SHA-256 of the configured hash at the time of the change.
  replaces   bytea NOT NULL,
  changed_at timestamptz NOT NULL DEFAULT now()
);
