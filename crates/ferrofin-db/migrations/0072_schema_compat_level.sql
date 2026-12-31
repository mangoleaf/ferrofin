-- expand: seed the schema compatibility level.
--
-- The HA design (docs/investigations/postgres-ha-state-design.md, section
-- 5.3): FerrofinMeta holds SchemaCompatLevel, and a binary is ready only when
-- MIN_SCHEMA_COMPAT <= level <= MAX_SCHEMA_COMPAT. Expand migrations leave it
-- alone so N-1 stays ready during a rolling update; a contract migration
-- raises it in the same file that contracts.
--
-- Idempotent DML: nothing is backfilled beyond the one seed, and an existing
-- value is never overwritten.
INSERT INTO "FerrofinMeta" ("Key", "Value") VALUES ('SchemaCompatLevel', '1')
ON CONFLICT ("Key") DO NOTHING;
