-- expand: record the durable placement mailbox on transcode job rows.
--
-- The DT design (docs/investigations/postgres-transcode-design.md, section
-- 6.5) assigns a job to another pod through its ownership row: the requester
-- writes OwnerInstanceId = chosen node, State = 'starting', ProcessId = NULL
-- and RequestJson (an allowlist projection of the transcode request, never the
-- raw query string). The chosen pod claims that row and starts its encoder.
-- LastOwnerInstanceId keeps the last owner across release so a retry rotates
-- past a pod that adopted the mailbox and then crashed or failed.
--
-- Purely additive: existing rows keep NULL (a local job or an old row), and
-- the previous binary ignores the columns.
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "RequestJson" TEXT NULL;
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "LastOwnerInstanceId" TEXT NULL;
