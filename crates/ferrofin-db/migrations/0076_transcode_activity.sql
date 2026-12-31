-- expand: record cross-pod transcode consumer activity for idle reaping.
--
-- The DT design (docs/investigations/postgres-transcode-design.md, sections
-- 4.6, 8.5) needs one owner idleness decision that sees a consumer served by
-- any pod: a reader on another replica refreshing a playlist or fetching a
-- segment must keep the owner's ffmpeg alive, and a dead pod's stale marks
-- must not keep it alive forever. One row per (output, pod) holds that pod's
-- active request count and last activity, times from the database clock.
--
-- Purely additive: the table starts empty and the previous version ignores it.
CREATE TABLE "FerrofinTranscodeActivity" (
    "OutputId" TEXT NOT NULL,
    "InstanceId" TEXT NOT NULL,
    "ActiveRequests" INTEGER NOT NULL DEFAULT 0,
    "LastActivityAtMs" INTEGER NOT NULL,
    PRIMARY KEY ("OutputId", "InstanceId")
);
