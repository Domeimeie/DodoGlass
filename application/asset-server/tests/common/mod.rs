//! The test harness: the whole asset server in-process, driven through its
//! HTTP API. See "Writing a scenario test" in the README.
//!
//! The ports are replaced by in-memory versions:
//! - broker messages (uploads on `dodoglass/ingest`, job events on
//!   `dodoglass/jobs`, worker registrations and last wills) come from
//!   [`InMemoryBroker`], fed by [`TestApp::upload`], [`TestApp::accept`],
//!   [`TestApp::complete`], [`TestApp::fail`], [`TestApp::worker_gone`];
//! - restarts published on `dodoglass/transcode` are recorded
//!   ([`TestApp::published_tasks`]);
//! - the `ingest`, `final` and `assets` buckets are `object_store` in memory;
//! - the clock is a [`FakeClock`] the test moves forward;
//! - TMDB is a [`FakeTmdb`] (`tmdb.rs`), empty until the test adds Movies;
//! - SQLite runs in memory, with the real migrations.
//!
//! Nothing runs on a timer: reconcile happens when the test calls
//! [`TestApp::reconcile`] (or at [`TestApp::restart`], like at a real startup),
//! the TMDB queue is worked off when it calls [`TestApp::drain_tmdb_queue`]
//! (new entries are queued as they are placed, due retries when it drains),
//! a rating sweep queues the stale Ratings when it calls
//! [`TestApp::sweep_ratings`]. Or the test starts the real background worker
//! ([`TestApp::spawn_tmdb_worker`]) and waits with [`TestApp::until_idle`].

#![allow(dead_code)] // each test file uses a different part of the harness

mod ingest;
pub mod tmdb;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use asset_server::app::{App, Config};
use asset_server::ports::broker::{BrokerSender, InMemoryBroker, RecordedTasks, Source};
use asset_server::ports::clock::{Clock, FakeClock};
use asset_server::ports::storage::Buckets;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures_util::StreamExt;
use http_body_util::BodyExt;
use object_store::memory::InMemory;
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt, PutPayload};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tower::ServiceExt;

use ingest::Ingest;
use tmdb::FakeTmdb;

/// A real event RustFS published (for an upload of `sample.mp4` to `ingest`).
const RUSTFS_EVENT: &str = include_str!("../../../transcoder/tests/fixtures/rustfs-event.json");

/// The worker [`TestApp::finish_transcode`] runs on.
pub const WORKER: &str = "transcoder-1";

/// How long [`TestApp::until_idle`] waits (real time) before it fails.
const IDLE_WITHIN: Duration = Duration::from_secs(10);

pub struct TestApp {
    app: App,
    router: Router,
    pub buckets: Buckets,
    pub clock: Arc<FakeClock>,
    pub tmdb: Arc<FakeTmdb>,
    config: Config,
    broker: BrokerSender,
    tasks: Arc<RecordedTasks>,
    listener: JoinHandle<()>,
    /// The background TMDB worker, once [`TestApp::spawn_tmdb_worker`] ran.
    worker: Mutex<Option<JoinHandle<()>>>,
    /// The latest upload of each key.
    uploads: Uploads,
    /// When each registered worker's process started.
    started: Mutex<HashMap<String, i64>>,
}

type Uploads = Arc<Mutex<HashMap<String, Upload>>>;

#[derive(Clone)]
struct Upload {
    content: Vec<u8>,
    etag: String,
    event: Vec<u8>,
}

impl TestApp {
    /// A fresh asset server with an empty catalogue and empty buckets.
    pub async fn start() -> Self {
        Self::start_with(|_| {}).await
    }

