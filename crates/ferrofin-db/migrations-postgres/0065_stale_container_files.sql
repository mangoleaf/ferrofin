-- 0065: add FerrofinStaleContainerFiles, the playlists and box sets whose playlist.xml or collection.xml is older than the database.
--
-- The SQLite migration of this number says what the table is for.
CREATE TABLE "FerrofinStaleContainerFiles" (
    "ItemId" TEXT COLLATE "C" PRIMARY KEY,
    "Change" TEXT COLLATE "C" NOT NULL,
    FOREIGN KEY ("ItemId") REFERENCES "BaseItems" ("Id") ON DELETE CASCADE DEFERRABLE
);
