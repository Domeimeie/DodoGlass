//! Unattended service mode: register on PubSub, take tasks, transcode them,
//! publish job events and status. Logs go to stdout through `tracing`; there
//! is no TUI.
//!
//! No message, no work (ADR 0008): a task starts only once its `accepted`
//! is confirmed by the broker, and its input is deleted (and its message
//! acknowledged) only once `completed` is. Otherwise the input stays and the
//! service hands the upload back: it publishes it again, for any worker, and
//! only then acknowledges the message. The transcoder keeps no state of its
//! own: the asset server tracks the jobs and restarts them.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, bail, ensure};
use futures_util::future::BoxFuture;
use tokio::sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::task::JoinSet;
use tracing::{Instrument, debug, error, info, info_span, warn};

use crate::config::Config;
use crate::ffmpeg::{self, Format, OutDir, Video};
use crate::probe;
use crate::pubsub::{
    Input, JobEvent, JobMessage, ManifestKeys, PubSub, Publisher, StatusEvent, StatusMessage, Task,
    WorkerInfo, now_ms,
};
use crate::runner::{self, Event, Outcome};
use crate::storage::Removal;
use crate::upload::UploadServer;

/// How many of ffmpeg's last log lines to keep for the error message of a failed job.
const STDERR_TAIL: usize = 15;

/// How long to wait before each new try of an unconfirmed job event; after
/// the last one the upload is handed back.
const JOB_EVENT_RETRIES: [Duration; 2] = if cfg!(test) {
    [Duration::from_millis(10); 2]
} else {
    [Duration::from_secs(5), Duration::from_secs(20)]
};

/// How long to wait before each new try to hand an upload back.
const HAND_BACK_RETRY: Duration = if cfg!(test) {
    Duration::from_millis(10)
} else {
    Duration::from_secs(5)
};

/// How long to wait before each new try to look up a manifest.
const LOOKUP_RETRIES: [Duration; 2] = if cfg!(test) {
    [Duration::from_millis(10); 2]
} else {
    [Duration::from_secs(3); 2]
};

/// How long one lookup may take.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

/// How often a waiting task looks whether it was cancelled.
const CANCEL_POLL: Duration = Duration::from_millis(100);

pub struct Settings {
    pub worker_id: String,
    pub config: Config,
    pub output: Output,
    /// Needed for tasks whose input is an object in a bucket.
    pub storage: Option<Arc<dyn ObjectStorage>>,
    pub formats: Vec<Format>,
    /// How many tasks run at the same time.
    pub slots: usize,
    /// Keep inputs in their bucket after a completed or skipped task
    /// (default: delete them, so the input bucket only holds what is waiting).
    pub keep_input: bool,
    /// The hang watchdog: an ffmpeg run that reports no progress for this
    /// long is stopped, and the task fails. Also the limit for storing its
    /// last files.
    pub stall_timeout: Duration,
    /// The programs run: `ffmpeg` and `ffprobe` from the `PATH`, stand-ins in tests.
    pub tools: Tools,
}

pub struct Tools {
    pub ffmpeg: String,
    pub ffprobe: String,
}

impl Default for Tools {
    fn default() -> Self {
        Tools {
            ffmpeg: "ffmpeg".into(),
            ffprobe: "ffprobe".into(),
        }
    }
}

/// What the service needs of object storage (S3 in production).
pub trait ObjectStorage: Send + Sync {
    /// A URL ffmpeg can read the object from.
    fn read_url<'a>(&'a self, bucket: &'a str, key: &'a str) -> BoxFuture<'a, Result<String>>;
    /// Deletes everything below `prefix/`; returns how many objects.
    fn delete_prefix<'a>(
        &'a self,
        bucket: &'a str,
        prefix: &'a str,
    ) -> BoxFuture<'a, Result<usize>>;
    /// Deletes the object only if it is still version `etag`.
    fn delete_if_unchanged<'a>(
        &'a self,
        bucket: &'a str,
        key: &'a str,
        etag: &'a str,
    ) -> BoxFuture<'a, Result<Removal>>;
    /// Whether the object is there.
    fn exists<'a>(&'a self, bucket: &'a str, key: &'a str) -> BoxFuture<'a, Result<bool>>;
}

/// Where results go.
pub enum Output {
    /// `<dir>/<task id>/`
    Local(PathBuf),
    /// `s3://<bucket>/<task id>/`, uploaded file by file while ffmpeg runs.
    Bucket(UploadServer),
}

impl Output {
    fn dir_for(&self, task_id: &str) -> OutDir {
        match self {
            Output::Local(dir) => OutDir::Local(dir.join(task_id)),
            Output::Bucket(uploads) => OutDir::Http {
                url: uploads.url_for(task_id),
                shown: format!("s3://{}/{task_id}", uploads.bucket()),
            },
        }
    }
}

/// Shared by every task handler.
struct Context {
    settings: Settings,
    cancel: AtomicBool,
    /// One lock per task id (= output folder): a second task for the same
    /// video waits until the first is finished instead of overwriting it.
    running_ids: std::sync::Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl Context {
    fn lock_for(&self, id: &str) -> Arc<AsyncMutex<()>> {
        let mut ids = self.running_ids.lock().expect("lock poisoned");
        // Forget locks nobody holds any more, so the map doesn't grow forever.
        ids.retain(|_, lock| Arc::strong_count(lock) > 1);
        ids.entry(id.to_string()).or_default().clone()
    }

    /// What `work` returns, or `None` as soon as running tasks are cancelled.
    async fn unless_cancelled<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        let cancelled = async {
            while !self.cancel.load(Ordering::Relaxed) {
                tokio::time::sleep(CANCEL_POLL).await;
            }
        };
        tokio::select! {
            result = work => Some(result),
            () = cancelled => None,
        }
    }
}

/// Runs until SIGTERM / Ctrl+C. The first signal stops taking tasks and lets
/// running ones finish; a second one cancels them.
pub async fn run<P: PubSub>(pubsub: P, settings: Settings) -> Result<()> {
    run_until(pubsub, settings, shutdown_signal).await
}

