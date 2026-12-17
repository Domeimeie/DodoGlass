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
//! Nothing touches the disk, and the files in memory stay below a limit
//! ([`Buffer`]). ffmpeg does not wait for our answers, so if the bucket is
//! slower than ffmpeg, it is held back by not reading its uploads: its writes
//! block once the (small, see [`listen`]) socket buffers are full. Connections
//! are always accepted, because ffmpeg gives up on connecting after 5 s.
//!
//! Each file comes on its own connection (`-http_persistent 0`): on a
//! kept-alive connection ffmpeg sends the next file before reading our answer
//! to the previous one and closes the connection at the end, which loses the
//! last file(s) on every connection (issue #17).
//!
//! The random `<token>` in the path keeps other local programs from writing
//! into the bucket through this endpoint.

use std::collections::{BTreeSet, HashMap};
use std::convert::Infallible;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use socket2::SockRef;
use tokio::net::{TcpListener, TcpSocket};
use tokio::sync::Notify;
use tracing::{debug, warn};

use futures_util::future::BoxFuture;

use crate::storage::Storage;

/// Largest single file accepted. Segments are a few MB; this only guards
/// against something going badly wrong.
const MAX_FILE_BYTES: usize = 512 * 1024 * 1024;

/// The most read from a connection at once, and so before a file waits for room.
const CHUNK: usize = 64 * 1024;

/// How long a file waits for unfinished files to finish, see [`Buffer`].
const STANDSTILL: Duration = Duration::from_millis(100);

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
    buffer: Arc<Buffer>,
    versions: Versions,
}

impl UploadServer {
    /// Starts listening on a free port on 127.0.0.1. Files in memory take up at
    /// most `buffer_bytes` (but see [`Buffer`]).
    pub async fn start(
        storage: Arc<dyn Sink>,
        bucket: String,
        buffer_bytes: usize,
    ) -> Result<Self> {
        let listener = listen().context("cannot open the local upload endpoint")?;
        let port = listener.local_addr()?.port();
        let token = random_token()?;
        let stats = Arc::new(Mutex::new(HashMap::new()));
        let shared = Arc::new(Shared {
            storage,
            bucket: bucket.clone(),
            prefix: format!("/{token}/"),
            stats: stats.clone(),
            buffer: Arc::new(Buffer::new(buffer_bytes)),
            versions: Versions::default(),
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
                        .max_buf_size(CHUNK)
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

/// The listening socket. Its small receive buffer and segment size (accepted
/// connections inherit both) keep what the kernel takes of a file we are not
/// reading at about 50 KB. With the defaults it takes over 2 MB, so whole
/// segments would pile up there without ever making ffmpeg wait.
fn listen() -> std::io::Result<TcpListener> {
    let socket = TcpSocket::new_v4()?;
    socket.set_recv_buffer_size(8 * 1024)?;
    SockRef::from(&socket).set_tcp_mss(1400)?;
    socket.bind((std::net::Ipv4Addr::LOCALHOST, 0).into())?;
    socket.listen(1024)
}

/// The files being received or stored, by key. ffmpeg rewrites manifest.mpd
/// for every segment: its versions are stored one after the other, and a
/// version is skipped once a later one is here, so that the latest one stays
/// and slow storage has no queue of outdated ones.
#[derive(Default)]
struct Versions(Mutex<HashMap<String, Arc<Version>>>);

#[derive(Default)]
struct Version {
    /// Number ([`Held::file`]) of the latest complete version.
    latest: AtomicU64,
    storing: tokio::sync::Mutex<()>,
}

impl Versions {
    fn of(&self, key: &str) -> Arc<Version> {
        let mut versions = self.0.lock().expect("versions lock poisoned");
        // Only the map itself still has those of finished files.
        versions.retain(|_, version| Arc::strong_count(version) > 1);
        versions.entry(key.to_string()).or_default().clone()
    }
}

/// Limits the bytes of all files held in memory, being received or stored.
///
/// A file gets room for its expected size (the largest file so far) before it
/// is read on, the oldest file first. So the files being read finish and make
/// room again, instead of many unfinished ones filling the buffer.
///
/// ffmpeg writes several files in turn. If all the room is taken by unfinished
/// files, making one wait can keep the others from ever finishing. So when
/// nothing is being stored and nothing has changed for [`STANDSTILL`], the
/// oldest waiting file is read on over the limit.
struct Buffer {
    limit: usize,
    usage: Mutex<Usage>,
    /// `usage` changed: those waiting look again.
    changed: Notify,
}

#[derive(Default)]
struct Usage {
    bytes: usize,
    /// Complete files on their way to the bucket.
    storing: usize,
    /// Size of the largest file so far.
    largest: usize,
    /// Number of the latest file.
    latest: u64,
    /// Files waiting for room, the oldest first.
    waiting: BTreeSet<u64>,
}

impl Buffer {
    fn new(limit: usize) -> Self {
        Buffer {
            limit,
            usage: Mutex::default(),
            changed: Notify::new(),
        }
    }

    fn usage(&self) -> MutexGuard<'_, Usage> {
        self.usage.lock().expect("buffer lock poisoned")
    }

    /// A new file's share, still empty.
    fn hold(&self) -> Held<'_> {
        let mut usage = self.usage();
        usage.latest += 1;
        Held {
            buffer: self,
            file: usage.latest,
            bytes: 0,
            storing: false,
        }
    }
}

/// One file's share of the [`Buffer`], given back on drop.
struct Held<'a> {
    buffer: &'a Buffer,
    file: u64,
    bytes: usize,
    storing: bool,
}

impl Held<'_> {
    /// Waits until there is room for a file of which `received` bytes are here.
    async fn make_room(&mut self, received: usize) {
        if received <= self.bytes {
            return;
        }
        self.buffer.usage().waiting.insert(self.file);
        let mut standstill = false;
        loop {
            // Created before looking, so that no change is missed.
            let changed = self.buffer.changed.notified();
            if self.try_grow(received, standstill) {
                return;
            }
            standstill = tokio::time::timeout(STANDSTILL, changed).await.is_err();
        }
    }

