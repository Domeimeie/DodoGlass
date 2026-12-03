//! A small HTTP endpoint on 127.0.0.1 that ffmpeg writes its output to.
//!
//! ffmpeg's HLS and DASH muxers can upload every file they produce with an
//! HTTP PUT instead of writing it to disk (`-method PUT`). But S3 requires
//! every request to be signed, which ffmpeg cannot do. So ffmpeg PUTs to this
//! endpoint, and each file is passed on to the bucket, signed, as soon as it is
//! complete:
//!
//! ```text
//! ffmpeg ──PUT http://127.0.0.1:<port>/<token>/<task>/hls/720p/seg_003.ts──► here ──signed PUT──► s3://final/<task>/hls/720p/seg_003.ts
//! ```
//!
//! Nothing touches the disk. Memory use is one file per running upload (a
//! segment is a few MB), however long the video is. ffmpeg does not wait for
//! our answers, so uploads only pile up if the bucket is slower than ffmpeg
//! produces segments.
//!
//! Each file comes on its own connection (`-http_persistent 0`): on a
//! kept-alive connection ffmpeg sends the next file before reading our answer
//! to the previous one and closes the connection at the end, which loses the
//! last file(s) on every connection (issue #17).
//!
//! The random `<token>` in the path keeps other local programs from writing
//! into the bucket through this endpoint.

use std::collections::HashMap;
use std::convert::Infallible;
use std::io::Read;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tracing::{debug, warn};

use futures_util::future::BoxFuture;

use crate::storage::Storage;

/// Largest single file accepted. Segments are a few MB; this only guards
/// against something going badly wrong.
const MAX_FILE_BYTES: usize = 512 * 1024 * 1024;

/// What was uploaded below one prefix (`<task>/<format>`).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Stats {
    pub files: u64,
    pub bytes: u64,
    /// Uploads that failed; ffmpeg does not always stop on a failed PUT, so
    /// the service checks this after each job.
    pub failed: u64,
    pub last_error: Option<String>,
}

#[derive(Clone)]
pub struct UploadServer {
    base_url: String,
    bucket: String,
    stats: Arc<Mutex<HashMap<String, Stats>>>,
}

/// Where the received files go: the bucket, or a stand-in in tests.
pub trait Sink: Send + Sync + 'static {
    fn put<'a>(&'a self, bucket: &'a str, key: &'a str, data: Bytes) -> BoxFuture<'a, Result<()>>;
    fn delete<'a>(&'a self, bucket: &'a str, key: &'a str) -> BoxFuture<'a, Result<()>>;
}

impl Sink for Storage {
    fn put<'a>(&'a self, bucket: &'a str, key: &'a str, data: Bytes) -> BoxFuture<'a, Result<()>> {
        Box::pin(Storage::put(self, bucket, key, data))
    }
    fn delete<'a>(&'a self, bucket: &'a str, key: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(Storage::delete(self, bucket, key))
    }
}

struct Shared {
    storage: Arc<dyn Sink>,
    bucket: String,
    prefix: String,
    stats: Arc<Mutex<HashMap<String, Stats>>>,
}

impl UploadServer {
    /// Starts listening on a free port on 127.0.0.1.
    pub async fn start(storage: Arc<dyn Sink>, bucket: String) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("cannot open the local upload endpoint")?;
        let port = listener.local_addr()?.port();
        let token = random_token()?;
        let stats = Arc::new(Mutex::new(HashMap::new()));
        let shared = Arc::new(Shared {
            storage,
            bucket: bucket.clone(),
            prefix: format!("/{token}/"),
            stats: stats.clone(),
        });

        tokio::spawn(async move {
            loop {
                let (stream, _) = match listener.accept().await {
                    Ok(conn) => conn,
                    Err(e) => {
                        warn!(error = %e, "upload endpoint: accept failed");
                        continue;
                    }
                };
                let shared = shared.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req| handle(req, shared.clone()));
                    // One file per connection (-http_persistent 0). ffmpeg
                    // closes its side right after the body, without waiting
                    // for the answer: half_close keeps the request running
                    // instead of dropping it (and the file) on that EOF.
                    if let Err(e) = http1::Builder::new()
                        .half_close(true)
                        .serve_connection(TokioIo::new(stream), service)
                        .await
                    {
                        debug!(error = %e, "upload connection ended");
                    }
                });
            }
        });

        Ok(UploadServer {
            base_url: format!("http://127.0.0.1:{port}/{token}"),
            bucket,
            stats,
        })
    }

    /// The URL ffmpeg writes `key` to.
    pub fn url_for(&self, key: &str) -> String {
        format!("{}/{key}", self.base_url)
    }

    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    /// Takes (and resets) the statistics for everything below `prefix`.
    pub fn take_stats(&self, prefix: &str) -> Stats {
        self.stats
            .lock()
            .expect("stats lock poisoned")
            .remove(prefix.trim_end_matches('/'))
            .unwrap_or_default()
    }
}

