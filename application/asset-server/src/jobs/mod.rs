//! The job listener (ADR 0008): tracks a Transcode job for every upload from
//! the broker's messages, places the Media file once its job is Done, and
//! restarts the jobs whose attempt ended without output.
//!
//! | Message | What happens |
//! |---|---|
//! | upload (`dodoglass/ingest`) | a job, Queued |
//! | `accepted` | Running on that worker |
//! | `completed` | Done; the Media file is placed as Ready, its entries queued for TMDB |
//! | `failed`, a worker's last will | restart on `dodoglass/transcode` while attempts are left, else Failed |
//!
//! What no message tells, the job check finds out ([`check`]).
//!
//! Each message is acknowledged once handled; one that could not be handled
//! (database, storage, broker) is not, so it comes again. Handling the same
//! message twice changes nothing.

mod check;
mod s3_event;
mod workers;

use std::sync::Arc;

use anyhow::Result;
use dodoglass_ids::{
    JobEvent, JobMessage, ManifestKeys, ObjectVersion, is_video_name, task_id_from_key,
};
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt};
use tokio::sync::Mutex;
use tracing::{error, info, warn};

use crate::catalogue::{AdminRestart, Catalogue, JobView, Manifests, RestartDue};
use crate::ports::broker::{BrokerMessage, BrokerMessages, Source, TranscodeTasks};
use crate::ports::clock::Clock;
use crate::queue::{Priority, Queue};
use workers::{Registration, Workers};

/// Tracks jobs and restarts them; shared by the listener and the admin API.
#[derive(Clone)]
pub struct Jobs {
    catalogue: Catalogue,
    /// The TMDB queue, which placed entries go to.
    queue: Queue,
    ingest: Arc<dyn ObjectStore>,
    tasks: Arc<dyn TranscodeTasks>,
    /// The `final` bucket's name, the first part of stored manifest keys.
    final_bucket: String,
    clock: Arc<dyn Clock>,
    /// Who is registered. Locked while a message is handled, a check runs or
    /// an admin restarts a job, so that no job is restarted twice at once.
    workers: Arc<Mutex<Workers>>,
}

/// What an admin's restart did.
pub enum Restarted {
    Done(JobView),
    NotFound,
    Refused(String),
}

/// Handles messages until the source closes.
pub async fn run(mut messages: impl BrokerMessages, jobs: Jobs) {
    while let Some(message) = messages.next().await {
        jobs.handle(message).await;
    }
}

impl Jobs {
    pub fn new(
        catalogue: Catalogue,
        queue: Queue,
        ingest: Arc<dyn ObjectStore>,
        tasks: Arc<dyn TranscodeTasks>,
        final_bucket: &str,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Jobs {
            catalogue,
            queue,
            ingest,
            tasks,
            final_bucket: final_bucket.into(),
            clock,
            workers: Arc::default(),
        }
    }

    async fn handle(&self, message: BrokerMessage) {
        let mut workers = self.workers.lock().await;
        let handled = match &message.source {
            Source::Ingest => self.uploads(&message.payload).await,
            Source::Jobs => self.job_event(&message.payload).await,
            Source::Worker(worker) if message.payload.is_empty() => {
                workers.gone(worker);
                self.worker_gone(worker).await
            }
            Source::Worker(worker) => {
                workers.registered(worker, Registration::read(&message.payload));
                Ok(())
            }
            Source::Connected => {
                workers.connected(self.clock.now_ms());
                Ok(())
            }
            Source::Disconnected => {
                workers.disconnected();
                Ok(())
            }
        };
        match self.catalogue.held_slots().await {
            Ok(held) => workers.note_room(&held, self.clock.now_ms()),
            Err(e) => error!(error = format!("{e:#}"), "could not read the jobs"),
        }
        match handled {
            Ok(()) => message.ack(),
            // Not acknowledged: the broker delivers it again after a reconnect.
            Err(e) => {
                error!(source = ?message.source, error = format!("{e:#}"), "could not handle message")
            }
        }
    }

    async fn uploads(&self, payload: &[u8]) -> Result<()> {
        let objects = match s3_event::objects(payload) {
            Ok(objects) => objects,
            Err(reason) => {
                warn!(%reason, "ignored message on the ingest topic");
                return Ok(());
            }
        };
        for object in objects {
            if !is_video_name(&object.key) {
                continue;
            }
            info!(key = %object.key, "upload");
            self.catalogue
                .upload_seen(
                    ObjectVersion {
                        bucket: object.bucket,
                        key: object.key,
                        etag: object.etag,
                    },
                    object.uploaded_ms,
                )
                .await?;
        }
        Ok(())
    }

