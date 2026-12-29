-- 0065: add FerrofinStaleContainerFiles, the playlists and box sets whose playlist.xml or collection.xml is older than the database.
--
-- A change of a playlist or a box set is stored first and its file is written after. When the
-- write fails or the server stops in between, the file still says what it said before, and a full
-- refresh merges it back: a user whose share was taken away has it again. The change now records
-- the container here in its own transaction, the writer of the file deletes the row, and a refresh
-- that finds one writes the file instead of reading it.
--
-- One row per container, its ItemId stored as the BaseItems Id is (uppercase, hyphenated). Change
-- is a new random id for each change, so that the writer deletes only the row of the change it
-- wrote, not that of a later one. The key is the only index: every read but the one at start is
-- by key, and so is the cascade that removes a deleted container's row.
--
-- Purely additive: the table starts empty and the previous version never reads or writes it. A
-- change the previous version makes while both run is not recorded, as before this migration, and
-- a row it leaves behind costs one more write of the file from the database.
CREATE TABLE "FerrofinStaleContainerFiles" (
    "ItemId" TEXT NOT NULL PRIMARY KEY REFERENCES "BaseItems" ("Id") ON DELETE CASCADE,
    "Change" TEXT NOT NULL
) WITHOUT ROWID;
