-- expand: add the HA cluster's live sessions and live-stream consumers.
--
-- 0068: the SQLite migration of this number says what the tables are for.
CREATE TABLE "FerrofinSessions" (
    "Id" TEXT COLLATE "C" PRIMARY KEY,
    "SessionKey" TEXT COLLATE "C" NOT NULL,
    "UserId" TEXT COLLATE "C",
    "UserName" TEXT COLLATE "C",
    "Client" TEXT COLLATE "C",
    "DeviceId" TEXT COLLATE "C" NOT NULL,
    "DeviceName" TEXT COLLATE "C",
    "ApplicationVersion" TEXT COLLATE "C",
    "RemoteEndPoint" TEXT COLLATE "C",
    "ServerId" TEXT COLLATE "C",
    "OwnerInstanceId" TEXT COLLATE "C",
    "OwnerExpiresAtMs" BIGINT NOT NULL DEFAULT 0,
    "SocketCount" BIGINT NOT NULL DEFAULT 0,
    "Capabilities" TEXT COLLATE "C" NOT NULL DEFAULT '{}',
    "PlayState" TEXT COLLATE "C" NOT NULL DEFAULT '{}',
    "NowPlayingItemId" TEXT COLLATE "C",
    "NowPlayingItem" TEXT COLLATE "C",
    "NowViewingItem" TEXT COLLATE "C",
    "PlaylistItemId" TEXT COLLATE "C",
    "NowPlayingQueue" TEXT COLLATE "C" NOT NULL DEFAULT '[]',
    "TranscodingInfo" TEXT COLLATE "C",
    "AdditionalUsers" TEXT COLLATE "C" NOT NULL DEFAULT '[]',
    "UserPrimaryImageTag" TEXT COLLATE "C",
    "HasCustomDeviceName" BIGINT NOT NULL DEFAULT 0,
    "IsPlaying" BIGINT NOT NULL DEFAULT 0,
    "LastActivityAtMs" BIGINT NOT NULL,
    "LastPlaybackCheckInAtMs" BIGINT NOT NULL,
    "LastPlaybackCheckInPositionTicks" BIGINT,
    "LastPausedAtMs" BIGINT,
    "HeartbeatAtMs" BIGINT NOT NULL,
    "ExpiresAtMs" BIGINT NOT NULL,
    "RowVersion" BIGINT NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX "FerrofinIX_Sessions_SessionKey" ON "FerrofinSessions" ("SessionKey" NULLS FIRST);
CREATE INDEX "FerrofinIX_Sessions_ExpiresAt" ON "FerrofinSessions" ("ExpiresAtMs" NULLS FIRST);
CREATE INDEX "FerrofinIX_Sessions_OwnerExpiresAt" ON "FerrofinSessions" ("OwnerExpiresAtMs" NULLS FIRST);
CREATE INDEX "FerrofinIX_Sessions_UserId" ON "FerrofinSessions" ("UserId" NULLS FIRST);
CREATE INDEX "FerrofinIX_Sessions_DeviceId" ON "FerrofinSessions" ("DeviceId" NULLS FIRST);

CREATE TABLE "FerrofinLiveStreamSessions" (
    "LiveStreamId" TEXT COLLATE "C" NOT NULL,
    "SessionId" TEXT COLLATE "C" NOT NULL,
    "PlaySessionId" TEXT COLLATE "C" NOT NULL,
    PRIMARY KEY ("LiveStreamId", "SessionId")
);
CREATE INDEX "FerrofinIX_LiveStreamSessions_SessionId"
    ON "FerrofinLiveStreamSessions" ("SessionId" NULLS FIRST);