/// [`run`], stopped by `signal` instead of SIGTERM / Ctrl+C: its first
/// future stops taking tasks, its second cancels the running ones.
pub async fn run_until<P, S, F>(mut pubsub: P, settings: Settings, signal: S) -> Result<()>
where
    P: PubSub,
    S: Fn() -> F,
    F: Future<Output = ()>,
{
    let worker = WorkerInfo {
        id: settings.worker_id.clone(),
        pid: std::process::id(),
        slots: settings.slots,
        started_ms: now_ms(),
        version: env!("CARGO_PKG_VERSION"),
    };
    pubsub.register(&worker).await?;
    info!(
        worker = %worker.id,
        slots = worker.slots,
        "worker registered, waiting for tasks"
    );

    let slots = Arc::new(Semaphore::new(settings.slots));
    let publisher = pubsub.publisher();
    let ctx = Arc::new(Context {
        settings,
        cancel: AtomicBool::new(false),
        running_ids: Default::default(),
    });
    let mut running = JoinSet::new();
    let mut shutdown = pin!(signal());

    loop {
        // Only take a task when a slot is free, so tasks this worker can't
        // start yet stay available for other workers.
        let permit = tokio::select! {
            permit = slots.clone().acquire_owned() => permit?,
            _ = &mut shutdown => break,
        };
        let task = tokio::select! {
            task = pubsub.next_task() => task,
            _ = &mut shutdown => break,
        };
        match task {
            Ok(task) => {
                let span = info_span!("task", id = %task.id);
                running.spawn(
                    handle_task(task, permit, publisher.clone(), ctx.clone()).instrument(span),
                );
            }
            Err(e) => error!(error = format!("{e:#}"), "could not read from PubSub"),
        }
        // Collect finished handlers so the set doesn't grow forever.
        while running.try_join_next().is_some() {}
    }

    if !running.is_empty() {
        info!(
            running = running.len(),
            "shutting down: finishing running tasks (signal again to cancel them)"
        );
        tokio::select! {
            _ = drain(&mut running) => {}
            _ = signal() => {
                warn!("cancelling running tasks");
                ctx.cancel.store(true, Ordering::Relaxed);
                drain(&mut running).await;
            }
        }
    }
    pubsub.unregister().await?;
    info!(worker = %ctx.settings.worker_id, "worker stopped");
    Ok(())
}

async fn drain(running: &mut JoinSet<()>) {
    while running.join_next().await.is_some() {}
}

/// Resolves on Ctrl+C (SIGINT) or SIGTERM, which is what `docker stop` sends.
async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("cannot listen for SIGTERM");
        tokio::select! {
            _ = ctrl_c => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = ctrl_c.await;
}

/// How a task ended other than with its output complete.
enum Ended {
    Failed {
        reason: String,
        format: Option<&'static str>,
    },
    /// Shutdown cancelled it: no `failed`; the asset server restarts it once
    /// this worker's registration is gone.
    Cancelled,
}

impl Ended {
    fn failed(reason: impl Into<String>) -> Self {
        Ended::Failed {
            reason: reason.into(),
            format: None,
        }
    }
}

/// One task, holding one slot (`_permit`) throughout: `accepted`, the
/// transcode, then `completed` or `failed`.
async fn handle_task<P: Publisher + Clone>(
    task: Task,
    _permit: OwnedSemaphorePermit,
    publisher: P,
    ctx: Arc<Context>,
) {
    let s = &ctx.settings;
    let job = |event| JobMessage {
        task: task.id.clone(),
        worker: s.worker_id.clone(),
        input: task.input.clone(),
        time_ms: now_ms(),
        event,
    };
    let status = |event| StatusMessage::new(&s.worker_id, &task.id, event);
    let publish = |message: StatusMessage| {
        let publisher = publisher.clone();
        async move {
            if let Err(e) = publisher.publish(&message).await {
                debug!(error = format!("{e:#}"), "could not publish status");
            }
        }
    };

    // No message, no work.
    if let Err(e) = publish_job(&publisher, &job(JobEvent::Accepted), &ctx).await {
        error!(
            input = %task.input,
            error = format!("{e:#}"),
            "accepted not confirmed: not starting, handing the upload back"
        );
        return hand_back(&task, &publisher, &ctx).await;
    }
    let started = Instant::now();
    info!(input = %task.input, "task accepted");
    publish(status(StatusEvent::Accepted)).await;

    // The same video (task id) at most once at a time. Waiting keeps the slot.
    let id_lock = ctx.lock_for(&task.id);
    let _same_id = match id_lock.clone().try_lock_owned() {
        Ok(guard) => guard,
        Err(_) => {
            info!("waiting: this video is already being transcoded");
            id_lock.lock_owned().await
        }
    };

    match transcode(&task, &publish, &status, &ctx).await {
        Ok(manifests) => {
            let completed = job(JobEvent::Completed { manifests });
            if let Err(e) = publish_job(&publisher, &completed, &ctx).await {
                error!(
                    error = format!("{e:#}"),
                    "completed not confirmed: the input stays, handing the upload back"
                );
                return hand_back(&task, &publisher, &ctx).await;
            }
            consume_input(&task, s).await;
            info!(
                took_s = format!("{:.1}", started.elapsed().as_secs_f64()),
                output = %s.output.dir_for(&task.id).display(),
                "task completed"
            );
            publish(status(StatusEvent::Completed)).await;
        }
        Err(Ended::Failed { reason, format }) => {
            warn!(%reason, "task failed");
            let mut m = status(StatusEvent::Failed);
            m.format = format;
            m.error = Some(reason.clone());
            publish(m).await;
            let failed = job(JobEvent::Failed { error: reason });
            if let Err(e) = publish_job(&publisher, &failed, &ctx).await {
                error!(
                    error = format!("{e:#}"),
                    "failed not confirmed: handing the upload back"
                );
                hand_back(&task, &publisher, &ctx).await;
            }
        }
        Err(Ended::Cancelled) => {
            warn!("task cancelled: the asset server restarts it");
            task.ack.disarm();
            let mut m = status(StatusEvent::Failed);
            m.error = Some("cancelled".into());
            publish(m).await;
        }
    }
}

/// Publishes a job event until it is confirmed, at most three times: without
/// the confirmation the work already done is thrown away. The asset server
/// handles an event that arrives twice. Cancelling ends the retries.
async fn publish_job<P: Publisher>(
    publisher: &P,
    message: &JobMessage,
    ctx: &Context,
) -> Result<()> {
    let mut retries = JOB_EVENT_RETRIES.iter();
    loop {
        let Err(e) = publisher.publish_job(message).await else {
            return Ok(());
        };
        let Some(delay) = retries.next() else {
            return Err(e);
        };
        warn!(
            error = format!("{e:#}"),
            "job event not confirmed, trying again"
        );
        let waited = ctx.unless_cancelled(tokio::time::sleep(*delay)).await;
        if waited.is_none() {
            return Err(e);
        }
    }
}

