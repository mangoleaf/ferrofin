-- expand: add the HA cluster's SyncPlay groups and Quick Connect requests.
--
-- 0069: the SQLite migration of this number says what the tables are for.
CREATE TABLE "FerrofinSyncPlayGroups" (
    "Id" TEXT COLLATE "C" PRIMARY KEY,
    "Name" TEXT COLLATE "C",
    "State" TEXT COLLATE "C" NOT NULL,
    "PlayQueue" TEXT COLLATE "C" NOT NULL,
    "CreatedAtMs" BIGINT NOT NULL,
    "UpdatedAtMs" BIGINT NOT NULL,
    "RowVersion" BIGINT NOT NULL DEFAULT 0
);

CREATE TABLE "FerrofinSyncPlayMembers" (
    "GroupId" TEXT COLLATE "C" NOT NULL,
    "SessionId" TEXT COLLATE "C" NOT NULL,
    "UserId" TEXT COLLATE "C",
    "UserName" TEXT COLLATE "C",
    "JoinedAtMs" BIGINT NOT NULL,
    PRIMARY KEY ("GroupId", "SessionId"),
    FOREIGN KEY ("GroupId") REFERENCES "FerrofinSyncPlayGroups" ("Id") ON DELETE CASCADE DEFERRABLE
);
CREATE UNIQUE INDEX "FerrofinIX_SyncPlayMembers_SessionId"
    ON "FerrofinSyncPlayMembers" ("SessionId" NULLS FIRST);

CREATE TABLE "FerrofinQuickConnectRequests" (
    "Code" TEXT COLLATE "C" PRIMARY KEY,
    "Secret" TEXT COLLATE "C" NOT NULL,
    "UserId" TEXT COLLATE "C",
    "DeviceId" TEXT COLLATE "C",
    "DeviceName" TEXT COLLATE "C",
    "Client" TEXT COLLATE "C",
    "ApplicationVersion" TEXT COLLATE "C",
    "RemoteIp" TEXT COLLATE "C",
    "Authenticated" BIGINT NOT NULL DEFAULT 0,
    "ClaimedAtMs" BIGINT,
    "CreatedAtMs" BIGINT NOT NULL,
    "ExpiresAtMs" BIGINT NOT NULL,
    "Result" TEXT COLLATE "C"
);
CREATE UNIQUE INDEX "FerrofinIX_QuickConnect_Secret"
    ON "FerrofinQuickConnectRequests" ("Secret" NULLS FIRST);
CREATE INDEX "FerrofinIX_QuickConnect_ExpiresAt"
    ON "FerrofinQuickConnectRequests" ("ExpiresAtMs" NULLS FIRST);
CREATE INDEX "FerrofinIX_QuickConnect_RemoteIp"
    ON "FerrofinQuickConnectRequests" ("RemoteIp" NULLS FIRST, "CreatedAtMs" NULLS FIRST);