    /// As [`start`](Self::start), with settings changed by `configure`
    /// (e.g. `|config| config.tmdb_concurrency = 1`).
    pub async fn start_with(configure: impl FnOnce(&mut Config)) -> Self {
        static NEXT_DB: AtomicU64 = AtomicU64::new(0);
        // A named in-memory database, so that a restart can open it again.
        let database = format!(
            "file:asset-server-test-{}-{}?mode=memory&cache=shared",
            std::process::id(),
            NEXT_DB.fetch_add(1, Ordering::Relaxed)
        );
        let buckets = Buckets {
            ingest: Arc::new(Ingest::default()),
            final_: Arc::new(InMemory::new()),
            assets: Arc::new(InMemory::new()),
        };
        let mut config = Config {
            database,
            ..Config::default()
        };
        configure(&mut config);
        let clock = Arc::new(FakeClock::default());
        let tmdb = Arc::new(FakeTmdb::new(clock.clone()));
        let tasks = Arc::new(RecordedTasks::default());
        Self::start_on(config, buckets, clock, tmdb, tasks, Default::default()).await
    }

    async fn start_on(
        config: Config,
        buckets: Buckets,
        clock: Arc<FakeClock>,
        tmdb: Arc<FakeTmdb>,
        tasks: Arc<RecordedTasks>,
        uploads: Uploads,
    ) -> Self {
        let app = App::start(
            config.clone(),
            buckets.clone(),
            clock.clone(),
            tmdb.clone(),
            tasks.clone(),
        )
        .await
        .expect("the asset server starts");
        let (broker, source) = InMemoryBroker::new();
        let listener = app.spawn_job_listener(source);
        broker.send(Source::Connected, Vec::new()).await;
        TestApp {
            broker,
            listener,
            worker: Mutex::new(None),
            started: Mutex::default(),
            tasks,
            uploads,
            router: app.router(),
            app,
            buckets,
            clock,
            tmdb,
            config,
        }
    }

    /// Stops the asset server and starts it again on the same database and
    /// buckets: the startup reconcile runs.
    pub async fn restart(self) -> Self {
        let TestApp {
            app,
            buckets,
            clock,
            tmdb,
            config,
            listener,
            worker,
            tasks,
            uploads,
            ..
        } = self;
        listener.abort();
        if let Some(worker) = worker.into_inner().unwrap() {
            worker.abort();
        }
        // Keep the in-memory database alive while the old app goes away.
        let keep = app.database();
        drop(app);
        let restarted = Self::start_on(config, buckets, clock, tmdb, tasks, uploads).await;
        drop(keep);
        restarted
    }

    // --- inputs -----------------------------------------------------------

    /// A transcoder runs the whole way for `key`: the upload, `accepted` on
    /// [`WORKER`], the output in `final`, `completed`. Returns once the asset
    /// server has handled (acknowledged) each message.
    pub async fn finish_transcode(&self, key: &str) {
        self.upload(key).await;
        self.accept(key, WORKER).await;
        self.complete(key, WORKER).await;
    }

    /// `key` is uploaded again and a transcoder starts on the new version: it
    /// removes the old output first, so the output is incomplete until
    /// [`complete`](Self::complete) (or [`finish_transcode`](Self::finish_transcode)).
    pub async fn start_retranscode(&self, key: &str) {
        self.upload(key).await;
        self.accept(key, WORKER).await;
        let id = dodoglass_ids::task_id_from_key(key);
        self.delete_prefix(&self.buckets.final_, &format!("{id}/"))
            .await;
    }

    /// A new version of `key` lands in `ingest`, and RustFS's event for it
    /// goes to the asset server. Returns its eTag.
    pub async fn upload(&self, key: &str) -> String {
        static CONTENT: AtomicU64 = AtomicU64::new(0);
        let content = format!("video {}", CONTENT.fetch_add(1, Ordering::Relaxed));
        self.upload_content(key, content.into_bytes()).await
    }

    /// The same file as the latest upload of `key` is uploaded to it again:
    /// the same eTag, but a new event. Advance the clock first.
    pub async fn upload_same(&self, key: &str) -> String {
        let content = self.latest_upload(key).content;
        self.upload_content(key, content).await
    }

    async fn upload_content(&self, key: &str, content: Vec<u8>) -> String {
        let etag = self.put_upload(key, content).await;
        self.redeliver_upload(key).await;
        etag
    }