type Reply = Response<Full<Bytes>>;

async fn handle(req: Request<Incoming>, shared: Arc<Shared>) -> Result<Reply, Infallible> {
    let Some(key) = req
        .uri()
        .path()
        .strip_prefix(&shared.prefix)
        .map(str::to_owned)
    else {
        return Ok(reply(StatusCode::NOT_FOUND, "unknown path"));
    };
    if key.is_empty() || key.split('/').any(|part| part.is_empty() || part == "..") {
        return Ok(reply(StatusCode::BAD_REQUEST, "invalid key"));
    }
    let group = stats_group(&key);

    match *req.method() {
        Method::PUT | Method::POST => {
            // ffmpeg sends the file with chunked encoding (length unknown in
            // advance), and S3 wants the length up front: so collect this one
            // file, upload it, and only then answer ffmpeg.
            let body = match Limited::new(req.into_body(), MAX_FILE_BYTES)
                .collect()
                .await
            {
                Ok(body) => body.to_bytes(),
                Err(e) => {
                    record(&shared, &group, 0, Some(format!("receiving {key}: {e}")));
                    return Ok(reply(StatusCode::BAD_REQUEST, "could not read body"));
                }
            };
            let size = body.len() as u64;
            match shared.storage.put(&shared.bucket, &key, body).await {
                Ok(()) => {
                    debug!(%key, size, "uploaded");
                    record(&shared, &group, size, None);
                    Ok(reply(StatusCode::CREATED, ""))
                }
                Err(e) => {
                    let e = format!("{e:#}");
                    warn!(%key, error = %e, "upload failed");
                    record(&shared, &group, 0, Some(e));
                    Ok(reply(StatusCode::BAD_GATEWAY, "upload to storage failed"))
                }
            }
        }
        // The DASH muxer may remove segments it no longer lists.
        Method::DELETE => match shared.storage.delete(&shared.bucket, &key).await {
            Ok(()) => {
                debug!(%key, "deleted");
                Ok(reply(StatusCode::NO_CONTENT, ""))
            }
            Err(e) => {
                warn!(%key, error = format!("{e:#}"), "delete failed");
                Ok(reply(StatusCode::BAD_GATEWAY, "delete failed"))
            }
        },
        _ => Ok(reply(StatusCode::METHOD_NOT_ALLOWED, "")),
    }
}

/// "task/hls/720p/seg_001.ts" -> "task/hls": statistics are kept per job.
fn stats_group(key: &str) -> String {
    key.splitn(3, '/').take(2).collect::<Vec<_>>().join("/")
}

fn record(shared: &Shared, group: &str, bytes: u64, error: Option<String>) {
    let mut stats = shared.stats.lock().expect("stats lock poisoned");
    let entry = stats.entry(group.to_string()).or_default();
    match error {
        None => {
            entry.files += 1;
            entry.bytes += bytes;
        }
        Some(e) => {
            entry.failed += 1;
            entry.last_error = Some(e);
        }
    }
}

fn reply(status: StatusCode, body: &'static str) -> Reply {
    let mut response = Response::new(Full::new(Bytes::from_static(body.as_bytes())));
    *response.status_mut() = status;
    response
}

