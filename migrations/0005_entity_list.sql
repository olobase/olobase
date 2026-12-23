-- Listeleme (`GET /entities`): tür ve ID numarasına göre sıralı, silinmişler hariç.
-- `E2 < E10` olsun diye metin değil sayı sırası.
CREATE INDEX entity_list ON entity (kind, (substring(id FROM 2)::bigint)) WHERE NOT deleted;
