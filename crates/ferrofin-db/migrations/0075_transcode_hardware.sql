-- expand: record whether a transcode job holds a hardware-encoding slot.
--
-- Placement (docs/investigations/postgres-transcode-design.md, section 6.3)
-- counts active jobs and active hardware jobs from FerrofinTranscodeJobs, not
-- from a pod's self-report. This additive flag is set at start from the
-- encoder the planner chose (1 = hardware encoder, 0 = software/copy).
ALTER TABLE "FerrofinTranscodeJobs" ADD COLUMN "Hardware" INTEGER NOT NULL DEFAULT 0;
