-- expand: record the durable placement mailbox on transcode job rows.
--
-- 0077: the SQLite migration of this number says what the column is for.
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "RequestJson" TEXT NULL;
