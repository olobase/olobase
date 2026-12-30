-- What people chose for themselves in a client, such as the theme of the
-- control panel. The server only keeps it.
CREATE TABLE preference (
  -- The user, as in `revision.author`.
  actor      text NOT NULL,
  name       text NOT NULL,
  value      jsonb NOT NULL,
  updated_at timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (actor, name)
);
