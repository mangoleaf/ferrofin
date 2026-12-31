-- expand: record the durable placement mailbox on transcode job rows.
--
-- 0077: the SQLite migration of this number says what the columns are for.
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "RequestJson" TEXT COLLATE "C" NULL;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "LastOwnerInstanceId" TEXT COLLATE "C" NULL;
