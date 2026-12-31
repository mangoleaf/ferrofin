-- expand: record whether a transcode job holds a hardware-encoding slot.
--
-- 0075: the SQLite migration of this number says what the column is for.
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "Hardware" BIGINT NOT NULL DEFAULT 0;
