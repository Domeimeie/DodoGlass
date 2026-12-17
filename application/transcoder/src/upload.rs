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
use std::io::{ErrorKind, Read};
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
use hyper_util::rt::{TokioIo, TokioTimer};
use socket2::SockRef;
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::time::Instant;
use tracing::{debug, warn};

use futures_util::future::BoxFuture;

use crate::storage::Storage;

/// Largest single file accepted. Segments are a few MB; this only guards
/// against something going badly wrong.
const MAX_FILE_BYTES: usize = 512 * 1024 * 1024;

/// The most read from a connection at once, and so before a file waits for room.
const CHUNK: usize = 64 * 1024;

/// How long a connection may take to send its request. ffmpeg sends it at once;
/// anything else that connects must not keep [`UploadServer::settle`] waiting.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a file waits for unfinished files to finish, see [`Buffer`].
const STANDSTILL: Duration = Duration::from_millis(100);

/// How long a file already on its way to the bucket may still take when its
/// attempt is aborted. Waiting is safer than cutting the request off at once:
/// the storage may carry it out all the same, at a moment nobody knows.
const ABORT_GRACE: Duration = if cfg!(test) {
    Duration::from_millis(200)
} else {
    Duration::from_secs(5)
};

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
    uploads: Arc<Uploads>,
    /// Asks the accept loop to accept every connection made so far.
    accept_all: mpsc::Sender<oneshot::Sender<Result<()>>>,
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
    uploads: Arc<Uploads>,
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
        let uploads = Arc::new(Uploads::default());
        let shared = Arc::new(Shared {
            storage,
            bucket: bucket.clone(),
            prefix: format!("/{token}/"),
            uploads: uploads.clone(),
            buffer: Arc::new(Buffer::new(buffer_bytes)),
            versions: Versions::default(),
        });

        let (accept_all, mut accept_requests) = mpsc::channel::<oneshot::Sender<Result<()>>>(1);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    accepted = listener.accept() => match accepted {
                        Ok((stream, _)) => serve(stream, &shared),
                        Err(e) => warn!(error = %e, "upload endpoint: accept failed"),
                    },
                    Some(done) = accept_requests.recv() => {
                        let _ = done.send(accept_waiting(&listener, &shared));
                    }
                }
            }
        });

        Ok(UploadServer {
            base_url: format!("http://127.0.0.1:{port}/{token}"),
            bucket,
            uploads,
            accept_all,
        })
    }

    /// The URL ffmpeg writes `key` to.
    pub fn url_for(&self, key: &str) -> String {
        format!("{}/{key}", self.base_url)
    }

    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    /// Starts an attempt: accepts uploads below `prefix` (`<task>/<format>`)
    /// until [`settle`](Self::settle) or [`abort`](Self::abort) ends it.
    pub fn open(&self, prefix: &str) {
        let group = Arc::default();
        self.uploads.lock().groups.insert(prefix.into(), group);
    }

    /// Gives an attempt up: once this returns, nothing of it is written any
    /// more, and its memory is free again. Other attempts are not affected.
    /// ffmpeg must have been killed; what it still sends is refused.
    ///
    /// Takes at most [`ABORT_GRACE`], or [`REQUEST_TIMEOUT`] if a connection
    /// does not say what it wants.
    pub async fn abort(&self, prefix: &str) {
        let group = self.uploads.lock().groups.remove(prefix);
        if let Some(group) = &group {
            group.aborted.send_replace(true);
        }
        // Read later, its last requests would count as the next attempt's.
        let last_connection = match self.accept_all().await {
            Ok(last_connection) => last_connection,
            Err(e) => {
                warn!(error = format!("{e:#}"), "aborting uploads");
                self.uploads.lock().connections
            }
        };
        loop {
            // Created before looking, so that no change is missed.
            let changed = self.uploads.changed.notified();
            let unread = self.uploads.lock().has_unread(last_connection);
            let running = group.as_ref().is_some_and(|g| g.lock().running > 0);
            if !unread && !running {
                return;
            }
            changed.await;
        }
    }

    /// Accepts every connection made so far; returns the number of the last.
    async fn accept_all(&self) -> Result<u64> {
        let (done, accepted) = oneshot::channel();
        self.accept_all.send(done).await?;
        accepted.await??;
        Ok(self.uploads.lock().connections)
    }

    /// To be called once ffmpeg has exited: waits until every file it uploaded
    /// below `prefix` (`<task>/<format>`) is stored or has failed, and returns
    /// the statistics. Fails if none of them gets there for `stall_timeout`.
    ///
    /// ffmpeg's last files can be anywhere between its exit and the bucket. Its
    /// connections are all made, so: accept those still waiting for that, let
    /// each say (in its request) which run it belongs to, then wait for those
    /// of this one. Uploads of other runs are not waited for.
    pub async fn settle(&self, prefix: &str, stall_timeout: Duration) -> Result<Stats> {
        let last_connection = self.accept_all().await?;

        let mut finished = 0;
        let mut deadline = Instant::now() + stall_timeout;
        loop {
            // Created before looking, so that no change is missed.
            let changed = self.uploads.changed.notified();
            {
                let mut tracked = self.uploads.lock();
                let unread = tracked.has_unread(last_connection);
                let group = tracked.groups.get(prefix).cloned().unwrap_or_default();
                let group = group.lock();
                if !unread && group.running == 0 {
                    tracked.groups.remove(prefix);
                    return Ok(group.stats.clone());
                }
                if group.finished > finished {
                    finished = group.finished;
                    deadline = Instant::now() + stall_timeout;
                }
            }
            ensure!(
                tokio::time::timeout_at(deadline, changed).await.is_ok(),
                "no progress storing the output for {} s",
                stall_timeout.as_secs_f64()
            );
        }
    }
}

