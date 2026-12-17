-- 0059: drop the five FerrofinIX_ copies 0014 made of indexes the Jellyfin 12 shape has under
-- its own IX_ names (three on UserData, one each on BaseItemImageInfos and BaseItemProviders):
-- same columns, order, collation and direction, none partial, so every write to those tables
-- maintained each column list twice and the planner used only one. 0014 runs on every path;
-- the twins come from 0032 on a fresh or 10.11 database and from Jellyfin itself on a 12.x
-- one, where 0032 is baselined. No statement names a copy, in this version or the previous
-- one running beside it; a statement it prepared on one is prepared again on the schema change.
-- Never baselined: a no-op wherever the copies are already gone.
DROP INDEX IF EXISTS "FerrofinIX_UserData_UserId_Played_ItemId";
DROP INDEX IF EXISTS "FerrofinIX_UserData_UserId_IsFavorite_ItemId";
DROP INDEX IF EXISTS "FerrofinIX_UserData_UserId_ItemId_LastPlayedDate";
DROP INDEX IF EXISTS "FerrofinIX_BaseItemImageInfos_ItemId_ImageType";
DROP INDEX IF EXISTS "FerrofinIX_BaseItemProviders_ProviderId_ItemId_ProviderValue";
