//! The messages about Transcode jobs (ADR 0008): what a transcoder publishes
//! on `dodoglass/jobs`, and what the asset server publishes on
//! `dodoglass/transcode` to restart a job. The transcoder writes them and the
//! asset server reads them, so the schema lives here.

use serde::{Deserialize, Serialize};

/// One version of an object in a bucket: an upload in `ingest`, as a job's
/// input and as a task on `dodoglass/transcode`.
///
/// ```json
/// {"bucket": "ingest", "key": "movies/The Matrix (1999)/matrix.mkv", "etag": "4f…"}
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectVersion {
    pub bucket: String,
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
}

/// One message on `dodoglass/jobs`. `I` is the input: the transcoder's own
/// type (which also has local files), or [`ObjectVersion`].
///
/// ```json
/// {"event": "accepted", "task": "sample-de8f39c7", "worker": "host-42",
///  "input": {"bucket": "ingest", "key": "sample.mp4", "etag": "4f…"}, "time_ms": 1793128170038}
/// {"event": "completed", …, "manifests": {"hls": "sample-de8f39c7/hls/master.m3u8",
///  "dash": "sample-de8f39c7/dash/manifest.mpd"}}
/// {"event": "failed", …, "error": "no progress from ffmpeg for 300 s"}
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobMessage<I> {
    /// The task id, which is the job's id (ADR 0004).
    pub task: String,
    /// The worker id, as in its registration topic `dodoglass/workers/<worker>`.
    pub worker: String,
    pub input: I,
    pub time_ms: u64,
    #[serde(flatten)]
    pub event: JobEvent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum JobEvent {
    /// The transcoder took the task; it starts once this is confirmed.
    Accepted,
    /// The output is complete; the input is deleted once this is confirmed.
    Completed { manifests: ManifestKeys },
    /// The attempt ended without output.
    Failed { error: String },
}

/// The manifest keys in the output bucket, for the formats produced.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestKeys {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hls: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dash: Option<String>,
}

/// The video file types the transcoder accepts, and the asset server opens
/// jobs for.
pub const VIDEO_EXTENSIONS: [&str; 3] = ["mp4", "mov", "mkv"];

/// Whether a file or object name ends in one of [`VIDEO_EXTENSIONS`] (any case).
pub fn is_video_name(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| VIDEO_EXTENSIONS.iter().any(|v| ext.eq_ignore_ascii_case(v)))
}