/// Publishes the task again, for any worker to take; its own message is
/// acknowledged (by dropping the task) only after that. Until the broker
/// confirms it, the task keeps its slot: this worker could not start another
/// one either. A second shutdown signal gives up.
async fn hand_back<P: Publisher>(task: &Task, publisher: &P, ctx: &Context) {
    while let Err(e) = publisher.hand_back(task).await {
        if ctx.cancel.load(Ordering::Relaxed) {
            error!(input = %task.input, "upload not handed back: restart its job by hand if it stays Queued");
            return task.ack.disarm();
        }
        warn!(
            error = format!("{e:#}"),
            "upload not handed back, trying again"
        );
        tokio::time::sleep(HAND_BACK_RETRY).await;
    }
    info!(input = %task.input, "upload handed back");
}

/// Probes the input, then runs its formats one after another. Returns the
/// manifest keys once every format is complete.
async fn transcode<Pub, Fut, St>(
    task: &Task,
    publish: &Pub,
    status: &St,
    ctx: &Context,
) -> Result<ManifestKeys, Ended>
where
    Pub: Fn(StatusMessage) -> Fut,
    Fut: Future<Output = ()>,
    St: Fn(StatusEvent) -> StatusMessage,
{
    let s = &ctx.settings;
    let formats = task.formats.clone().unwrap_or_else(|| s.formats.clone());

    // What ffmpeg opens. For an object: a presigned URL, so ffmpeg streams the
    // video straight from the storage; nothing is downloaded first.
    let input = match &task.input {
        Input::File(path) => path.display().to_string(),
        Input::Object { bucket, key, .. } => {
            let Some(storage) = &s.storage else {
                return Err(Ended::failed(
                    "the input is in a bucket, but no S3 storage is configured",
                ));
            };
            storage
                .read_url(bucket, key)
                .await
                .map_err(|e| Ended::failed(format!("{e:#}")))?
        }
    };

    let input_etag = match &task.input {
        Input::Object { etag, .. } => etag.clone(),
        Input::File(_) => None,
    };
    let (probe_input, probe_etag) = (input.clone(), input_etag.clone());
    let ffprobe = s.tools.ffprobe.clone();
    let probed = tokio::task::spawn_blocking(move || {
        probe::probe_with(&ffprobe, &probe_input, probe_etag.as_deref())
    });
    let source = match probed.await {
        Ok(Ok(source)) => source,
        Ok(Err(e)) => return Err(Ended::failed(format!("{e:#}"))),
        Err(e) => return Err(Ended::failed(e.to_string())),
    };
    info!(
        width = source.width,
        height = source.height,
        fps = format!("{:.3}", source.fps),
        duration_s = format!("{:.1}", source.duration),
        audio = source.has_audio(),
        "input probed"
    );

    let video = Video {
        input,
        input_etag,
        name: task.id.clone(),
        out_dir: s.output.dir_for(&task.id),
        source: Ok(source.clone()),
    };
    let jobs = ffmpeg::build_jobs(0, &video, &source, &s.config, &formats);
    let mut manifests = ManifestKeys::default();

    for (index, job) in jobs.iter().enumerate() {
        let label = job.format.label();
        let failed = |reason: String| Ended::Failed {
            reason,
            format: Some(label),
        };
        if ctx.cancel.load(Ordering::Relaxed) {
            return Err(Ended::Cancelled);
        }
        // In a bucket, remove an earlier run's output first (on disk the runner does it).
        let prefix = format!("{}/{}", task.id, job.format.dir_name());
        if let (Output::Bucket(uploads), Some(storage)) = (&s.output, &s.storage) {
            match storage.delete_prefix(uploads.bucket(), &prefix).await {
                Ok(0) => {}
                Ok(n) => info!(format = label, deleted = n, "removed earlier output"),
                Err(e) => return Err(failed(format!("{e:#}"))),
            }
        }
        if let Output::Bucket(uploads) = &s.output {
            uploads.open(&prefix);
        }
        info!(format = label, "job started");
        let mut m = status(StatusEvent::JobStarted);
        m.format = Some(label);
        publish(m).await;

        // Run ffmpeg while turning its events into logs and status messages,
        // and stop it (the hang watchdog) if it makes no progress for
        // `stall_timeout`: dropping `run` kills ffmpeg.
        let job_started = Instant::now();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut run = Box::pin(runner::run_job(
            &s.tools.ffmpeg,
            index,
            job,
            &tx,
            &ctx.cancel,
            true,
        ));
        let mut tail = VecDeque::with_capacity(STDERR_TAIL);
        let mut next_quarter = 25.0;
        let mut last_seconds = 0.0;
        let mut watchdog = pin!(tokio::time::sleep(s.stall_timeout));
        let outcome = loop {
            tokio::select! {
                outcome = &mut run => break outcome,
                () = &mut watchdog => break Outcome::Failed(format!(
                    "no progress from ffmpeg for {} s",
                    s.stall_timeout.as_secs_f64()
                )),
                Some(event) = rx.recv() => match event {
                    Event::Log { line, .. } => {
                        debug!(target: "ffmpeg", format = label, "{line}");
                        if tail.len() == STDERR_TAIL {
                            tail.pop_front();
                        }
                        tail.push_back(line);
                    }
                    Event::Progress { seconds, speed, .. } => {
                        if seconds > last_seconds {
                            last_seconds = seconds;
                            watchdog.as_mut().reset(tokio::time::Instant::now() + s.stall_timeout);
                        }
                        let percent = if source.duration > 0.0 {
                            (seconds / source.duration * 100.0).clamp(0.0, 100.0)
                        } else {
                            0.0
                        };
                        // Log and publish at 25 %, 50 %, 75 % rather than twice a second.
                        if percent >= next_quarter && next_quarter < 100.0 {
                            while percent >= next_quarter {
                                next_quarter += 25.0;
                            }
                            let speed = speed.map(|s| format!("{s:.2}x")).unwrap_or_else(|| "-".into());
                            info!(format = label, percent = format!("{percent:.0}"), speed, "progress");
                            let mut m = status(StatusEvent::Progress);
                            m.format = Some(label);
                            m.percent = Some((percent * 10.0).round() / 10.0);
                            publish(m).await;
                        }
                    }
                    _ => {}
                },
            }
        };

        drop(run);

        let took_s = format!("{:.1}", job_started.elapsed().as_secs_f64());
        let mut outcome = outcome;
        if let (Outcome::Done, Output::Bucket(uploads)) = (&outcome, &s.output) {
            // ffmpeg neither waits for its last uploads nor always stops when
            // one fails, so do both here.
            let settled = uploads.settle(&prefix, s.stall_timeout);
            match ctx.unless_cancelled(settled).await {
                None => outcome = Outcome::Cancelled,
                Some(Ok(stats)) if stats.failed == 0 => info!(
                    format = label,
                    files = stats.files,
                    uploaded_mb = format!("{:.1}", stats.bytes as f64 / 1e6),
                    "uploaded"
                ),
                Some(Ok(stats)) => {
                    outcome = Outcome::Failed(format!(
                        "{} of {} uploads failed, last: {}",
                        stats.failed,
                        stats.failed + stats.files,
                        stats.last_error.unwrap_or_default()
                    ));
                }
                Some(Err(e)) => outcome = Outcome::Failed(format!("{e:#}")),
            }
        }
        let key = manifest_key(&task.id, job.format, &job.manifest);
        if outcome == Outcome::Done {
            match ctx.unless_cancelled(check_manifest(s, &key)).await {
                None => outcome = Outcome::Cancelled,
                Some(Ok(())) => {}
                Some(Err(e)) => outcome = Outcome::Failed(format!("{e:#}")),
            }
        }
        // Before `failed` goes out: the next attempt may start right after it,
        // here or on another worker, and must not get files of this one.
        if let (false, Output::Bucket(uploads)) = (outcome == Outcome::Done, &s.output) {
            uploads.abort(&prefix).await;
        }
        match outcome {
            Outcome::Done => {
                info!(format = label, took_s, manifest = %job.manifest.display(), "job done");
                let mut m = status(StatusEvent::JobDone);
                m.format = Some(label);
                m.manifest = Some(job.manifest.display().to_string());
                publish(m).await;
                match job.format {
                    Format::Hls => manifests.hls = Some(key),
                    Format::Dash => manifests.dash = Some(key),
                }
            }
            Outcome::Failed(reason) => {
                // The last ffmpeg lines usually say why; include them once, here.
                let ffmpeg_output = tail.into_iter().collect::<Vec<_>>().join("\n");
                error!(format = label, took_s, %reason, ffmpeg_output, "job failed");
                let mut m = status(StatusEvent::JobFailed);
                m.format = Some(label);
                m.error = Some(reason.clone());
                publish(m).await;
                return Err(failed(reason));
            }
            Outcome::Cancelled => return Err(Ended::Cancelled),
        }
    }
    Ok(manifests)
}