    /// `key` lands in `ingest`, but its event has not arrived (yet): it does
    /// with [`redeliver_upload`](Self::redeliver_upload).
    pub async fn upload_without_event(&self, key: &str) {
        self.put_upload(key, b"a video without an event".to_vec())
            .await;
    }

    async fn put_upload(&self, key: &str, content: Vec<u8>) -> String {
        self.put(&self.buckets.ingest, key, &content).await;
        let path = Path::parse(key).unwrap();
        let etag = self.buckets.ingest.head(&path).await.unwrap().e_tag;
        // Events carry the eTag without the quotes S3 puts around it.
        let etag = etag.unwrap().trim_matches('"').to_string();
        let upload = Upload {
            content,
            etag: etag.clone(),
            event: ingest_event(key, &etag, self.clock.now_ms()),
        };
        self.uploads.lock().unwrap().insert(key.into(), upload);
        etag
    }

    /// RustFS's event for the latest upload of `key` arrives (again).
    pub async fn redeliver_upload(&self, key: &str) {
        self.send(Source::Ingest, self.latest_upload(key).event)
            .await;
    }

    fn latest_upload(&self, key: &str) -> Upload {
        self.uploads.lock().unwrap()[key].clone()
    }

    /// `worker` publishes `accepted` for the latest upload of `key`.
    pub async fn accept(&self, key: &str, worker: &str) {
        self.send_job_event(self.job_event(key, worker, json!({"event": "accepted"})))
            .await;
    }

    /// `worker` finishes `key`: its output appears in `final`, `completed`
    /// goes out, and the transcoder deletes the input.
    pub async fn complete(&self, key: &str, worker: &str) {
        let id = dodoglass_ids::task_id_from_key(key);
        for file in ["hls/master.m3u8", "dash/manifest.mpd"] {
            self.put(&self.buckets.final_, &format!("{id}/{file}"), b"manifest")
                .await;
        }
        let completed = json!({
            "event": "completed",
            "manifests": {
                "hls": format!("{id}/hls/master.m3u8"),
                "dash": format!("{id}/dash/manifest.mpd"),
            },
        });
        self.send_job_event(self.job_event(key, worker, completed))
            .await;
        let _ = self.buckets.ingest.delete(&Path::parse(key).unwrap()).await;
    }

    /// `key` disappears from `ingest` (deleted by someone), without an event.
    pub async fn remove_upload(&self, key: &str) {
        self.buckets
            .ingest
            .delete(&Path::parse(key).unwrap())
            .await
            .unwrap();
    }

    /// `worker`'s attempt at `key` fails with `error`.
    pub async fn fail(&self, key: &str, worker: &str, error: &str) {
        let failed = json!({"event": "failed", "error": error});
        self.send_job_event(self.job_event(key, worker, failed))
            .await;
    }

    /// `worker`'s registration is cleared: its last will (or its own
    /// unregistering), an empty retained message.
    pub async fn worker_gone(&self, worker: &str) {
        self.send(Source::Worker(worker.into()), Vec::new()).await;
    }

    /// `worker` registers with `slots` (or the broker delivers its retained
    /// registration). It started now, unless it was registered before.
    pub async fn register(&self, worker: &str, slots: usize) {
        let now = self.clock.now_ms();
        let started_ms = *self
            .started
            .lock()
            .unwrap()
            .entry(worker.into())
            .or_insert(now);
        let registration = json!({
            "id": worker, "pid": 1, "slots": slots, "started_ms": started_ms, "version": "0.1.0",
        });
        self.send(
            Source::Worker(worker.into()),
            serde_json::to_vec(&registration).unwrap(),
        )
        .await;
    }

    /// `worker`'s process ends without a last will: registering again under
    /// the same name, it is a new process.
    pub fn kill_silently(&self, worker: &str) {
        self.started.lock().unwrap().remove(worker);
    }

    /// The broker goes down and comes back, having forgotten every
    /// registration. No last will is sent.
    pub async fn restart_broker(&self) {
        self.send(Source::Disconnected, Vec::new()).await;
        self.send(Source::Connected, Vec::new()).await;
    }

