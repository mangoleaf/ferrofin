-- expand: record each pod's transcode capabilities for cluster placement.
--
-- The DT design (docs/investigations/postgres-transcode-design.md, section
-- 6.2) places a transcode on a node that can run its encoder and has a free
-- slot, so a pod's presence row also carries what it can transcode with:
-- "Capabilities" is the JSON form of the node's encoder and hwaccel names
-- (ferrofin_traits::media_encoding::TranscodeCapabilities), written once at
-- boot, and "MaxJobs"/"MaxHwJobs" are its slot caps. Placement reads them from
-- FerrofinInstances; load counts come from FerrofinTranscodeJobs.
--
-- All three are additive with defaults, so an older binary's rows and a fresh
-- database stay valid, and nothing is backfilled. On SQLite the cluster
-- runtime does not run (I7) and the columns keep their defaults.
ALTER TABLE "FerrofinInstances" ADD COLUMN "Capabilities" TEXT NOT NULL DEFAULT '{}';
ALTER TABLE "FerrofinInstances" ADD COLUMN "MaxJobs" INTEGER NOT NULL DEFAULT 1;
ALTER TABLE "FerrofinInstances" ADD COLUMN "MaxHwJobs" INTEGER NOT NULL DEFAULT 0;