/// Fails unless the manifest `key` is in the output. An error is not an
/// answer: it is looked up again, and in the end counts as a failure.
async fn check_manifest(s: &Settings, key: &str) -> Result<()> {
    let look_up = || async {
        match (&s.output, &s.storage) {
            (Output::Local(dir), _) => Ok(dir.join(key).try_exists()?),
            (Output::Bucket(uploads), Some(storage)) => {
                let lookup = storage.exists(uploads.bucket(), key);
                tokio::time::timeout(LOOKUP_TIMEOUT, lookup).await?
            }
            (Output::Bucket(_), None) => bail!("no S3 storage is configured"),
        }
    };
    let mut retries = LOOKUP_RETRIES.iter();
    let exists = loop {
        match (look_up().await, retries.next()) {
            (Ok(exists), _) => break exists,
            (Err(e), None) => return Err(e.context(format!("cannot look up manifest {key}"))),
            (Err(e), Some(delay)) => {
                warn!(%key, error = format!("{e:#}"), "cannot look up the manifest, trying again");
                tokio::time::sleep(*delay).await;
            }
        }
    };
    let output = match &s.output {
        Output::Local(dir) => dir.display().to_string(),
        Output::Bucket(uploads) => uploads.bucket().to_string(),
    };
    ensure!(exists, "manifest {key} is not in {output}");
    Ok(())
}

/// `<task id>/hls/master.m3u8`: the manifest's key in the output bucket (or
/// its path below the output folder).
fn manifest_key(task_id: &str, format: Format, manifest: &OutDir) -> String {
    let shown = manifest.display();
    let file = shown.rsplit('/').next().unwrap_or(&shown);
    format!("{task_id}/{}/{file}", format.dir_name())
}

/// After a completed task: delete the input object, but only the version
/// that was transcoded. A failed task keeps its input for a restart; files
/// on disk are never deleted.
async fn consume_input(task: &Task, s: &Settings) {
    if s.keep_input {
        return;
    }
    let (Input::Object { bucket, key, etag }, Some(storage)) = (&task.input, &s.storage) else {
        return;
    };
    let Some(etag) = etag else {
        warn!("input kept: the event had no eTag, so its version cannot be checked");
        return;
    };
    match storage.delete_if_unchanged(bucket, key, etag).await {
        Ok(Removal::Deleted) => info!(input = %task.input, "input removed"),
        Ok(Removal::Changed) => info!(
            input = %task.input,
            "input kept: a newer upload with the same name arrived meanwhile"
        ),
        Ok(Removal::Gone) => debug!(input = %task.input, "input was already removed"),
        Err(e) => warn!(error = format!("{e:#}"), "could not remove the input"),
    }
}

/// `<hostname>-<pid>`. Inside a container the hostname is the container ID.
pub fn default_worker_id() -> String {
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .or_else(|| std::env::var("HOSTNAME").ok())
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "worker".into());
    format!("{host}-{}", std::process::id())
}

#[cfg(test)]
mod tests {
    //! The service through `run_until`, with a PubSub, object storage and
    //! ffmpeg/ffprobe stand-ins: what it publishes, acknowledges, runs and
    //! deletes.

    use super::*;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    use bytes::Bytes;
    use tokio::sync::Notify;

    use crate::pubsub::Ack;
    use crate::upload::Sink;

    const KEY: &str = "movies/The Matrix (1999)/matrix.mkv";

