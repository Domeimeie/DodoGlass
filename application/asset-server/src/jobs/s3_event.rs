//! Reads the created objects out of an S3 bucket notification.
//!
//! RustFS wraps the standard S3 event format (`Records[].data`) in an
//! envelope of its own. Only the standard part is read, as the transcoder
//! does, so this also works with other S3 storage.

use std::time::UNIX_EPOCH;

use percent_encoding::percent_decode_str;
use serde::Deserialize;

/// One created object.
#[derive(Debug, Clone, PartialEq)]
pub struct Object {
    pub bucket: String,
    /// URL-decoded.
    pub key: String,
    pub etag: Option<String>,
    /// When it was uploaded (`eventTime`, epoch ms): the same in every
    /// delivery of one event, later for a new upload. (RustFS's `sequencer`
    /// says the same: the object's modification time.)
    pub uploaded_ms: Option<i64>,
}

#[derive(Deserialize)]
struct Notification {
    #[serde(rename = "Records")]
    records: Vec<Record>,
}

#[derive(Deserialize)]
struct Record {
    data: EventData,
}

#[derive(Deserialize)]
struct EventData {
    #[serde(rename = "eventTime")]
    event_time: Option<String>,
    s3: S3Entity,
}

#[derive(Deserialize)]
struct S3Entity {
    bucket: BucketEntity,
    object: ObjectEntity,
}

#[derive(Deserialize)]
struct BucketEntity {
    name: String,
}

#[derive(Deserialize)]
struct ObjectEntity {
    key: String,
    #[serde(rename = "eTag")]
    etag: Option<String>,
}

/// All objects in one notification message (a message can hold several).
pub fn objects(payload: &[u8]) -> Result<Vec<Object>, String> {
    let notification: Notification =
        serde_json::from_slice(payload).map_err(|e| format!("not an S3 event: {e}"))?;
    Ok(notification
        .records
        .into_iter()
        .map(|r| Object {
            bucket: r.data.s3.bucket.name,
            key: decode_key(&r.data.s3.object.key),
            etag: r.data.s3.object.etag.filter(|e| !e.is_empty()),
            uploaded_ms: r.data.event_time.as_deref().and_then(epoch_ms),
        })
        .collect())
}

/// `2026-12-17T16:36:46.919Z` in epoch milliseconds.
fn epoch_ms(time: &str) -> Option<i64> {
    let at = humantime::parse_rfc3339(time).ok()?;
    i64::try_from(at.duration_since(UNIX_EPOCH).ok()?.as_millis()).ok()
}

/// S3 event keys are form-encoded: "my+movie%282%29.mp4" -> "my movie(2).mp4".
/// '+' becomes a space *before* %XX is decoded, so "%2B" stays a '+'.
fn decode_key(key: &str) -> String {
    percent_decode_str(&key.replace('+', " "))
        .decode_utf8_lossy()
        .into_owned()
}
