-- expand: add the HA cluster's SyncPlay groups and Quick Connect requests.
--
-- The HA design (docs/investigations/postgres-ha-state-design.md, sections 4.5
-- and 4.6) moves the state a second replica needs out of process memory:
-- FerrofinSyncPlayGroups/FerrofinSyncPlayMembers are the SyncPlay groups and
-- their member sessions, and FerrofinQuickConnectRequests is the pairing
-- dance's pending and authorized requests. A pod reads and writes them instead
-- of its own maps when the backend is PostgreSQL; on SQLite they exist and stay
-- empty, so one migration chain still serves both backends.
--
-- Times are INTEGER milliseconds since the Unix epoch, always written from the
-- database clock (ferrofin_now_ms(): the registered SQLite function, and on
-- PostgreSQL clock_timestamp()), never from a process clock. Booleans are
-- Jellyfin's INTEGER 0/1. The JSON columns hold the exact state/DTO JSON.
--
-- Purely additive: the tables start empty, nothing is backfilled, and the
-- previous version never reads or writes them.
CREATE TABLE "FerrofinSyncPlayGroups" (
    "Id" TEXT NOT NULL PRIMARY KEY,
    "Name" TEXT NULL,
    "State" TEXT NOT NULL,
    "PlayQueue" TEXT NOT NULL,
    "CreatedAtMs" INTEGER NOT NULL,
    "UpdatedAtMs" INTEGER NOT NULL,
    "RowVersion" INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE "FerrofinSyncPlayMembers" (
    "GroupId" TEXT NOT NULL,
    "SessionId" TEXT NOT NULL,
    "UserId" TEXT NULL,
    "UserName" TEXT NULL,
    "JoinedAtMs" INTEGER NOT NULL,
    PRIMARY KEY ("GroupId", "SessionId"),
    FOREIGN KEY ("GroupId") REFERENCES "FerrofinSyncPlayGroups" ("Id") ON DELETE CASCADE
);
-- One session is in at most one group (the design's "one session, one group").
CREATE UNIQUE INDEX "FerrofinIX_SyncPlayMembers_SessionId"
    ON "FerrofinSyncPlayMembers" ("SessionId");

CREATE TABLE "FerrofinQuickConnectRequests" (
    "Code" TEXT NOT NULL PRIMARY KEY,
    "Secret" TEXT NOT NULL,
    "UserId" TEXT NULL,
    "DeviceId" TEXT NULL,
    "DeviceName" TEXT NULL,
    "Client" TEXT NULL,
    "ApplicationVersion" TEXT NULL,
    "RemoteIp" TEXT NULL,
    "Authenticated" INTEGER NOT NULL DEFAULT 0,
    "ClaimedAtMs" INTEGER NULL,
    "CreatedAtMs" INTEGER NOT NULL,
    "ExpiresAtMs" INTEGER NOT NULL,
    "Result" TEXT NULL
);
CREATE UNIQUE INDEX "FerrofinIX_QuickConnect_Secret"
    ON "FerrofinQuickConnectRequests" ("Secret");
CREATE INDEX "FerrofinIX_QuickConnect_ExpiresAt"
    ON "FerrofinQuickConnectRequests" ("ExpiresAtMs");
CREATE INDEX "FerrofinIX_QuickConnect_RemoteIp"
    ON "FerrofinQuickConnectRequests" ("RemoteIp", "CreatedAtMs");
