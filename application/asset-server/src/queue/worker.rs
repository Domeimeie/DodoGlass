//! The worker: takes the jobs of the TMDB queue, highest priority first, and
//! runs up to `concurrency` of them at once (each request also goes through
//! the [`Limiter`](super::Limiter)). It also fills the queue from the
//! catalogue: new entries and due retries before each round of work (and at
//! startup), stale Ratings when the rating sweep runs.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::task::{JoinHandle, JoinSet};
use tracing::{error, info};

use super::{Priority, Queue};
use crate::catalogue::{Catalogue, EntryId, PendingLookup, StaleRating};
use crate::matcher::{Matcher, Seasons};
use crate::ports::clock::Clock;

/// Ratings older than this are fetched again: 7 days.
pub const RATING_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

/// How often the rating sweep queues the stale Ratings: hourly.
pub const RATING_SWEEP_INTERVAL: Duration = Duration::from_secs(3600);

/// TMDB requests in flight at most, default.
pub const TMDB_CONCURRENCY: usize = 4;

/// TMDB requests per second at most, default.
pub const TMDB_RATE: usize = 20;

/// How long the worker waits before trying again after an error of its own
/// (the database), rather than of TMDB.
const AFTER_ERROR: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub struct Worker {
    queue: Queue,
    matcher: Matcher,
    catalogue: Catalogue,
    clock: Arc<dyn Clock>,
    concurrency: usize,
    rating_max_age: Duration,
    /// Season details fetched while working off the queue: a Season and its
    /// Episodes share one request. Forgotten once the queue is empty.
    seasons: Seasons,
}

impl Worker {
    /// `matcher` must make its requests as [`Urgency::Queued`](super::Urgency).
    pub fn new(
        queue: Queue,
        matcher: Matcher,
        catalogue: Catalogue,
        clock: Arc<dyn Clock>,
        concurrency: usize,
        rating_max_age: Duration,
    ) -> Self {
        Worker {
            queue,
            matcher,
            catalogue,
            clock,
            concurrency: concurrency.max(1),
            rating_max_age,
            seasons: Seasons::default(),
        }
    }

    /// Fills the queue from the catalogue, as at startup: everything due as
    /// new, retry or Rating.
    pub async fn fill_from_catalogue(&self) -> Result<()> {
        self.queue_lookups().await?;
        self.sweep_ratings().await?;
        Ok(())
    }

    /// The rating sweep: queues every Rating older than the maximum age,
    /// oldest first. Returns how many.
    pub async fn sweep_ratings(&self) -> Result<usize> {
        let stale = self.catalogue.stale_ratings(self.rating_max_age).await?;
        let count = stale.len();
        self.queue
            .push_all(stale.into_iter().map(entry_of), Priority::Rating);
        if count > 0 {
            info!(count, "stale ratings queued");
        }
        Ok(count)
    }

    /// Works off the queue until it is empty (queuing the new entries and
    /// due retries first).
    pub async fn drain(&self) -> Result<()> {
        self.work().await.map(|_| ())
    }

    /// Works off the queue whenever there is something to do: when a job is
    /// queued, and when the next retry is due.
    pub fn spawn(self) -> JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let next_retry = match self.work().await {
                    Ok(next_retry) => next_retry,
                    Err(e) => {
                        error!(error = format!("{e:#}"), "TMDB queue failed");
                        Some(self.clock.now_ms() + AFTER_ERROR.as_millis() as i64)
                    }
                };
                match next_retry {
                    Some(at) => {
                        tokio::select! {
                            _ = self.queue.pushed() => {}
                            _ = self.clock.sleep_until(at) => {}
                        }
                    }
                    None => self.queue.pushed().await,
                }
            }
        })
    }

    /// Queues the new entries and the retries that are due, then runs jobs
    /// until the queue is empty. Returns when the next retry is due, if any.
    async fn work(&self) -> Result<Option<i64>> {
        let mut next_retry = self.queue_lookups().await?;
        let mut running = JoinSet::new();
        loop {
            if next_retry.is_some_and(|at| at <= self.clock.now_ms()) {
                next_retry = self.queue_lookups().await?;
            }
            while running.len() < self.concurrency {
                let Some((entry, _)) = self.queue.pop() else {
                    break;
                };
                let worker = self.clone();
                running.spawn(async move {
                    let result = worker
                        .matcher
                        .run_job(entry, worker.rating_max_age, &worker.seasons)
                        .await;
                    (entry, result)
                });
            }
            let Some(finished) = running.join_next().await else {
                break;
            };
            let (entry, result) = finished?;
            self.queue.done(entry);
            if let Err(e) = result {
                error!(?entry, error = format!("{e:#}"), "TMDB job failed");
            }
        }
        self.seasons.clear();
        self.next_retry().await
    }

    /// Queues the entries without metadata as new (in the order they were
    /// created) and the lookups whose retry is due (longest due first).
    /// Returns when the next retry not due yet is.
    async fn queue_lookups(&self) -> Result<Option<i64>> {
        let now = self.clock.now_ms();
        let pending = self.catalogue.pending_lookups().await?;
        let new = pending.iter().filter(|p| p.retry_at_ms.is_none());
        self.queue.push_all(new.map(|p| p.entry), Priority::New);
        let mut due: Vec<_> = pending
            .iter()
            .filter_map(|p| {
                p.retry_at_ms
                    .filter(|at| *at <= now)
                    .map(|at| (at, p.entry))
            })
            .collect();
        due.sort_by_key(|(at, _)| *at);
        self.queue
            .push_all(due.into_iter().map(|(_, entry)| entry), Priority::Retry);
        Ok(next_retry_after(&pending, now))
    }

    /// When to look for due retries again: the earliest retry, but at least
    /// a second from now (one that came due during the last job is picked
    /// up then; one that keeps failing for another reason is not retried in
    /// a tight loop).
    async fn next_retry(&self) -> Result<Option<i64>> {
        let pending = self.catalogue.pending_lookups().await?;
        let soonest = self.clock.now_ms() + 1000;
        Ok(pending
            .iter()
            .filter_map(|p| p.retry_at_ms)
            .min()
            .map(|at| at.max(soonest)))
    }
}

/// The earliest retry of `pending` later than `now`.
fn next_retry_after(pending: &[PendingLookup], now: i64) -> Option<i64> {
    pending
        .iter()
        .filter_map(|p| p.retry_at_ms)
        .filter(|at| *at > now)
        .min()
}

/// The job a stale Rating is fetched by.
fn entry_of(stale: StaleRating) -> EntryId {
    match stale {
        StaleRating::Movie { movie_id, .. } => EntryId::Movie(movie_id),
        StaleRating::Show { show_id, .. } => EntryId::Show(show_id),
        StaleRating::Season { season_id, .. } => EntryId::Season(season_id),
    }
}
