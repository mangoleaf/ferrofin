-- expand: record per-topic bus retention watermarks so consumers detect pruned events.
--
-- The SQLite migration of this number says what the table is for.
CREATE TABLE "FerrofinBusRetention" (
    "Topic" TEXT COLLATE "C" PRIMARY KEY,
    "PrunedBeforeId" BIGINT NOT NULL DEFAULT 0,
    "UpdatedAtMs" BIGINT NOT NULL
);