    /// One check that the open jobs are still backed by something, as the
    /// periodic one in production.
    pub async fn check_jobs(&self) {
        self.app.check_jobs().await.expect("job check");
    }

    /// Lets `by` pass with a check every minute.
    pub async fn check_jobs_for(&self, by: Duration) {
        let minute = Duration::from_secs(60);
        for _ in 0..by.as_secs() / 60 {
            self.advance(minute);
            self.check_jobs().await;
        }
    }

    /// A job event for the latest upload of `key`, with `event`'s fields.
    pub fn job_event(&self, key: &str, worker: &str, event: Value) -> Value {
        let etag = self.latest_upload(key).etag;
        let mut message = json!({
            "task": dodoglass_ids::task_id_from_key(key),
            "worker": worker,
            "input": {"bucket": "ingest", "key": key, "etag": etag},
            "time_ms": self.clock.now_ms(),
        });
        message
            .as_object_mut()
            .unwrap()
            .extend(event.as_object().unwrap().clone());
        message
    }

    /// Any message on `dodoglass/jobs`.
    pub async fn send_job_event(&self, event: Value) {
        self.send(Source::Jobs, serde_json::to_vec(&event).unwrap())
            .await;
    }

    /// Any message from the broker; returns once the asset server has
    /// handled (acknowledged) it.
    pub async fn send(&self, source: Source, payload: Vec<u8>) {
        self.broker.send(source, payload).await;
    }

    /// The tasks published on `dodoglass/transcode` so far, as JSON.
    pub fn published_tasks(&self) -> Vec<Value> {
        self.tasks
            .all()
            .iter()
            .map(|t| serde_json::to_value(t).unwrap())
            .collect()
    }

    /// The output of `key` disappears from `final` and a reconcile notices:
    /// its Media file is Missing (no Ready one left: its entry is Hidden).
    pub async fn lose_output(&self, key: &str) {
        let id = dodoglass_ids::task_id_from_key(key);
        self.delete_prefix(&self.buckets.final_, &format!("{id}/"))
            .await;
        self.reconcile().await;
    }

    /// Deletes everything under `prefix` (e.g. `<id>/`) in `bucket`.
    pub async fn delete_prefix(&self, bucket: &Arc<dyn ObjectStore>, prefix: &str) {
        let prefix = Path::parse(prefix).unwrap();
        let objects: Vec<_> = bucket.list(Some(&prefix)).collect().await;
        for object in objects {
            bucket.delete(&object.unwrap().location).await.unwrap();
        }
    }

    pub async fn put(&self, bucket: &Arc<dyn ObjectStore>, key: &str, content: &[u8]) {
        bucket
            .put(
                &Path::parse(key).unwrap(),
                PutPayload::from(content.to_vec()),
            )
            .await
            .unwrap();
    }

    /// One reconcile pass, as the periodic one in production.
    pub async fn reconcile(&self) {
        self.app.reconcile().await.expect("reconcile");
    }

    /// Works off the TMDB queue until it is empty: new entries, retries that
    /// are due (by the fake clock) and queued Ratings, through the rate
    /// limiter. Its waits move the fake clock instead of taking real time.
    pub async fn drain_tmdb_queue(&self) {
        self.app.drain_tmdb_queue().await.expect("TMDB queue");
    }

    /// Starts the TMDB queue's background worker, as `serve` does: from now
    /// on it works off whatever is queued, without
    /// [`drain_tmdb_queue`](Self::drain_tmdb_queue). Wait for it with
    /// [`until_idle`](Self::until_idle).
    pub fn spawn_tmdb_worker(&self) {
        *self.worker.lock().unwrap() = Some(self.app.spawn_tmdb_worker());
    }

