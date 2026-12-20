-- Property anahtarları (`key`, ör. `instance_of`).
--
-- Güncel anahtar belgededir (`doc->>'key'`). Bu tablo güncel ve eski bütün
-- anahtarları tutar: bir anahtar bir kez bir property'ye verildiyse kalıcı
-- olarak onu gösterir. Anahtar değişince eski ad takma ad olarak çalışmaya
-- devam eder (script'ler bozulmaz) ve başka bir property'ye verilemez.
CREATE TABLE property_key (
  key         TEXT PRIMARY KEY,
  property_id TEXT NOT NULL REFERENCES entity (id)
);
CREATE INDEX property_key_property ON property_key (property_id);