    /// Which job events the broker confirms, and what it was sent.
    #[derive(Clone, Default)]
    struct Broker {
        /// How many more times it does not confirm an event.
        refuse: Arc<Mutex<HashMap<&'static str, usize>>>,
        tries: Arc<Mutex<Vec<&'static str>>>,
        jobs: Arc<Mutex<Vec<JobMessage>>>,
        /// What storage had deleted when each job event was published.
        deleted_at_publish: Arc<Mutex<Vec<usize>>>,
        /// What storage had stored when each job event was published.
        stored_at_publish: Arc<Mutex<Vec<Vec<String>>>>,
        storage: Arc<FakeStorage>,
        /// How many tries to hand an upload back go unconfirmed.
        hand_back_failures: Arc<AtomicUsize>,
        handed_back: Arc<Mutex<Vec<Task>>>,
        /// How many messages were acknowledged in all, and at each try to hand back.
        acks: Arc<AtomicUsize>,
        acks_at_hand_back: Arc<Mutex<Vec<usize>>>,
    }

    impl Broker {
        fn refuse(&self, event: &'static str) {
            self.refuse_times(event, usize::MAX);
        }

        fn refuse_times(&self, event: &'static str, times: usize) {
            self.refuse.lock().unwrap().insert(event, times);
        }

        /// How often `event` was published, confirmed or not.
        fn tries(&self, event: &str) -> usize {
            let tries = self.tries.lock().unwrap();
            tries.iter().filter(|e| **e == event).count()
        }

        fn events(&self) -> Vec<String> {
            let jobs = self.jobs.lock().unwrap();
            jobs.iter().map(|j| event_name(&j.event).into()).collect()
        }
    }

