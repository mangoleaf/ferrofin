-- expand: add the HA cluster's presence, cross-pod bus and config-version tables.
--
-- 0066: the HA cluster's presence, cross-pod bus and config-version tables.
--
-- The HA design (docs/investigations/postgres-ha-state-design.md, section 4)
-- keeps the state a second replica needs in the database. These four tables are
-- its phase-1 foundation: who is in the cluster (FerrofinInstances), the durable
-- bus that carries invalidations and commands between pods
-- (FerrofinBusMessages) with each pod's read position (FerrofinBusCursors), and
-- the per-key row lock that serialises configuration writes
-- (FerrofinConfigVersions).
--
-- The cluster runtime is gated on PostgreSQL; on SQLite the tables exist and
-- stay empty, so one migration chain still serves both backends and the
-- sqlite <-> postgres copy stays total.
--
-- Times are INTEGER milliseconds since the Unix epoch, always written from the
-- database clock (ferrofin_now_ms(): the registered SQLite function, and on
-- PostgreSQL clock_timestamp()), never from a process clock. Booleans are
-- Jellyfin's INTEGER 0/1.
--
-- Purely additive: the tables start empty, nothing is backfilled, and the
-- previous version never reads or writes them.
CREATE TABLE "FerrofinInstances" (
    "Id" TEXT NOT NULL PRIMARY KEY,
    "PodName" TEXT NULL,
    "Version" TEXT NOT NULL,
    "Role" TEXT NOT NULL,
    "StartedAtMs" INTEGER NOT NULL,
    "HeartbeatAtMs" INTEGER NOT NULL,
    "ExpiresAtMs" INTEGER NOT NULL
);
CREATE INDEX "FerrofinIX_Instances_ExpiresAt" ON "FerrofinInstances" ("ExpiresAtMs");

CREATE TABLE "FerrofinBusMessages" (
    "Id" INTEGER PRIMARY KEY AUTOINCREMENT,
    "Topic" TEXT NOT NULL,
    "Key" TEXT NULL,
    "Payload" TEXT NOT NULL,
    "CreatedAtMs" INTEGER NOT NULL,
    "ExpiresAtMs" INTEGER NOT NULL
);
CREATE INDEX "FerrofinIX_BusMessages_Topic_Id" ON "FerrofinBusMessages" ("Topic", "Id");
CREATE INDEX "FerrofinIX_BusMessages_ExpiresAt" ON "FerrofinBusMessages" ("ExpiresAtMs");

CREATE TABLE "FerrofinBusCursors" (
    "InstanceId" TEXT NOT NULL,
    "Topic" TEXT NOT NULL,
    "LastSeenId" INTEGER NOT NULL,
    "UpdatedAtMs" INTEGER NOT NULL,
    PRIMARY KEY ("InstanceId", "Topic")
);

CREATE TABLE "FerrofinConfigVersions" (
    "Key" TEXT NOT NULL PRIMARY KEY,
    "Version" INTEGER NOT NULL DEFAULT 0,
    "UpdatedAtMs" INTEGER NOT NULL,
    "UpdatedBy" TEXT NULL
);
