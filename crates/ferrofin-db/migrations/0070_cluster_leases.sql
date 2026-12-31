-- expand: add the HA cluster's leases, scan queue and Live TV ownership.
--
-- The HA design (docs/investigations/postgres-ha-state-design.md, sections 4.7,
-- 4.8 and 4.9) moves the state a second replica needs out of process memory:
-- FerrofinLeases is run exclusivity and leader election with monotonic fencing
-- tokens, FerrofinScanRequests is the coalescing library-scan queue, and
-- FerrofinRecordingOwners/FerrofinTunerLeases are which pod captures a
-- recording and which tuner it holds. A pod reads and writes them instead of
-- its own maps when the backend is PostgreSQL; on SQLite they exist and stay
-- empty, so one migration chain still serves both backends (I7).
--
-- Times are INTEGER milliseconds since the Unix epoch, always written from the
-- database clock (clock_timestamp() on PostgreSQL, ferrofin_now_ms() on SQLite),
-- never from a process clock (I2). JSON and free text columns hold exact JSON.
--
-- Purely additive: the tables start empty, nothing is backfilled, and the
-- previous version never reads or writes them.
CREATE TABLE "FerrofinLeases" (
    "Name" TEXT NOT NULL PRIMARY KEY,
    "OwnerInstanceId" TEXT NULL,
    "FencingToken" INTEGER NOT NULL DEFAULT 0,
    "AcquiredAtMs" INTEGER NULL,
    "RenewedAtMs" INTEGER NULL,
    "ExpiresAtMs" INTEGER NOT NULL DEFAULT 0,
    "Metadata" TEXT NULL
);
CREATE INDEX "FerrofinIX_Leases_ExpiresAt" ON "FerrofinLeases" ("ExpiresAtMs");

CREATE TABLE "FerrofinScanRequests" (
    "Id" INTEGER PRIMARY KEY AUTOINCREMENT,
    "RequestKey" TEXT NOT NULL,
    "TargetKind" TEXT NOT NULL,
    "TargetId" TEXT NULL,
    "Priority" INTEGER NOT NULL,
    "Status" TEXT NOT NULL,
    "RequestedBy" TEXT NULL,
    "Payload" TEXT NULL,
    "RequestedAtMs" INTEGER NOT NULL,
    "ClaimedBy" TEXT NULL,
    "ClaimedAtMs" INTEGER NULL,
    "FencingToken" INTEGER NOT NULL DEFAULT 0,
    "Attempt" INTEGER NOT NULL DEFAULT 0,
    "HeartbeatAtMs" INTEGER NULL,
    "ExpiresAtMs" INTEGER NULL,
    "FinishedAtMs" INTEGER NULL,
    "Result" TEXT NULL
);
CREATE UNIQUE INDEX "FerrofinIX_ScanRequests_Active"
    ON "FerrofinScanRequests" ("RequestKey") WHERE "Status" IN ('pending', 'running');
CREATE INDEX "FerrofinIX_ScanRequests_Queue"
    ON "FerrofinScanRequests" ("Status", "Priority", "Id");

CREATE TABLE "FerrofinRecordingOwners" (
    "RecordingId" TEXT NOT NULL PRIMARY KEY,
    "OwnerInstanceId" TEXT NOT NULL,
    "FencingToken" INTEGER NOT NULL DEFAULT 0,
    "ChannelId" TEXT NULL,
    "State" TEXT NOT NULL,
    "StartedAtMs" INTEGER NOT NULL,
    "HeartbeatAtMs" INTEGER NOT NULL,
    "ExpiresAtMs" INTEGER NOT NULL
);
CREATE INDEX "FerrofinIX_RecordingOwners_ExpiresAt"
    ON "FerrofinRecordingOwners" ("ExpiresAtMs");

CREATE TABLE "FerrofinTunerLeases" (
    "TunerKey" TEXT NOT NULL PRIMARY KEY,
    "RecordingId" TEXT NOT NULL,
    "OwnerInstanceId" TEXT NOT NULL,
    "FencingToken" INTEGER NOT NULL DEFAULT 0,
    "ExpiresAtMs" INTEGER NOT NULL
);
CREATE UNIQUE INDEX "FerrofinIX_TunerLeases_Recording"
    ON "FerrofinTunerLeases" ("RecordingId");
CREATE INDEX "FerrofinIX_TunerLeases_ExpiresAt"
    ON "FerrofinTunerLeases" ("ExpiresAtMs");
