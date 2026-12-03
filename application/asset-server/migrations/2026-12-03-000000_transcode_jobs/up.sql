-- Transcode jobs (ADR 0008): one per upload, from `ingest` until its Media
-- file is Ready. Portable SQL (ADR 0002).
CREATE TABLE transcode_job (
    -- The task id (shared crate, ADR 0004): also the Media file's id.
    id VARCHAR(255) PRIMARY KEY NOT NULL,
    -- The upload: bucket, key byte for byte, and the version (eTag) the job is for.
    bucket TEXT NOT NULL,
    source_key TEXT NOT NULL,
    etag TEXT,
    state VARCHAR(16) NOT NULL
        CHECK (state IN ('queued', 'running', 'done', 'failed', 'closed')),
    -- The transcoder the job is Running on.
    worker TEXT,
    -- Which of up to three attempts of the current round it is on (from 1).
    attempt INTEGER NOT NULL DEFAULT 1,
    -- Restarts of this upload so far, automatic and by hand.
    restarts INTEGER NOT NULL DEFAULT 0,
    -- Why the last attempt ended without output, or why the job was closed.
    last_error TEXT,
    created_ms BIGINT NOT NULL,
    updated_ms BIGINT NOT NULL
);

CREATE INDEX transcode_job_state ON transcode_job (state);
CREATE INDEX transcode_job_worker ON transcode_job (worker);