    async fn job_event(&self, payload: &[u8]) -> Result<()> {
        let message: JobMessage<ObjectVersion> = match serde_json::from_slice(payload) {
            Ok(message) => message,
            Err(e) => {
                // Also a transcoder working on local files (mock PubSub).
                warn!(reason = %e, "ignored message on the jobs topic");
                return Ok(());
            }
        };
        let JobMessage {
            task: id,
            worker,
            input,
            event,
            time_ms,
        } = message;
        if task_id_from_key(&input.key) != id {
            warn!(job = %id, key = %input.key, "job event whose task id does not fit its key: ignored");
            return Ok(());
        }
        match event {
            JobEvent::Accepted => {
                info!(job = %id, %worker, "running");
                let at = i64::try_from(time_ms).unwrap_or(i64::MAX);
                self.catalogue.job_accepted(&id, input, &worker, at).await
            }
            JobEvent::Completed { manifests } => {
                let key = input.key.clone();
                if self.catalogue.job_completed(&id, input, &worker).await? {
                    let entries = self
                        .catalogue
                        .output_seen(&key, self.manifests(manifests))
                        .await?;
                    self.queue.push_all(entries, Priority::New);
                    info!(job = %id, %key, "done: Media file ready");
                }
                Ok(())
            }
            JobEvent::Failed { error } => {
                warn!(job = %id, %worker, %error, "attempt failed");
                let due = self
                    .catalogue
                    .job_failed(&id, input, &worker, error)
                    .await?;
                self.restart_all(due).await
            }
        }
    }

    async fn worker_gone(&self, worker: &str) -> Result<()> {
        let due = self.catalogue.worker_gone(worker).await?;
        if !due.is_empty() {
            warn!(%worker, jobs = due.len(), "transcoder gone: restarting its jobs");
        }
        self.restart_all(due).await
    }

    async fn restart_all(&self, due: impl IntoIterator<Item = RestartDue>) -> Result<()> {
        for due in due {
            self.restart(&due).await?;
        }
        Ok(())
    }

    /// Publishes `due` on `dodoglass/transcode` if its upload is still in
    /// `ingest` in the version the job is for; closes the job otherwise.
    async fn restart(&self, due: &RestartDue) -> Result<()> {
        let path = Path::parse(&due.input.key)?;
        let reason = match self.ingest.head(&path).await {
            Err(object_store::Error::NotFound { .. }) => Some("the upload is no longer in ingest"),
            Err(e) => return Err(e.into()),
            Ok(meta) if !same_etag(meta.e_tag.as_deref(), due.input.etag.as_deref()) => {
                Some("ingest holds another version of the upload")
            }
            Ok(_) => None,
        };
        if let Some(reason) = reason {
            warn!(job = %due.id, reason, "job closed");
            return self.catalogue.job_closed(&due.id, reason).await;
        }
        self.tasks.publish(&due.input).await?;
        self.catalogue.job_restarted(due).await?;
        info!(job = %due.id, "published on the transcode topic");
        Ok(())
    }

    /// `POST /admin/jobs/<id>/restart`.
    pub async fn admin_restart(&self, id: &str) -> Result<Restarted> {
        let _no_check_now = self.workers.lock().await;
        let due = match self.catalogue.admin_restart(id).await? {
            AdminRestart::Due(due) => due,
            AdminRestart::NotFound => return Ok(Restarted::NotFound),
            AdminRestart::Refused(state) => {
                return Ok(Restarted::Refused(format!(
                    "the job is {}: there is nothing to restart",
                    state.as_str()
                )));
            }
        };
        self.restart(&due).await?;
        match self.catalogue.job(id).await? {
            Some(job) => Ok(Restarted::Done(job)),
            None => Ok(Restarted::NotFound),
        }
    }

    /// Manifest keys in `final` as stored: `<final bucket>/<key>`.
    fn manifests(&self, keys: ManifestKeys) -> Manifests {
        let key = |k: String| format!("{}/{k}", self.final_bucket);
        Manifests {
            hls: keys.hls.map(key),
            dash: keys.dash.map(key),
        }
    }
}

/// eTags compare without the quotes S3 puts around them.
fn same_etag(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.trim_matches('"') == b.trim_matches('"'),
        // Without an eTag to compare, the upload being there is enough.
        _ => true,
    }
}
