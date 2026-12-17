-- When `worker` accepted the job (epoch ms, by the transcoder's own clock):
-- a transcoder that registers with a later start is a new process under the
-- same name, and no longer runs it. NULL for jobs from before this migration.
-- Portable SQL (ADR 0002).
ALTER TABLE transcode_job ADD COLUMN accepted_ms BIGINT;
