-- When the upload the job is for was made (epoch ms, from its S3 event): tells
-- the same file uploaded again from the same event delivered twice. NULL until
-- its event arrives (the job was opened by a message from a transcoder), and
-- for jobs from before this migration. Portable SQL (ADR 0002).
ALTER TABLE transcode_job ADD COLUMN uploaded_ms BIGINT;
