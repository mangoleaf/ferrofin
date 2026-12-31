-- expand: add the HA cluster's live sessions and live-stream consumers.
--
-- The HA design (docs/investigations/postgres-ha-state-design.md, sections 4.2
-- and 4.3) moves the state a second replica needs out of process memory:
-- FerrofinSessions is the session pool the session manager keeps in memory on
-- SQLite, and FerrofinLiveStreamSessions is which sessions consume each open
-- live stream. A pod reads and writes these rows instead of its own maps when
-- the backend is PostgreSQL; on SQLite they exist and stay empty, so one
-- migration chain still serves both backends (I7).
--
-- Times are INTEGER milliseconds since the Unix epoch, always written from the
-- database clock (clock_timestamp() on PostgreSQL, ferrofin_now_ms() on SQLite),
-- never from a process clock (I2). Booleans are Jellyfin's INTEGER 0/1. The
-- JSON columns hold the exact DTO JSON.
--
-- Purely additive: the tables start empty, nothing is backfilled, and the
-- previous version never reads or writes them. No extra foreign key from the
-- live-stream rows to the sessions: a session row is swept while a stream may
-- still be releasing, and the delete under either id must not cascade.
CREATE TABLE "FerrofinSessions" (
    "Id" TEXT NOT NULL PRIMARY KEY,
    "SessionKey" TEXT NOT NULL,
    "UserId" TEXT NULL,
    "UserName" TEXT NULL,
    "Client" TEXT NULL,
    "DeviceId" TEXT NOT NULL,
    "DeviceName" TEXT NULL,
    "ApplicationVersion" TEXT NULL,
    "RemoteEndPoint" TEXT NULL,
    "ServerId" TEXT NULL,
    "OwnerInstanceId" TEXT NULL,
    "OwnerExpiresAtMs" INTEGER NOT NULL DEFAULT 0,
    "SocketCount" INTEGER NOT NULL DEFAULT 0,
    "Capabilities" TEXT NOT NULL DEFAULT '{}',
    "PlayState" TEXT NOT NULL DEFAULT '{}',
    "NowPlayingItemId" TEXT NULL,
    "NowPlayingItem" TEXT NULL,
    "NowViewingItem" TEXT NULL,
    "PlaylistItemId" TEXT NULL,
    "NowPlayingQueue" TEXT NOT NULL DEFAULT '[]',
    "TranscodingInfo" TEXT NULL,
    "AdditionalUsers" TEXT NOT NULL DEFAULT '[]',
    "UserPrimaryImageTag" TEXT NULL,
    "HasCustomDeviceName" INTEGER NOT NULL DEFAULT 0,
    "IsPlaying" INTEGER NOT NULL DEFAULT 0,
    "LastActivityAtMs" INTEGER NOT NULL,
    "LastPlaybackCheckInAtMs" INTEGER NOT NULL,
    "LastPlaybackCheckInPositionTicks" INTEGER NULL,
    "LastPausedAtMs" INTEGER NULL,
    "HeartbeatAtMs" INTEGER NOT NULL,
    "ExpiresAtMs" INTEGER NOT NULL,
    "RowVersion" INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX "FerrofinIX_Sessions_SessionKey" ON "FerrofinSessions" ("SessionKey");
CREATE INDEX "FerrofinIX_Sessions_ExpiresAt" ON "FerrofinSessions" ("ExpiresAtMs");
CREATE INDEX "FerrofinIX_Sessions_OwnerExpiresAt" ON "FerrofinSessions" ("OwnerExpiresAtMs");
CREATE INDEX "FerrofinIX_Sessions_UserId" ON "FerrofinSessions" ("UserId");
CREATE INDEX "FerrofinIX_Sessions_DeviceId" ON "FerrofinSessions" ("DeviceId");

CREATE TABLE "FerrofinLiveStreamSessions" (
    "LiveStreamId" TEXT NOT NULL,
    "SessionId" TEXT NOT NULL,
    "PlaySessionId" TEXT NOT NULL,
    PRIMARY KEY ("LiveStreamId", "SessionId")
);
CREATE INDEX "FerrofinIX_LiveStreamSessions_SessionId"
    ON "FerrofinLiveStreamSessions" ("SessionId");