    /// Waits until every task of the asset server waits for something only
    /// the test can give (a message, a held TMDB request): e.g. the
    /// background worker has worked off the queue. Needs
    /// `#[tokio::test(start_paused = true)]`: tokio's clock then moves only
    /// when nothing is left to run (on the blocking pool, where the
    /// database runs, neither), so this returns without real time passing.
    ///
    /// Panics if the asset server is still busy after [`IDLE_WITHIN`].
    pub async fn until_idle(&self) {
        self.until_idle_within(IDLE_WITHIN).await;
    }

    /// [`until_idle`](Self::until_idle) with another limit, in real time:
    /// tokio's paused clock stands still while anything runs, so a timeout
    /// on it would never fire. The limit is kept by a thread of its own, as
    /// a timer task would itself keep the runtime from being idle.
    pub async fn until_idle_within(&self, limit: Duration) {
        let (expired, timeout) = tokio::sync::oneshot::channel();
        let (_idle, stop) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            if stop.recv_timeout(limit) == Err(RecvTimeoutError::Timeout) {
                let _ = expired.send(());
            }
        });
        tokio::select! {
            () = tokio::time::sleep(Duration::from_secs(1)) => {}
            Ok(()) = timeout => panic!(
                "the asset server did not go idle within {limit:?}: a task keeps waking itself, \
                 or keeps retrying on the fake clock (TMDB unreachable: use drain_tmdb_queue)"
            ),
        }
    }

    /// One rating sweep: queues every Rating older than the maximum age
    /// (7 days by default; see [`start_with`](Self::start_with)), oldest
    /// first. [`drain_tmdb_queue`](Self::drain_tmdb_queue) fetches them.
    pub async fn sweep_ratings(&self) {
        self.app.sweep_ratings().await.expect("rating sweep");
    }

    pub fn advance(&self, by: Duration) {
        self.clock.advance(by);
    }

    // --- the HTTP API -----------------------------------------------------

    /// The asset server's whole router, e.g. to list its routes.
    pub fn router(&self) -> &Router {
        &self.router
    }

    pub async fn get(&self, uri: &str) -> (StatusCode, Value) {
        self.request(Request::get(uri).body(Body::empty()).unwrap())
            .await
    }

    /// GET that must answer 200; returns the JSON body.
    pub async fn get_json(&self, uri: &str) -> Value {
        let (status, body) = self.get(uri).await;
        assert_eq!(status, StatusCode::OK, "GET {uri}: {body}");
        body
    }

    /// GET of anything that is not JSON (images): status, content type, body.
    pub async fn get_bytes(&self, uri: &str) -> (StatusCode, Option<String>, Vec<u8>) {
        let request = Request::get(uri).body(Body::empty()).unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let content_type = response
            .headers()
            .get("content-type")
            .map(|v| v.to_str().unwrap().to_string());
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, content_type, bytes.to_vec())
    }

    pub async fn send_json(&self, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        self.request(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
    }

    pub async fn request(&self, request: Request<Body>) -> (StatusCode, Value) {
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()))
        };
        (status, body)
    }
}

/// RustFS's event for a new object in `ingest` at `at_ms`, with the key
/// form-encoded the way S3 events carry it. Built from a real event RustFS
/// published.
pub fn ingest_event(key: &str, etag: &str, at_ms: i64) -> Vec<u8> {
    let at = UNIX_EPOCH + Duration::from_millis(at_ms as u64);
    let mut event: Value = serde_json::from_str(RUSTFS_EVENT).unwrap();
    let record = &mut event["Records"][0];
    record["object_name"] = json!(key);
    record["data"]["eventTime"] = json!(humantime::format_rfc3339_millis(at).to_string());
    record["data"]["s3"]["object"]["key"] = json!(form_encode(key));
    record["data"]["s3"]["object"]["eTag"] = json!(etag);
    serde_json::to_vec(&event).unwrap()
}

/// `a/b.mkv` → `a%2Fb.mkv`, `The Matrix (1999)` →
/// `The+Matrix+%281999%29`: form-encoded, as RustFS sends keys in events
/// (checked against a real event).
fn form_encode(key: &str) -> String {
    const KEEP: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b' ');
    utf8_percent_encode(key, KEEP).to_string().replace(' ', "+")
}
