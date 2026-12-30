-- expand: record per-topic bus retention watermarks so consumers detect pruned events.
--
-- The bus keeps messages until they expire. A consumer that resumes behind the
-- last pruned id must flush its caches rather than silently skip the gap, even
-- when no row remains for its topic. FerrofinBusRetention holds that watermark
-- per topic: the highest id that retention has removed from FerrofinBusMessages.
--
-- Purely additive: the table starts empty and the previous version never reads
-- or writes it.
CREATE TABLE "FerrofinBusRetention" (
    "Topic" TEXT NOT NULL PRIMARY KEY,
    "PrunedBeforeId" INTEGER NOT NULL DEFAULT 0,
    "UpdatedAtMs" INTEGER NOT NULL
);