/// 128 random bits as hex, from the kernel.
fn random_token() -> Result<String> {
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .context("cannot read /dev/urandom")?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::ffmpeg::{Format, OutDir, Video, build_jobs};

    #[test]
    fn groups_stats_per_job() {
        assert_eq!(stats_group("movie/hls/720p/seg_001.ts"), "movie/hls");
        assert_eq!(stats_group("movie/dash/manifest.mpd"), "movie/dash");
        assert_eq!(stats_group("movie"), "movie");
    }

    /// Keeps the files in memory, and takes a while per file like a real bucket.
    #[derive(Default)]
    struct SlowSink {
        files: Mutex<HashMap<String, Bytes>>,
    }

    impl Sink for SlowSink {
        fn put<'a>(&'a self, _: &'a str, key: &'a str, data: Bytes) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                self.files.lock().unwrap().insert(key.to_string(), data);
                Ok(())
            })
        }
        fn delete<'a>(&'a self, _: &'a str, key: &'a str) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move {
                self.files.lock().unwrap().remove(key);
                Ok(())
            })
        }
    }

    fn run_ffmpeg(args: &[String]) -> std::process::Output {
        std::process::Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error"])
            .args(args)
            .stdout(std::process::Stdio::null())
            .output()
            .expect("ffmpeg must be installed")
    }

    /// Transcodes a generated 5 s video (3 segments of 2 s, 2 renditions plus
    /// audio) through the receiver into a [`SlowSink`]. Returns the files,
    /// the statistics and the number of segments per stream. `TRANSCODER_TEST_INPUT`
    /// with the default ladder instead runs a real video, e.g. `sample.mp4`.
    async fn transcode_through_receiver(format: Format) -> (HashMap<String, Bytes>, Stats, u64) {
        let dir =
            std::env::temp_dir().join(format!("transcoder-upload-{}", random_token().unwrap()));
        std::fs::create_dir_all(&dir).unwrap();
        let (input, cfg) = match std::env::var("TRANSCODER_TEST_INPUT") {
            Ok(input) => (input, Config::load(None).unwrap()),
            Err(_) => {
                let input = dir.join("in.mp4").display().to_string();
                let made = run_ffmpeg(
                    &[
                        "-f",
                        "lavfi",
                        "-i",
                        "testsrc2=size=640x360:rate=24:duration=5",
                        "-f",
                        "lavfi",
                        "-i",
                        "sine=duration=5",
                        "-c:v",
                        "libx264",
                        "-preset",
                        "ultrafast",
                        "-c:a",
                        "aac",
                        "-y",
                        &input,
                    ]
                    .map(String::from),
                );
                assert!(
                    made.status.success(),
                    "{}",
                    String::from_utf8_lossy(&made.stderr)
                );
                let cfg = toml::from_str(
                    r#"
                    segment_duration = 2
                    preset = "ultrafast"
                    [[rendition]]
                    name = "360p"
                    height = 360
                    bitrate_kbps = 3000
                    [[rendition]]
                    name = "180p"
                    height = 180
                    bitrate_kbps = 500
                    "#,
                )
                .unwrap();
                (input, cfg)
            }
        };
        let src = crate::probe::probe(&input, None).unwrap();
        let segments = (src.duration / cfg.segment_duration).ceil() as u64;
        let sink = Arc::new(SlowSink::default());
        let server = UploadServer::start(sink.clone(), "b".into()).await.unwrap();
        let video = Video {
            input,
            input_etag: None,
            name: "t".into(),
            out_dir: OutDir::Http {
                url: server.url_for("t"),
                shown: "s3://b/t".into(),
            },
            source: Ok(src.clone()),
        };
        let job = build_jobs(0, &video, &src, &cfg, &[format]).remove(0);
        let out = tokio::task::spawn_blocking(move || run_ffmpeg(&job.args))
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        // ffmpeg has exited; give the receiver the time one upload takes.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let stats = server.take_stats(&format!("t/{}", format.dir_name()));
        let files = sink.files.lock().unwrap().clone();
        (files, stats, segments)
    }

    /// Issue #17: ffmpeg closes its connections right after the last files,
    /// without waiting for the answers. Every file must still be stored, the
    /// last segment of every stream and the final manifest included.
    #[tokio::test(flavor = "multi_thread")]
    async fn dash_upload_keeps_the_last_files() {
        let (files, stats, last) = transcode_through_receiver(Format::Dash).await;
        let streams = files.keys().filter(|k| k.contains("/init-stream")).count();
        let mut missing: Vec<String> = (0..streams.max(1))
            .map(|stream| format!("t/dash/chunk-stream{stream}-{last:05}.m4s"))
            .filter(|key| !files.contains_key(key))
            .collect();
        match files.get("t/dash/manifest.mpd") {
            Some(mpd) if String::from_utf8_lossy(mpd).contains(r#"type="static""#) => {}
            _ => missing.push("final manifest.mpd".into()),
        }
        assert!(missing.is_empty(), "not stored: {missing:?}, {stats:?}");
        assert_eq!(stats.failed, 0, "{stats:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hls_upload_keeps_the_last_files() {
        let (files, stats, _) = transcode_through_receiver(Format::Hls).await;
        let playlists: Vec<_> = files
            .keys()
            .filter(|k| k.ends_with("/index.m3u8"))
            .collect();
        assert!(!playlists.is_empty(), "{:?}", files.keys());
        assert!(
            files.contains_key("t/hls/master.m3u8"),
            "{:?}",
            files.keys()
        );
        for playlist in playlists {
            let text = String::from_utf8_lossy(&files[playlist]);
            assert!(text.contains("#EXT-X-ENDLIST"), "{playlist} is not final");
            let dir = playlist.trim_end_matches("index.m3u8");
            for segment in text.lines().filter(|l| l.ends_with(".ts")) {
                assert!(
                    files.contains_key(&format!("{dir}{segment}")),
                    "{dir}{segment} not stored"
                );
            }
        }
        assert_eq!(stats.failed, 0, "{stats:?}");
    }

    #[test]
    fn tokens_are_random() {
        let (a, b) = (random_token().unwrap(), random_token().unwrap());
        assert_eq!(a.len(), 32);
        assert_ne!(a, b);
    }
}
