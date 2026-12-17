//! The job check (ADR 0008), every minute: are the open jobs still backed by
//! something real? It catches what no message tells:
//!
//! - **Running on a transcoder that is gone** without its last will (the
//!   broker went down with it): the attempt ended, as with a last will.
//! - **Queued, but its message is lost**: no transcoder was connected, or one
//!   died holding it. It is published again; not a failed attempt.
//!
//! The broker gives a job to a busy transcoder although another is idle, so
//! a Queued job may just be waiting. Only once no transcoder has been full
//! for a while can none be holding it back.

use std::time::Duration;

use anyhow::Result;
use tracing::{error, warn};

use super::Jobs;
use super::workers::Backing;
use crate::catalogue::{Held, JobState};

/// How long a transcoder may be unregistered before its jobs are restarted.
/// It notices a broken connection within its keep-alive (up to 60 s) and
/// reconnects every 2 s.
const GONE_AFTER: Duration = Duration::from_secs(120);
/// How long a job is Queued, with no transcoder full, before its message
/// counts as lost. `accepted` takes a transcoder with a free slot seconds.
const LOST_AFTER: Duration = Duration::from_secs(60);

impl Jobs {
    /// One check. Never at the same time as a message is handled.
    pub async fn check(&self) -> Result<()> {
        let mut workers = self.workers.lock().await;
        let held = self.catalogue.held_slots().await?;
        for job in held.iter().filter(|h| h.state == JobState::Running) {
            let gone = match workers.backing(job) {
                None => return Ok(()), // the broker is away: nothing is known
                Some(Backing::Registered) => false,
                Some(Backing::Replaced) => true,
                Some(Backing::MissingSince(ms)) => self.passed(GONE_AFTER, ms),
            };
            // One job that cannot be restarted must not hold up the others.
            if gone && let Err(e) = self.abandon(job, workers.none_registered()).await {
                error!(job = %job.id, error = format!("{e:#}"), "could not restart");
            }
        }

        workers.note_room(&self.catalogue.held_slots().await?, self.clock.now_ms());
        let Some(room_since) = workers.room_since_ms() else {
            return Ok(()); // no transcoder, or the jobs may be waiting for a full one
        };
        if !self.passed(LOST_AFTER, room_since) {
            return Ok(());
        }
        let before = self.clock.now_ms() - LOST_AFTER.as_millis() as i64;
        for lost in self.catalogue.queued_since(before).await? {
            warn!(job = %lost.id, "no transcoder took it: publishing it again");
            if let Err(e) = self.restart(&lost).await {
                error!(job = %lost.id, error = format!("{e:#}"), "could not publish it again");
            }
        }
        Ok(())
    }

    /// The transcoder of Running job `job` is gone. With `nobody` there to
    /// take the restart it is not published: it would be lost. The job is
    /// Queued and goes out once a transcoder registers.
    async fn abandon(&self, job: &Held, nobody: bool) -> Result<()> {
        warn!(job = %job.id, worker = %job.worker, "transcoder gone without a last will");
        let Some(due) = self.catalogue.job_abandoned(&job.id).await? else {
            return Ok(());
        };
        if nobody {
            return self.catalogue.job_restarted(&due).await;
        }
        self.restart(&due).await
    }

    fn passed(&self, wait: Duration, since_ms: i64) -> bool {
        self.clock.now_ms() - since_ms >= wait.as_millis() as i64
    }
}