/// Serves one connection in a task of its own.
fn serve(stream: TcpStream, shared: &Arc<Shared>) {
    let unread = Mutex::new(Some(Unread::new(&shared.uploads)));
    let shared = shared.clone();
    tokio::spawn(async move {
        let service = service_fn(move |req| {
            let unread = unread.lock().expect("unread lock poisoned").take();
            handle(req, shared.clone(), unread)
        });
        // One file per connection (-http_persistent 0). ffmpeg
        // closes its side right after the body, without waiting
        // for the answer: half_close keeps the request running
        // instead of dropping it (and the file) on that EOF.
        if let Err(e) = http1::Builder::new()
            .half_close(true)
            .timer(TokioTimer::new())
            .header_read_timeout(REQUEST_TIMEOUT)
            .max_buf_size(CHUNK)
            .serve_connection(TokioIo::new(stream), service)
            .await
        {
            debug!(error = %e, "upload connection ended");
        }
    });
}

/// Accepts every connection that is waiting for it. Asks the kernel directly:
/// tokio's `accept` can still say "none" when one has just arrived.
fn accept_waiting(listener: &TcpListener, shared: &Arc<Shared>) -> Result<()> {
    loop {
        match SockRef::from(listener).accept() {
            Ok((socket, _)) => {
                socket.set_nonblocking(true)?;
                serve(TcpStream::from_std(socket.into())?, shared);
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e).context("cannot accept the last uploads"),
        }
    }
}

/// What is under way, so that [`UploadServer::settle`] can wait for it.
#[derive(Default)]
struct Uploads {
    tracked: Mutex<Tracked>,
    /// `tracked` or one of its groups changed: those waiting look again.
    changed: Notify,
}

#[derive(Default)]
struct Tracked {
    /// The attempts under way, by `<task>/<format>`.
    groups: HashMap<String, Arc<Group>>,
    /// Number of the latest connection.
    connections: u64,
    /// Connections whose request is not read yet: they may belong to any run.
    unread: BTreeSet<u64>,
}

impl Tracked {
    /// Whether a connection up to number `last` has not sent its request yet.
    fn has_unread(&self, last: u64) -> bool {
        self.unread.range(..=last).next().is_some()
    }
}

/// The uploads of one attempt (ffmpeg run).
#[derive(Default)]
struct Group {
    counts: Mutex<Counts>,
    aborted: watch::Sender<bool>,
}

