-- expand: seed the schema compatibility level.
--
-- 0072: the SQLite migration of this number says what the key is for.
INSERT INTO "FerrofinMeta" ("Key", "Value") VALUES ('SchemaCompatLevel', '1')
ON CONFLICT ("Key") DO NOTHING;
