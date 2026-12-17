-- 0059: add KeepHash to FerrofinIntroSkipperSeasonStates, the hash Intro Skipper's KeepExistingAnalysis judges a season's analysis by.
--
-- Intro Skipper 12.0 (PR 1197) keeps each analysis record's keep hash beside its configuration
-- hash: the season's analyzer action and overrides, Chromaprint availability and the re-check
-- request (`ConfigHasher.Keep`). With KeepExistingAnalysis on, a state whose keep hash is current
-- stays settled though the settings that made it changed. Ferrofin records a season's analysis
-- per mode, so the column sits on the season state. NULL until a pass writes or confirms one, as
-- upstream's AddAnalysisKeepHash leaves existing records; the previous version, running beside
-- this one in a rolling update, leaves it as it finds it, which a later pass confirms or rewrites.
ALTER TABLE "FerrofinIntroSkipperSeasonStates" ADD COLUMN "KeepHash" TEXT;