    fn try_grow(&mut self, received: usize, standstill: bool) -> bool {
        let mut usage = self.buffer.usage();
        // Larger than any file so far: double, to wait rarely.
        let more = usage.largest.max(received * 2) - self.bytes;
        let room = usage.bytes + more <= self.buffer.limit
            || usage.bytes == self.bytes // the only file
            || (standstill && usage.storing == 0);
        if !room || usage.waiting.first() != Some(&self.file) {
            return false;
        }
        usage.waiting.pop_first();
        usage.bytes += more;
        self.bytes += more;
        self.buffer.changed.notify_waiters();
        true
    }

    /// The file is complete with `bytes`, and is stored until this is dropped.
    fn complete(&mut self, bytes: usize) {
        let mut usage = self.buffer.usage();
        usage.bytes -= self.bytes - bytes;
        usage.storing += 1;
        usage.largest = usage.largest.max(bytes);
        self.bytes = bytes;
        self.storing = true;
        self.buffer.changed.notify_waiters();
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let mut usage = self.buffer.usage();
        usage.bytes -= self.bytes;
        usage.storing -= usize::from(self.storing);
        usage.waiting.remove(&self.file);
        self.buffer.changed.notify_waiters();
    }
}

/// Reads one file, only as fast as the buffer has room: an upload that is not
/// read makes ffmpeg wait.
async fn receive<'a>(mut body: Incoming, buffer: &'a Buffer) -> Result<(Bytes, Held<'a>)> {
    let mut held = buffer.hold();
    let mut data = Vec::new();
    while let Some(frame) = body.frame().await {
        if let Ok(chunk) = frame?.into_data() {
            data.extend_from_slice(&chunk);
        }
        ensure!(data.len() <= MAX_FILE_BYTES, "file too large");
        // Only now: DASH opens files long before it writes them.
        held.make_room(data.len()).await;
    }
    held.complete(data.len());
    Ok((data.into(), held))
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
            let version = shared.versions.of(&key);
            // ffmpeg sends the file with chunked encoding (length unknown in
            // advance), and S3 wants the length up front: so collect this one
            // file, upload it, and only then answer ffmpeg.
            let (body, held) = match receive(req.into_body(), &shared.buffer).await {
                Ok(received) => received,
                Err(e) => {
                    record(&shared, &group, 0, Some(format!("receiving {key}: {e}")));
                    return Ok(reply(StatusCode::BAD_REQUEST, "could not read body"));
                }
            };
            let size = body.len() as u64;
            version.latest.fetch_max(held.file, Ordering::Relaxed);
            let _turn = version.storing.lock().await;
            if version.latest.load(Ordering::Relaxed) > held.file {
                debug!(%key, "skipped, a later version is here");
                return Ok(reply(StatusCode::CREATED, ""));
            }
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
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpStream;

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
    struct SlowSink {
        delay: Duration,
        files: Mutex<HashMap<String, Bytes>>,
        /// Bytes of the files being stored right now, and the most there were.
        storing: Mutex<(usize, usize)>,
    }

    impl SlowSink {
        fn new(delay: Duration) -> Arc<Self> {
            Arc::new(SlowSink {
                delay,
                files: Mutex::default(),
                storing: Mutex::default(),
            })
        }

        fn stored_bytes(&self) -> usize {
            self.files.lock().unwrap().values().map(Bytes::len).sum()
        }
    }

    impl Sink for SlowSink {
        fn put<'a>(&'a self, _: &'a str, key: &'a str, data: Bytes) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move {
                let size = data.len();
                {
                    let mut storing = self.storing.lock().unwrap();
                    storing.0 += size;
                    storing.1 = storing.1.max(storing.0);
                }
                tokio::time::sleep(self.delay).await;
                self.files.lock().unwrap().insert(key.to_string(), data);
                self.storing.lock().unwrap().0 -= size;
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

    /// What [`transcode_through_receiver`] saw.
    struct Received {
        files: HashMap<String, Bytes>,
        stats: Stats,
        /// Segments per stream.
        segments: u64,
        /// Bytes ffmpeg had written but the sink not stored when ffmpeg exited.
        left_at_exit: usize,
        /// The most bytes the sink was given at once.
        peak_storing: usize,
    }

    /// Transcodes a generated video (segments of 2 s, 2 renditions plus
    /// audio) through the receiver into a [`SlowSink`]. `TRANSCODER_TEST_INPUT`
    /// with the default ladder instead runs a real video, e.g. `sample.mp4`.
    async fn transcode_through_receiver(
        format: Format,
        seconds: u32,
        delay: Duration,
        buffer_bytes: usize,
    ) -> Received {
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
                        &format!(
                            "testsrc2=size=640x360:rate=24:duration={seconds},noise=alls=40:allf=t"
                        ),
                        "-f",
                        "lavfi",
                        "-i",
                        &format!("sine=duration={seconds}"),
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
        let sink = SlowSink::new(delay);
        let server = UploadServer::start(sink.clone(), "b".into(), buffer_bytes)
            .await
            .unwrap();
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
        let stored_at_exit = sink.stored_bytes();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        // ffmpeg has exited; wait until nothing more is stored.
        let mut stored = None;
        while stored != Some(sink.stored_bytes()) {
            stored = Some(sink.stored_bytes());
            tokio::time::sleep(delay * 3 + Duration::from_millis(200)).await;
        }
        let files = sink.files.lock().unwrap().clone();
        Received {
            files,
            stats: server.take_stats(&format!("t/{}", format.dir_name())),
            segments,
            left_at_exit: sink.stored_bytes() - stored_at_exit,
            peak_storing: sink.storing.lock().unwrap().1,
        }
    }

    /// Issue #17: ffmpeg closes its connections right after the last files,
    /// without waiting for the answers. Every file must still be stored, the
    /// last segment of every stream and the final manifest included.
    #[tokio::test(flavor = "multi_thread")]
    async fn dash_upload_keeps_the_last_files() {
        let received = transcode_through_receiver(Format::Dash, 5, DELAY, 64 * MIB).await;
        assert_dash_complete(&received);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hls_upload_keeps_the_last_files() {
        let received = transcode_through_receiver(Format::Hls, 5, DELAY, 64 * MIB).await;
        assert_hls_complete(&received);
    }

    /// Issue #22: storage slower than ffmpeg holds ffmpeg back instead of
    /// filling the memory, and no file is lost by it.
    #[tokio::test(flavor = "multi_thread")]
    async fn dash_is_held_back_by_slow_storage() {
        let slow = Duration::from_millis(600);
        let received = transcode_through_receiver(Format::Dash, 30, slow, 2 * MIB).await;
        assert_dash_complete(&received);
        assert_held_back(&received, 2 * MIB);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hls_is_held_back_by_slow_storage() {
        let slow = Duration::from_millis(600);
        let received = transcode_through_receiver(Format::Hls, 30, slow, 2 * MIB).await;
        assert_hls_complete(&received);
        assert_held_back(&received, 2 * MIB);
    }

    /// Opens an upload of `key` and sends the request headers.
    async fn open_put(server: &UploadServer, key: &str) -> TcpStream {
        let url = server.url_for(key);
        let (address, path) = url
            .strip_prefix("http://")
            .unwrap()
            .split_once('/')
            .unwrap();
        let mut stream = TcpStream::connect(address).await.unwrap();
        let head = format!("PUT /{path} HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n");
        stream.write_all(head.as_bytes()).await.unwrap();
        stream
    }

    async fn send_chunk(stream: &mut TcpStream, data: &[u8]) {
        let head = format!("{:x}\r\n", data.len());
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(data).await.unwrap();
        stream.write_all(b"\r\n").await.unwrap();
    }

    /// Ends the file and hangs up without waiting for the answer, like ffmpeg.
    async fn finish_put(mut stream: TcpStream) {
        stream.write_all(b"0\r\n\r\n").await.unwrap();
    }

    /// Waits until `count` files are stored.
    async fn wait_for_files(sink: &SlowSink, count: usize) {
        while sink.files.lock().unwrap().len() < count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// ffmpeg writes several streams in turn from one thread. If together they
    /// are larger than the buffer, none is complete when it is full: waiting
    /// for room would then wait forever.
    #[tokio::test(flavor = "multi_thread")]
    async fn unfinished_files_larger_than_the_buffer_do_not_block_each_other() {
        let sink = SlowSink::new(DELAY);
        let server = UploadServer::start(sink.clone(), "b".into(), MIB)
            .await
            .unwrap();
        let chunk = vec![7u8; 32 * 1024];
        tokio::time::timeout(Duration::from_secs(20), async {
            for round in 0..3 {
                let mut streams = Vec::new();
                for i in 0..4 {
                    streams.push(open_put(&server, &format!("t/dash/{round}-{i}")).await);
                }
                for _ in 0..32 {
                    for stream in &mut streams {
                        send_chunk(stream, &chunk).await;
                    }
                }
                for stream in streams {
                    finish_put(stream).await;
                }
            }
            wait_for_files(&sink, 12).await;
        })
        .await
        .expect("the uploads block each other");
        assert!(
            sink.files.lock().unwrap().values().all(|f| f.len() == MIB),
            "files are cut off"
        );
        assert_eq!(server.take_stats("t/dash").failed, 0);
    }

    /// Several ffmpeg runs at once: the room goes to a few files that finish
    /// and make room again, instead of a bit to every file, with none finished.
    #[tokio::test(flavor = "multi_thread")]
    async fn many_waiting_files_keep_the_storage_busy() {
        let sink = SlowSink::new(Duration::from_millis(300));
        let server = UploadServer::start(sink.clone(), "b".into(), MIB)
            .await
            .unwrap();
        // Keeps the storage busy, so that the others have to wait for room.
        let segment = vec![7u8; 400 * 1024];
        for i in 0..2 {
            let mut first = open_put(&server, &format!("t/hls/first-{i}")).await;
            send_chunk(&mut first, &segment).await;
            finish_put(first).await;
        }
        while sink.storing.lock().unwrap().0 < 2 * segment.len() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let started = std::time::Instant::now();
        for i in 0..40 {
            // Segments, and small files (manifests) in between.
            let size = if i % 2 == 0 { segment.len() } else { 1024 };
            let mut stream = open_put(&server, &format!("t/hls/{i}")).await;
            tokio::spawn(async move {
                send_chunk(&mut stream, &vec![7u8; size]).await;
                finish_put(stream).await;
            });
        }
        wait_for_files(&sink, 42).await;
        // 8 MB, about 2 segments (0.8 MB) per 300 ms: 3 s.
        assert!(
            started.elapsed() < Duration::from_secs(6),
            "took {:?}",
            started.elapsed()
        );
        assert!(sink.storing.lock().unwrap().1 <= MIB);
    }

    /// ffmpeg writes manifest.mpd again for every segment, the last two
    /// versions milliseconds apart.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_latest_version_of_a_file_is_stored_last() {
        /// Takes longer for "old" than for "new".
        #[derive(Default)]
        struct UnevenSink(Mutex<Vec<Bytes>>);
        impl Sink for UnevenSink {
            fn put<'a>(&'a self, _: &'a str, _: &'a str, data: Bytes) -> BoxFuture<'a, Result<()>> {
                Box::pin(async move {
                    let slow = data.as_ref() == b"old";
                    tokio::time::sleep(Duration::from_millis(if slow { 500 } else { 10 })).await;
                    self.0.lock().unwrap().push(data);
                    Ok(())
                })
            }
            fn delete<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<()>> {
                unreachable!()
            }
        }
        let sink = Arc::new(UnevenSink::default());
        let server = UploadServer::start(sink.clone(), "b".into(), MIB)
            .await
            .unwrap();
        for version in [b"old", b"mid", b"new"] {
            let mut stream = open_put(&server, "t/dash/manifest.mpd").await;
            send_chunk(&mut stream, version).await;
            finish_put(stream).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        while sink
            .0
            .lock()
            .unwrap()
            .last()
            .is_none_or(|last| last != "new")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(600)).await;
        // "mid" was outdated before its turn.
        assert_eq!(*sink.0.lock().unwrap(), ["old", "new"]);
    }

    /// A killed ffmpeg leaves its uploads unfinished.
    #[tokio::test(flavor = "multi_thread")]
    async fn broken_uploads_give_their_memory_back() {
        let sink = SlowSink::new(Duration::from_secs(1));
        let server = UploadServer::start(sink.clone(), "b".into(), MIB)
            .await
            .unwrap();
        for i in 0..4 {
            let mut broken = open_put(&server, &format!("broken/hls/{i}")).await;
            send_chunk(&mut broken, &vec![7u8; MIB / 4]).await;
        }
        while server
            .stats
            .lock()
            .unwrap()
            .get("broken/hls")
            .map(|s| s.failed)
            != Some(4)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        for i in 0..2 {
            let mut stream = open_put(&server, &format!("t/hls/{i}")).await;
            send_chunk(&mut stream, &vec![7u8; MIB / 4]).await;
            finish_put(stream).await;
        }
        tokio::time::timeout(Duration::from_secs(10), wait_for_files(&sink, 2))
            .await
            .expect("no room left");
        // Both fit, so both were stored at the same time.
        assert_eq!(sink.storing.lock().unwrap().1, MIB / 2);
    }

    const MIB: usize = 1024 * 1024;
    const DELAY: Duration = Duration::from_millis(100);

    fn assert_held_back(received: &Received, limit: usize) {
        let total: usize = received.files.values().map(Bytes::len).sum();
        assert!(total > 4 * limit, "only {total} bytes: proves nothing");
        assert!(
            received.peak_storing <= limit,
            "{} bytes held at once, limit {limit}",
            received.peak_storing
        );
        // Also outside the receiver: what it does not read must make ffmpeg
        // wait, not pile up in socket buffers.
        assert!(
            received.left_at_exit <= limit + limit / 4,
            "ffmpeg was {} bytes ahead of the storage, limit {limit}",
            received.left_at_exit
        );
    }

    fn assert_dash_complete(received: &Received) {
        let Received { files, stats, .. } = received;
        let streams = files.keys().filter(|k| k.contains("/init-stream")).count();
        let mut missing: Vec<String> = (0..streams.max(1))
            .flat_map(|stream| (1..=received.segments).map(move |n| (stream, n)))
            .map(|(stream, n)| format!("t/dash/chunk-stream{stream}-{n:05}.m4s"))
            .filter(|key| !files.contains_key(key))
            .collect();
        match files.get("t/dash/manifest.mpd") {
            Some(mpd) if String::from_utf8_lossy(mpd).contains(r#"type="static""#) => {}
            _ => missing.push("final manifest.mpd".into()),
        }
        assert!(missing.is_empty(), "not stored: {missing:?}, {stats:?}");
        assert_eq!(stats.failed, 0, "{stats:?}");
    }

    fn assert_hls_complete(received: &Received) {
        let Received { files, stats, .. } = received;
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
