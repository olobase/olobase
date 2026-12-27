-- Accent-free search: `fold` is `norm` without accents (from core), so that
-- `guvenc` finds `Güvenç`. Every match of `norm` also matches `fold`, so the
-- trigram indexes move to `fold`; `norm` still decides the order.
ALTER TABLE term ADD COLUMN fold TEXT NOT NULL DEFAULT '';
ALTER TABLE search_value ADD COLUMN fold TEXT NOT NULL DEFAULT '';
UPDATE term SET fold = norm;
UPDATE search_value SET fold = norm;
DROP INDEX term_trgm;
DROP INDEX search_value_trgm;
CREATE INDEX term_fold_trgm ON term USING gin (fold gin_trgm_ops);
CREATE INDEX search_value_fold_trgm ON search_value USING gin (fold gin_trgm_ops);

-- The server folds the texts that are not plain ASCII at its next start.
INSERT INTO pending_job (name) SELECT 'search_fold' WHERE EXISTS (SELECT 1 FROM entity);
