-- The words of labels and aliases, for "did you mean" in search. Filled from
-- `change_log` by a worker of its own (`sync_state` consumer
-- `search:words:v1`), also for the entities that exist already. Words are
-- only added; a suggestion is checked against the search before it is made.
CREATE TABLE search_word (
  fold TEXT COLLATE "C" NOT NULL,   -- without accents, compared; byte order: ranges find prefixes
  norm TEXT NOT NULL,               -- as suggested
  PRIMARY KEY (fold, norm)
);
CREATE INDEX search_word_trgm ON search_word USING gin (fold gin_trgm_ops);