    fn event_name(event: &JobEvent) -> &'static str {
        match event {
            JobEvent::Accepted => "accepted",
            JobEvent::Completed { .. } => "completed",
            JobEvent::Failed { .. } => "failed",
        }
    }

    impl Publisher for Broker {
        async fn publish(&self, _: &StatusMessage) -> Result<()> {
            Ok(())
        }

        async fn publish_job(&self, message: &JobMessage) -> Result<()> {
            let name = event_name(&message.event);
            self.tries.lock().unwrap().push(name);
            if let Some(times) = self.refuse.lock().unwrap().get_mut(name)
                && *times > 0
            {
                *times -= 1;
                anyhow::bail!("no confirmation");
            }
            self.deleted_at_publish
                .lock()
                .unwrap()
                .push(self.storage.deleted.lock().unwrap().len());
            self.stored_at_publish
                .lock()
                .unwrap()
                .push(self.storage.stored.lock().unwrap().clone());
            self.jobs.lock().unwrap().push(message.clone());
            Ok(())
        }

        async fn hand_back(&self, task: &Task) -> Result<()> {
            let acks = self.acks.load(Ordering::Relaxed);
            self.acks_at_hand_back.lock().unwrap().push(acks);
            let failures = self.hand_back_failures.load(Ordering::Relaxed);
            if failures > 0 {
                self.hand_back_failures
                    .store(failures - 1, Ordering::Relaxed);
                anyhow::bail!("no confirmation");
            }
            let mut task = task.clone();
            task.ack = Ack::default();
            self.handed_back.lock().unwrap().push(task);
            Ok(())
        }
    }

    /// Hands out the given tasks, then tells the service to stop. Like
    /// Mosquitto, it never hands out again what was left unacknowledged, only
    /// what was published again: to this worker, with the confirmations
    /// working again, or (`recovers` false) to another one, out of sight.
    struct FakePubSub {
        tasks: Vec<Task>,
        broker: Broker,
        drained: Arc<Notify>,
        recovers: bool,
    }

    impl PubSub for FakePubSub {
        type Publisher = Broker;

        async fn register(&mut self, _: &WorkerInfo) -> Result<()> {
            Ok(())
        }

        async fn next_task(&mut self) -> Result<Task> {
            let mut next = self.tasks.pop();
            if next.is_none() && self.recovers {
                next = self.broker.handed_back.lock().unwrap().pop();
                self.broker.refuse.lock().unwrap().clear();
            }
            match next {
                Some(mut task) => {
                    let acks = self.broker.acks.clone();
                    task.ack = Ack::new(move || {
                        acks.fetch_add(1, Ordering::Relaxed);
                    });
                    Ok(task)
                }
                None => {
                    self.drained.notify_one();
                    std::future::pending().await
                }
            }
        }

        fn publisher(&self) -> Broker {
            self.broker.clone()
        }

        async fn unregister(&mut self) -> Result<()> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeStorage {
        /// What `read_url` answers: a local file.
        url: Mutex<String>,
        deleted: Mutex<Vec<(String, String, String)>>,
        /// The keys uploaded to it.
        stored: Mutex<Vec<String>>,
        uploads: Mutex<Uploads>,
        /// An upload has started.
        uploading: Notify,
        /// How many lookups fail before it answers.
        lookup_failures: AtomicUsize,
        lookups: AtomicUsize,
    }

    /// What becomes of the files uploaded to [`FakeStorage`].
    #[derive(Clone, Copy, Default)]
    enum Uploads {
        #[default]
        Stored,
        Fail,
        Hang,
        /// Stored, but only after a second.
        Slow,
        /// Reported as stored, but not there.
        Lose,
    }

    impl Sink for FakeStorage {
        /// Takes a while, so ffmpeg has exited before its last file is stored.
        fn put<'a>(&'a self, _: &'a str, key: &'a str, _: Bytes) -> BoxFuture<'a, Result<()>> {
            Box::pin(async move {
                self.uploading.notify_one();
                tokio::time::sleep(Duration::from_millis(100)).await;
                let uploads = *self.uploads.lock().unwrap();
                match uploads {
                    Uploads::Stored => self.stored.lock().unwrap().push(key.to_string()),
                    Uploads::Fail => anyhow::bail!("storage is down"),
                    Uploads::Hang => std::future::pending().await,
                    Uploads::Slow => {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        self.stored.lock().unwrap().push(key.to_string());
                    }
                    Uploads::Lose => {}
                }
                Ok(())
            })
        }

        fn delete<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<()>> {
            unreachable!()
        }
    }

    impl ObjectStorage for FakeStorage {
        fn read_url<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<String>> {
            Box::pin(async { Ok(self.url.lock().unwrap().clone()) })
        }

        fn delete_prefix<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<usize>> {
            Box::pin(async { Ok(0) })
        }

        fn delete_if_unchanged<'a>(
            &'a self,
            bucket: &'a str,
            key: &'a str,
            etag: &'a str,
        ) -> BoxFuture<'a, Result<Removal>> {
            let entry = (bucket.to_string(), key.to_string(), etag.to_string());
            self.deleted.lock().unwrap().push(entry);
            Box::pin(async { Ok(Removal::Deleted) })
        }

        fn exists<'a>(&'a self, bucket: &'a str, key: &'a str) -> BoxFuture<'a, Result<bool>> {
            assert_eq!(bucket, "final");
            let lookup = self.lookups.fetch_add(1, Ordering::Relaxed);
            let answers = lookup >= self.lookup_failures.load(Ordering::Relaxed);
            let exists = self.stored.lock().unwrap().iter().any(|k| k == key);
            Box::pin(async move {
                anyhow::ensure!(answers, "storage is unreachable");
                Ok(exists)
            })
        }
    }

    /// A folder with ffmpeg and ffprobe stand-ins, an input file, the output
    /// folder and a log of ffmpeg runs.
    struct Bench {
        dir: std::path::PathBuf,
        broker: Broker,
        /// Whether the broker confirms again after a hand-back.
        recovers: bool,
        /// Output to a bucket instead of a folder.
        to_bucket: bool,
        /// Cancels the running tasks (two shutdown signals) as soon as an
        /// upload has started.
        cancel_while_uploading: bool,
    }

    /// ffmpeg that reports progress, writes its manifest and succeeds. Like
    /// the real one it uploads without waiting for the answer.
    const WORKING_FFMPEG: &str = r#"
        printf 'out_time_us=1000000\nprogress=continue\nout_time_us=2000000\nprogress=end\n'
        for last; do :; done
        case "$last" in
            *.mpd) manifest="$last" ;;
            *) manifest="${last%/%v/*}/master.m3u8" ;;
        esac
        case "$manifest" in
            http://*)
                rest="${manifest#http://127.0.0.1:}"
                exec 3<>"/dev/tcp/127.0.0.1/${rest%%/*}"
                printf 'PUT /%s HTTP/1.1\r\nHost: x\r\nContent-Length: 1\r\n\r\nx' "${rest#*/}" >&3
                ;;
            *) echo x > "$manifest" ;;
        esac"#;
    /// ffmpeg that hangs without a word.
    const HANGING_FFMPEG: &str = "exec sleep 30";

    impl Bench {
        fn new(ffmpeg: &str) -> Bench {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "transcoder-service-test-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("out")).unwrap();
            let runs = dir.join("ffmpeg-runs");
            script(
                &dir.join("ffmpeg"),
                &format!("echo run >> '{}'\n{ffmpeg}", runs.display()),
            );
            script(
                &dir.join("ffprobe"),
                r#"echo '{"format":{"duration":"2.0"},"streams":[{"codec_type":"video","codec_name":"h264","width":640,"height":360,"avg_frame_rate":"25/1"}]}'"#,
            );
            std::fs::write(dir.join("input.mkv"), b"video").unwrap();
            let storage = Arc::new(FakeStorage::default());
            *storage.url.lock().unwrap() = dir.join("input.mkv").display().to_string();
            Bench {
                dir,
                broker: Broker {
                    storage,
                    ..Broker::default()
                },
                recovers: false,
                to_bucket: false,
                cancel_while_uploading: false,
            }
        }

        fn task(&self) -> Task {
            Task {
                id: dodoglass_ids::task_id_from_key(KEY),
                input: Input::Object {
                    bucket: "ingest".into(),
                    key: KEY.into(),
                    etag: Some("e1".into()),
                },
                formats: None,
                ack: Ack::default(),
            }
        }

        /// Runs the service until `task` is handled and it has stopped.
        async fn run(&self, task: Task, stall_timeout: Duration) {
            let drained = Arc::new(Notify::new());
            let pubsub = FakePubSub {
                tasks: vec![task],
                broker: self.broker.clone(),
                drained: drained.clone(),
                recovers: self.recovers,
            };
            let output = if self.to_bucket {
                let storage = self.broker.storage.clone();
                let uploads = UploadServer::start(storage, "final".into(), 1024 * 1024);
                Output::Bucket(uploads.await.unwrap())
            } else {
                Output::Local(self.dir.join("out"))
            };
            let settings = Settings {
                worker_id: "worker-1".into(),
                config: Config::load(None).unwrap(),
                output,
                storage: Some(self.broker.storage.clone()),
                formats: vec![Format::Hls, Format::Dash],
                slots: 1,
                keep_input: false,
                stall_timeout,
                tools: Tools {
                    ffmpeg: self.dir.join("ffmpeg").display().to_string(),
                    ffprobe: self.dir.join("ffprobe").display().to_string(),
                },
            };
            let first = std::sync::atomic::AtomicBool::new(true);
            let signal = || {
                let drained = drained.clone();
                let storage = self.broker.storage.clone();
                let cancel = self.cancel_while_uploading;
                let first = first.swap(false, Ordering::Relaxed);
                async move {
                    match (first, cancel) {
                        (true, false) => drained.notified().await,
                        (true, true) => storage.uploading.notified().await,
                        (false, true) => {}
                        (false, false) => std::future::pending().await,
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(20), run_until(pubsub, settings, signal))
                .await
                .expect("the service stops")
                .unwrap();
        }

        fn ffmpeg_runs(&self) -> usize {
            std::fs::read_to_string(self.dir.join("ffmpeg-runs"))
                .map(|s| s.lines().count())
                .unwrap_or(0)
        }

        fn acks(&self) -> usize {
            self.broker.acks.load(Ordering::Relaxed)
        }

        /// The error of the job event `failed`, after `accepted` and as the
        /// last event; with it the input must stay for a restart.
        fn failure(&self) -> String {
            assert_eq!(self.broker.events(), ["accepted", "failed"]);
            assert!(self.deleted().is_empty(), "the input is gone");
            assert_eq!(self.acks(), 1);
            match &self.broker.jobs.lock().unwrap()[1].event {
                JobEvent::Failed { error } => error.clone(),
                other => panic!("not failed: {other:?}"),
            }
        }

        fn hand_backs(&self) -> usize {
            self.broker.acks_at_hand_back.lock().unwrap().len()
        }

        fn deleted(&self) -> Vec<(String, String, String)> {
            self.broker.storage.deleted.lock().unwrap().clone()
        }
    }

    impl Drop for Bench {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, format!("#!/bin/bash\n{body}\n")).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    const MINUTES: Duration = Duration::from_secs(300);

    #[tokio::test]
    async fn a_task_publishes_accepted_then_completed_and_then_removes_its_input() {
        let bench = Bench::new(WORKING_FFMPEG);

        bench.run(bench.task(), MINUTES).await;

        assert_eq!(bench.broker.events(), ["accepted", "completed"]);
        let jobs = bench.broker.jobs.lock().unwrap().clone();
        let id = dodoglass_ids::task_id_from_key(KEY);
        assert_eq!(jobs[0].task, id);
        assert_eq!(jobs[0].worker, "worker-1");
        assert_eq!(
            jobs[1].event,
            JobEvent::Completed {
                manifests: ManifestKeys {
                    hls: Some(format!("{id}/hls/master.m3u8")),
                    dash: Some(format!("{id}/dash/manifest.mpd")),
                }
            }
        );
        assert_eq!(bench.ffmpeg_runs(), 2);
        assert_eq!(
            bench.deleted(),
            [("ingest".into(), KEY.into(), "e1".into())]
        );
        assert_eq!(bench.acks(), 1);
    }

    #[tokio::test]
    async fn the_input_is_deleted_only_after_completed_is_confirmed() {
        let bench = Bench::new(WORKING_FFMPEG);

        bench.run(bench.task(), MINUTES).await;

        // Nothing was deleted yet when `completed` went out.
        assert_eq!(*bench.broker.deleted_at_publish.lock().unwrap(), [0, 0]);
        assert_eq!(bench.deleted().len(), 1);
    }

    #[tokio::test]
    async fn an_unconfirmed_accepted_runs_nothing_and_hands_the_upload_back() {
        let bench = Bench::new(WORKING_FFMPEG);
        bench.broker.refuse("accepted");

        bench.run(bench.task(), MINUTES).await;

        assert_eq!(bench.ffmpeg_runs(), 0);
        assert!(bench.deleted().is_empty());
        assert!(bench.broker.events().is_empty());
        let handed_back = bench.broker.handed_back.lock().unwrap().clone();
        assert_eq!(handed_back.len(), 1, "for another worker to take");
        assert_eq!(handed_back[0].input, bench.task().input);
        assert_eq!(bench.acks(), 1, "or the broker would hold it twice");
    }

    #[tokio::test]
    async fn an_upload_is_acknowledged_only_after_its_hand_back_is_confirmed() {
        let bench = Bench::new(WORKING_FFMPEG);
        bench.broker.refuse("accepted");
        bench.broker.hand_back_failures.store(2, Ordering::Relaxed);

        bench.run(bench.task(), MINUTES).await;

        assert_eq!(
            *bench.broker.acks_at_hand_back.lock().unwrap(),
            [0, 0, 0],
            "tried until confirmed, unacknowledged"
        );
        assert_eq!(bench.broker.handed_back.lock().unwrap().len(), 1);
        assert_eq!(bench.acks(), 1);
    }

    #[tokio::test]
    async fn a_handed_back_upload_is_transcoded_once_accepted_is_confirmed() {
        let mut bench = Bench::new(WORKING_FFMPEG);
        bench.recovers = true;
        bench.broker.refuse("accepted");

        bench.run(bench.task(), MINUTES).await;

        assert_eq!(bench.hand_backs(), 1);
        assert_eq!(bench.broker.events(), ["accepted", "completed"]);
        assert_eq!(bench.ffmpeg_runs(), 2);
        assert_eq!(bench.deleted().len(), 1);
        assert_eq!(bench.acks(), 2);
    }

    #[tokio::test]
    async fn an_unconfirmed_completed_keeps_the_input_and_hands_the_upload_back() {
        let bench = Bench::new(WORKING_FFMPEG);
        bench.broker.refuse("completed");

        bench.run(bench.task(), MINUTES).await;

        assert_eq!(bench.ffmpeg_runs(), 2);
        assert!(bench.deleted().is_empty());
        assert_eq!(bench.broker.tries("completed"), 3);
        assert_eq!(bench.hand_backs(), 1);
        assert_eq!(bench.acks(), 1);
    }

    #[tokio::test]
    async fn a_completed_whose_confirmation_is_lost_once_is_published_again() {
        let bench = Bench::new(WORKING_FFMPEG);
        bench.broker.refuse_times("completed", 1);

        bench.run(bench.task(), MINUTES).await;

        assert_eq!(bench.broker.events(), ["accepted", "completed"]);
        assert_eq!(bench.ffmpeg_runs(), 2, "one per format");
        assert_eq!(bench.hand_backs(), 0);
        // Nothing was deleted yet when `completed` was confirmed.
        assert_eq!(*bench.broker.deleted_at_publish.lock().unwrap(), [0, 0]);
        assert_eq!(bench.deleted().len(), 1);
        assert_eq!(bench.acks(), 1);
    }

    #[tokio::test]
    async fn a_failed_whose_confirmation_is_lost_once_is_published_again() {
        let bench = Bench::new("exit 1");
        bench.broker.refuse_times("failed", 1);

        bench.run(bench.task(), MINUTES).await;

        assert!(bench.failure().contains("ffmpeg failed"));
        assert_eq!(bench.hand_backs(), 0);
    }

    #[tokio::test]
    async fn an_ffmpeg_without_progress_is_stopped_and_the_task_fails() {
        let bench = Bench::new(HANGING_FFMPEG);

        bench.run(bench.task(), Duration::from_millis(300)).await;

        assert_eq!(bench.broker.events(), ["accepted", "failed"]);
        let jobs = bench.broker.jobs.lock().unwrap().clone();
        let JobEvent::Failed { error } = &jobs[1].event else {
            panic!("not failed: {:?}", jobs[1].event);
        };
        assert!(error.contains("no progress"), "{error}");
        assert_eq!(bench.ffmpeg_runs(), 1, "stops at the first format");
        assert!(bench.deleted().is_empty(), "the input stays for a restart");
        assert_eq!(bench.acks(), 1);
    }

    fn manifest_keys() -> [String; 2] {
        let id = dodoglass_ids::task_id_from_key(KEY);
        [
            format!("{id}/hls/master.m3u8"),
            format!("{id}/dash/manifest.mpd"),
        ]
    }

    #[tokio::test]
    async fn completed_goes_out_only_after_the_last_file_is_stored() {
        let mut bench = Bench::new(WORKING_FFMPEG);
        bench.to_bucket = true;

        bench.run(bench.task(), MINUTES).await;

        assert_eq!(bench.broker.events(), ["accepted", "completed"]);
        assert_eq!(
            bench.broker.stored_at_publish.lock().unwrap()[1],
            manifest_keys()
        );
        assert_eq!(bench.deleted().len(), 1);
    }

    #[tokio::test]
    async fn a_file_that_fails_to_store_after_ffmpeg_exited_fails_the_task() {
        let mut bench = Bench::new(WORKING_FFMPEG);
        bench.to_bucket = true;
        *bench.broker.storage.uploads.lock().unwrap() = Uploads::Fail;

        bench.run(bench.task(), MINUTES).await;

        let error = bench.failure();
        assert!(error.contains("1 of 1 uploads failed"), "{error}");
    }

    #[tokio::test]
    async fn storage_that_hangs_after_ffmpeg_exited_fails_the_task() {
        let mut bench = Bench::new(WORKING_FFMPEG);
        bench.to_bucket = true;
        *bench.broker.storage.uploads.lock().unwrap() = Uploads::Hang;

        bench.run(bench.task(), Duration::from_secs(1)).await;

        let error = bench.failure();
        assert!(error.contains("no progress storing"), "{error}");
    }

    #[tokio::test]
    async fn a_task_waiting_for_its_uploads_can_be_cancelled() {
        let mut bench = Bench::new(WORKING_FFMPEG);
        bench.to_bucket = true;
        bench.cancel_while_uploading = true;
        *bench.broker.storage.uploads.lock().unwrap() = Uploads::Hang;

        bench.run(bench.task(), MINUTES).await;

        assert_eq!(bench.broker.events(), ["accepted"]);
        assert!(bench.deleted().is_empty());
        assert_eq!(bench.acks(), 0);
    }

    /// Issue #31: a late file could end up among those of the next attempt.
    #[tokio::test]
    async fn nothing_is_stored_any_more_once_an_attempt_was_given_up() {
        let fails = format!("{WORKING_FFMPEG}\nexit 1");
        let hangs = format!("{WORKING_FFMPEG}\n{HANGING_FFMPEG}");
        let stall = Duration::from_millis(500);
        for (why, ffmpeg, stall_timeout, cancel) in [
            ("ffmpeg fails", fails.as_str(), MINUTES, false),
            ("ffmpeg hangs", hangs.as_str(), stall, false),
            ("storage stalls", WORKING_FFMPEG, stall, false),
            ("shutdown", WORKING_FFMPEG, MINUTES, true),
        ] {
            let mut bench = Bench::new(ffmpeg);
            bench.to_bucket = true;
            bench.cancel_while_uploading = cancel;
            let storage = bench.broker.storage.clone();
            *storage.uploads.lock().unwrap() = Uploads::Slow;

            bench.run(bench.task(), stall_timeout).await;
            tokio::time::sleep(Duration::from_millis(1500)).await;

            assert!(!bench.broker.events().contains(&"completed".into()));
            assert_eq!(*storage.stored.lock().unwrap(), [""; 0], "{why}");
        }
    }

    #[tokio::test]
    async fn a_manifest_missing_in_the_bucket_fails_the_task() {
        let mut bench = Bench::new(WORKING_FFMPEG);
        bench.to_bucket = true;
        *bench.broker.storage.uploads.lock().unwrap() = Uploads::Lose;

        bench.run(bench.task(), MINUTES).await;

        let expected = format!("manifest {} is not in final", manifest_keys()[0]);
        assert_eq!(bench.failure(), expected);
        assert_eq!(bench.ffmpeg_runs(), 1);
    }

    #[tokio::test]
    async fn a_manifest_missing_on_disk_fails_the_task() {
        let bench = Bench::new("true");

        bench.run(bench.task(), MINUTES).await;

        let out = bench.dir.join("out");
        let expected = format!(
            "manifest {} is not in {}",
            manifest_keys()[0],
            out.display()
        );
        assert_eq!(bench.failure(), expected);
    }

    #[tokio::test]
    async fn a_lookup_that_fails_once_is_tried_again() {
        let mut bench = Bench::new(WORKING_FFMPEG);
        bench.to_bucket = true;
        let storage = &bench.broker.storage;
        storage.lookup_failures.store(1, Ordering::Relaxed);

        bench.run(bench.task(), MINUTES).await;

        assert_eq!(bench.broker.events(), ["accepted", "completed"]);
        assert_eq!(bench.ffmpeg_runs(), 2);
    }

    #[tokio::test]
    async fn storage_that_never_answers_the_lookup_fails_the_task() {
        let mut bench = Bench::new(WORKING_FFMPEG);
        bench.to_bucket = true;
        let storage = &bench.broker.storage;
        storage.lookup_failures.store(usize::MAX, Ordering::Relaxed);

        bench.run(bench.task(), MINUTES).await;

        let error = bench.failure();
        assert!(error.contains("storage is unreachable"), "{error}");
        assert_eq!(bench.broker.storage.lookups.load(Ordering::Relaxed), 3);
    }

    #[tokio::test]
    async fn no_source_json_is_written() {
        let bench = Bench::new(WORKING_FFMPEG);

        bench.run(bench.task(), MINUTES).await;

        let id = dodoglass_ids::task_id_from_key(KEY);
        let out = bench.dir.join("out").join(&id);
        assert!(
            out.join("hls").is_dir(),
            "the stand-in ran in {}",
            out.display()
        );
        assert!(!out.join("source.json").exists());
    }

    #[tokio::test]
    async fn an_identical_re_upload_is_transcoded_again() {
        let bench = Bench::new(WORKING_FFMPEG);

        bench.run(bench.task(), MINUTES).await;
        bench.run(bench.task(), MINUTES).await;

        assert_eq!(bench.ffmpeg_runs(), 4);
        assert_eq!(
            bench.broker.events(),
            ["accepted", "completed", "accepted", "completed"]
        );
    }
}
