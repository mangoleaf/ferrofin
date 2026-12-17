-- 0058: the Intro Skipper's per-season analysis overrides (the plugin's
-- `DbSeasonAnalysisOverride`, intro-skipper 12.0 PR 994, PR 995 and PR 1180),
-- set by `POST /Intros/AnalysisOverrides/UpdateSeason`. A NULL inherits the
-- plugin-wide setting; `PreviewFromCreditsEnd` is NULL only for a season the
-- one-time copy of the removed plugin-wide `AnimePreviewFromCreditsEnd` has not
-- reached (its completion is a `FerrofinMeta` key). Booleans are 0/1.
-- A new Ferrofin-owned table: the previous version, running beside this one in
-- a rolling update, never reads or writes it.
CREATE TABLE "FerrofinIntroSkipperSeasonOverrides" (
    "SeasonId" TEXT NOT NULL PRIMARY KEY,
    "AnalysisPercent" INTEGER NULL,
    "AnalysisLengthLimit" INTEGER NULL,
    "PreviewFromCreditsEnd" INTEGER NULL,
    "PreviewFromCreditsEndRecommended" INTEGER NOT NULL DEFAULT 0,
    "SubtitleRecapDetection" INTEGER NULL,
    "SubtitlePreviewDetection" INTEGER NULL
);
