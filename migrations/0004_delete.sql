-- Silme (docs/ARCHITECTURE.md §8 «Silme»): fiziksel silme yok.
-- Silinen entity'nin satırı ve belgesi kalır, `deleted` işaretlenir; geri
-- getirme bu belgeyle yeni bir revizyon üretir. Silme de bir revizyondur
-- (`revision.deleted`, belge silinmeden önceki haliyle).
ALTER TABLE entity ADD COLUMN deleted BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE revision ADD COLUMN deleted BOOLEAN NOT NULL DEFAULT false;