impl Group {
    fn lock(&self) -> MutexGuard<'_, Counts> {
        self.counts.lock().expect("group lock poisoned")
    }

    /// What `work` returns, or `None` if it isn't done `grace` after the
    /// attempt was aborted.
    async fn unless_aborted<T>(&self, grace: Duration, work: impl Future<Output = T>) -> Option<T> {
        let mut aborted = self.aborted.subscribe();
        let cut_off = async {
            let _ = aborted.wait_for(|aborted| *aborted).await;
            if !grace.is_zero() {
                tokio::time::sleep(grace).await;
            }
        };
        tokio::select! {
            biased;
            () = cut_off => None,
            result = work => Some(result),
        }
    }
}

#[derive(Default)]
struct Counts {
    running: usize,
    /// Uploads that ended in any way.
    finished: u64,
    stats: Stats,
}

impl Uploads {
    fn lock(&self) -> MutexGuard<'_, Tracked> {
        self.tracked.lock().expect("uploads lock poisoned")
    }

    /// `None` if `key` belongs to no attempt under way.
    fn begin(&self, key: &str) -> Option<Upload<'_>> {
        let tracked = self.lock();
        let group = tracked.groups.get(&stats_group(key))?.clone();
        group.lock().running += 1;
        Some(Upload {
            uploads: self,
            group,
            result: Err(format!("{key}: connection lost")),
        })
    }
}

/// A connection whose request is not read yet; dropped once it is (or the
/// connection ended without one).
struct Unread {
    uploads: Arc<Uploads>,
    connection: u64,
}

impl Unread {
    fn new(uploads: &Arc<Uploads>) -> Self {
        let mut tracked = uploads.lock();
        tracked.connections += 1;
        let connection = tracked.connections;
        tracked.unread.insert(connection);
        Unread {
            uploads: uploads.clone(),
            connection,
        }
    }
}

impl Drop for Unread {
    fn drop(&mut self) {
        self.uploads.lock().unread.remove(&self.connection);
        self.uploads.changed.notify_waiters();
    }
}

/// One file on its way (or a delete), from the request to the answer. Counted on drop, so
/// that none is forgotten, whatever becomes of its connection.
struct Upload<'a> {
    uploads: &'a Uploads,
    group: Arc<Group>,
    /// The bytes stored (`None`: nothing to store), or what went wrong.
    result: Result<Option<u64>, String>,
}

impl Drop for Upload<'_> {
    fn drop(&mut self) {
        let mut group = self.group.lock();
        group.running -= 1;
        group.finished += 1;
        match &mut self.result {
            Ok(Some(bytes)) => {
                group.stats.files += 1;
                group.stats.bytes += *bytes;
            }
            Ok(None) => {}
            Err(e) => {
                group.stats.failed += 1;
                group.stats.last_error = Some(std::mem::take(e));
            }
        }
        self.uploads.changed.notify_waiters();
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

async fn handle(
    req: Request<Incoming>,
    shared: Arc<Shared>,
    unread: Option<Unread>,
) -> Result<Reply, Infallible> {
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

    if ![Method::PUT, Method::POST, Method::DELETE].contains(req.method()) {
        return Ok(reply(StatusCode::METHOD_NOT_ALLOWED, ""));
    }
    let Some(mut upload) = shared.uploads.begin(&key) else {
        return Ok(reply(StatusCode::GONE, "this attempt has ended"));
    };
    drop(unread); // only now, so that it is never missing from both
    let group = upload.group.clone();

    // The DASH muxer may remove segments it no longer lists.
    if req.method() == Method::DELETE {
        upload.result = Ok(None);
        let delete = shared.storage.delete(&shared.bucket, &key);
        return Ok(match group.unless_aborted(ABORT_GRACE, delete).await {
            Some(Ok(())) => {
                debug!(%key, "deleted");
                reply(StatusCode::NO_CONTENT, "")
            }
            Some(Err(e)) => {
                warn!(%key, error = format!("{e:#}"), "delete failed");
                reply(StatusCode::BAD_GATEWAY, "delete failed")
            }
            None => aborted(&key),
        });
    }

    let version = shared.versions.of(&key);
    // ffmpeg sends the file with chunked encoding (length unknown in
    // advance), and S3 wants the length up front: so collect this one
    // file, upload it, and only then answer ffmpeg.
    let received = async {
        let (body, held) = receive(req.into_body(), &shared.buffer).await?;
        version.latest.fetch_max(held.file, Ordering::Relaxed);
        let turn = version.storing.lock().await;
        anyhow::Ok((body, held, turn))
    };
    let (body, held, _turn) = match group.unless_aborted(Duration::ZERO, received).await {
        Some(Ok(received)) => received,
        Some(Err(e)) => {
            upload.result = Err(format!("receiving {key}: {e}"));
            return Ok(reply(StatusCode::BAD_REQUEST, "could not read body"));
        }
        None => return Ok(aborted(&key)),
    };
    if version.latest.load(Ordering::Relaxed) > held.file {
        debug!(%key, "skipped, a later version is here");
        upload.result = Ok(None);
        return Ok(reply(StatusCode::CREATED, ""));
    }
    let size = body.len() as u64;
    let put = shared.storage.put(&shared.bucket, &key, body);
    Ok(match group.unless_aborted(ABORT_GRACE, put).await {
        Some(Ok(())) => {
            debug!(%key, size, "uploaded");
            upload.result = Ok(Some(size));
            reply(StatusCode::CREATED, "")
        }
        Some(Err(e)) => {
            let e = format!("{e:#}");
            warn!(%key, error = %e, "upload failed");
            upload.result = Err(e);
            reply(StatusCode::BAD_GATEWAY, "upload to storage failed")
        }
        None => aborted(&key),
    })
}

fn aborted(key: &str) -> Reply {
    debug!(%key, "aborted with its attempt");
    reply(StatusCode::GONE, "this attempt was given up")
}

/// "task/hls/720p/seg_001.ts" -> "task/hls": statistics are kept per job.
fn stats_group(key: &str) -> String {
    key.splitn(3, '/').take(2).collect::<Vec<_>>().join("/")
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
        let prefix = format!("t/{}", format.dir_name());
        server.open(&prefix);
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

        let stats = server.settle(&prefix, STALL).await.unwrap();
        let files = sink.files.lock().unwrap().clone();
        Received {
            files,
            stats,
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
        let server = start(sink.clone(), &["t/dash"]).await;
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
        assert_eq!(server.settle("t/dash", STALL).await.unwrap().failed, 0);
    }

    /// Several ffmpeg runs at once: the room goes to a few files that finish
    /// and make room again, instead of a bit to every file, with none finished.
    #[tokio::test(flavor = "multi_thread")]
    async fn many_waiting_files_keep_the_storage_busy() {
        let sink = SlowSink::new(Duration::from_millis(300));
        let server = start(sink.clone(), &["t/hls"]).await;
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
        let server = start(sink.clone(), &["t/dash"]).await;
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
        let server = start(sink.clone(), &["broken/hls", "t/hls"]).await;
        for i in 0..4 {
            let mut broken = open_put(&server, &format!("broken/hls/{i}")).await;
            send_chunk(&mut broken, &vec![7u8; MIB / 4]).await;
        }
        let broken = server.settle("broken/hls", STALL).await.unwrap();
        assert_eq!(broken.failed, 4);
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

    /// Uploads a file of one byte without giving the receiver (on the same
    /// thread) a chance to run: ffmpeg has sent it and exited, but the
    /// connection is not even accepted.
    fn put_and_exit(server: &UploadServer, key: &str) {
        use std::io::Write;
        let url = server.url_for(key);
        let (address, path) = url
            .strip_prefix("http://")
            .unwrap()
            .split_once('/')
            .unwrap();
        let mut stream = std::net::TcpStream::connect(address).unwrap();
        write!(
            stream,
            "PUT /{path} HTTP/1.1\r\nHost: x\r\nContent-Length: 1\r\n\r\nx"
        )
        .unwrap();
    }

    #[tokio::test]
    async fn settling_waits_for_files_not_even_accepted() {
        let sink = SlowSink::new(DELAY);
        let server = start(sink.clone(), &["t/hls"]).await;
        for i in 0..50 {
            put_and_exit(&server, &format!("t/hls/{i}"));
        }

        let stats = server.settle("t/hls", STALL).await.unwrap();

        assert_eq!((stats.files, stats.failed), (50, 0));
        assert_eq!(sink.files.lock().unwrap().len(), 50);
    }

    /// Stores at once, except below "hangs": never.
    struct MoodySink;

    impl Sink for MoodySink {
        fn put<'a>(&'a self, _: &'a str, key: &'a str, _: Bytes) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move {
                if key.starts_with("hangs") {
                    std::future::pending::<()>().await;
                }
                Ok(())
            })
        }
        fn delete<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<()>> {
            unreachable!()
        }
    }

    /// A receiver with these attempts under way.
    async fn start(sink: Arc<dyn Sink>, attempts: &[&str]) -> UploadServer {
        let server = UploadServer::start(sink, "b".into(), MIB).await.unwrap();
        for prefix in attempts {
            server.open(prefix);
        }
        server
    }

    // `start_paused`: the clock jumps ahead while everything waits.

    #[tokio::test(start_paused = true)]
    async fn settling_does_not_wait_for_other_runs() {
        let server = start(Arc::new(MoodySink), &["hangs/hls", "t/dash", "t/hls"]).await;
        put_and_exit(&server, "hangs/hls/1");
        put_and_exit(&server, "t/dash/1");
        put_and_exit(&server, "t/hls/1");

        assert_eq!(server.settle("t/hls", STALL).await.unwrap().files, 1);
        assert_eq!(server.settle("t/dash", STALL).await.unwrap().files, 1);
    }

    /// Nobody can tell which run it belongs to, but ffmpeg never does this.
    #[tokio::test(start_paused = true)]
    async fn settling_gives_up_on_a_connection_that_never_asks_for_anything() {
        let server = start(Arc::new(MoodySink), &["t/hls"]).await;
        let address = server.base_url.split('/').nth(2).unwrap();
        let _silent = std::net::TcpStream::connect(address).unwrap();
        put_and_exit(&server, "t/hls/1");

        assert_eq!(server.settle("t/hls", STALL).await.unwrap().files, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn settling_fails_once_nothing_is_stored_for_the_stall_timeout() {
        let server = start(Arc::new(MoodySink), &["hangs/hls"]).await;
        put_and_exit(&server, "hangs/hls/1");

        let started = Instant::now();
        let error = server.settle("hangs/hls", STALL).await.unwrap_err();

        assert!(error.to_string().contains("no progress storing"), "{error}");
        assert_eq!(started.elapsed().as_secs(), STALL.as_secs());
    }

    #[tokio::test(start_paused = true)]
    async fn settling_waits_as_long_as_files_keep_being_stored() {
        let server = start(SlowSink::new(STALL * 3 / 4), &["t/dash"]).await;
        // The second waits for the first.
        put_and_exit(&server, "t/dash/manifest.mpd");
        let uploads = server.uploads.clone();
        while uploads.lock().groups["t/dash"].lock().running == 0 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        put_and_exit(&server, "t/dash/manifest.mpd");

        assert_eq!(server.settle("t/dash", STALL).await.unwrap().files, 2);
    }

    /// Issue #31, wherever the file is when its attempt is given up.
    #[tokio::test(start_paused = true)]
    async fn nothing_of_an_aborted_attempt_is_stored_any_more() {
        let sink = SlowSink::new(STALL);
        let server = start(sink.clone(), &["t/dash"]).await;
        put_and_exit(&server, "t/dash/manifest.mpd");
        while sink.storing.lock().unwrap().0 == 0 {
            tokio::task::yield_now().await;
        }
        put_and_exit(&server, "t/dash/manifest.mpd"); // waits for its turn
        let mut unfinished = open_put(&server, "t/dash/1").await;
        send_chunk(&mut unfinished, b"x").await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        put_and_exit(&server, "t/dash/2"); // not even accepted

        let started = Instant::now();
        server.abort("t/dash").await;
        assert!(started.elapsed() < ABORT_GRACE * 2);
        put_and_exit(&server, "t/dash/3"); // from an ffmpeg slow to die
        tokio::time::sleep(STALL * 3).await;

        assert!(sink.files.lock().unwrap().is_empty());
        // The next attempt starts from zero.
        server.open("t/dash");
        put_and_exit(&server, "t/dash/manifest.mpd");
        let stats = server.settle("t/dash", STALL * 2).await.unwrap();
        assert_eq!((stats.files, stats.failed), (1, 0));
    }

    /// Cut off, the storage might still carry it out later.
    #[tokio::test(start_paused = true)]
    async fn aborting_waits_a_moment_for_a_file_on_its_way_to_the_bucket() {
        let sink = SlowSink::new(ABORT_GRACE / 2);
        let server = start(sink.clone(), &["t/hls"]).await;
        put_and_exit(&server, "t/hls/1");
        while sink.storing.lock().unwrap().0 == 0 {
            tokio::task::yield_now().await;
        }

        server.abort("t/hls").await;

        assert_eq!(sink.files.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn aborting_leaves_other_attempts_alone() {
        let sink = SlowSink::new(STALL / 2);
        let server = start(sink.clone(), &["t/hls", "t/dash", "u/hls"]).await;
        for key in ["t/hls/1", "t/dash/1", "u/hls/1"] {
            put_and_exit(&server, key);
        }
        while sink.storing.lock().unwrap().0 < 3 {
            tokio::task::yield_now().await;
        }

        server.abort("t/hls").await;

        for other in ["t/dash", "u/hls"] {
            let stats = server.settle(other, STALL).await.unwrap();
            assert_eq!((stats.files, stats.failed), (1, 0), "{other}");
        }
        assert!(!sink.files.lock().unwrap().contains_key("t/hls/1"));
    }

    #[tokio::test(start_paused = true)]
    async fn aborted_uploads_give_their_memory_back() {
        let sink = SlowSink::new(STALL);
        let server = start(sink.clone(), &["t/hls", "u/hls"]).await;
        let upload = async |key: String| {
            let mut stream = open_put(&server, &key).await;
            send_chunk(&mut stream, &vec![7u8; MIB / 2]).await;
            finish_put(stream).await;
        };
        // Two being stored fill the buffer.
        for i in 0..2 {
            upload(format!("t/hls/{i}")).await;
        }
        while sink.storing.lock().unwrap().0 < MIB {
            tokio::task::yield_now().await;
        }
        server.abort("t/hls").await;

        let started = Instant::now();
        for i in 0..2 {
            upload(format!("u/hls/{i}")).await;
        }
        let stats = server.settle("u/hls", STALL * 2).await.unwrap();

        assert_eq!(stats.files, 2);
        // Both at once, without waiting for room.
        assert!(started.elapsed() < STALL * 3 / 2);
    }

    /// Reset while the file is being stored: it may be lost, not unnoticed.
    #[tokio::test(start_paused = true)]
    async fn a_file_whose_connection_is_reset_is_stored_or_counts_as_failed() {
        let sink = SlowSink::new(DELAY);
        let server = start(sink.clone(), &["t/hls"]).await;
        let mut stream = open_put(&server, "t/hls/1").await;
        send_chunk(&mut stream, b"x").await;
        stream.write_all(b"0\r\n\r\n").await.unwrap();
        while sink.storing.lock().unwrap().0 == 0 {
            tokio::task::yield_now().await;
        }
        SockRef::from(&stream)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(stream);

        let stats = server.settle("t/hls", STALL).await.unwrap();

        let stored = sink.files.lock().unwrap().len() as u64;
        assert_eq!((stats.files, stats.failed), (stored, 1 - stored));
    }

    const MIB: usize = 1024 * 1024;
    const DELAY: Duration = Duration::from_millis(100);
    const STALL: Duration = Duration::from_secs(20);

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
