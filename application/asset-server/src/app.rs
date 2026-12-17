//! Builds the asset server from its parts. `main` and the tests use the same
//! constructor; only the ports differ.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use axum::Router;
use tokio::task::JoinHandle;
use tracing::error;

use crate::catalogue::Catalogue;
use crate::db::Db;
use crate::jobs::Jobs;
use crate::matcher::Matcher;
use crate::ports::broker::{BrokerMessages, TranscodeTasks};
use crate::ports::clock::Clock;
use crate::ports::storage::Buckets;
use crate::ports::tmdb::Tmdb;
use crate::queue::{self, Limited, Limiter, Queue, Urgency, Worker};
use crate::reconcile::Reconciler;
use crate::{http, jobs};

#[derive(Debug, Clone)]
pub struct Config {
    /// SQLite file path, or an SQLite URI.
    pub database: String,
    /// The name of the `final` bucket, the first part of manifest keys.
    pub final_bucket: String,
    /// Ratings older than this are fetched again by the rating sweep.
    pub rating_max_age: Duration,
    /// TMDB requests in flight at most (queued jobs and admins together).
    pub tmdb_concurrency: usize,
    /// TMDB requests started per second at most.
    pub tmdb_rate: usize,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            database: "assets.db".into(),
            final_bucket: "final".into(),
            rating_max_age: queue::RATING_MAX_AGE,
            tmdb_concurrency: queue::TMDB_CONCURRENCY,
            tmdb_rate: queue::TMDB_RATE,
        }
    }
}

pub struct App {
    db: Db,
    catalogue: Catalogue,
    reconciler: Reconciler,
    jobs: Jobs,
    /// The admin's lookups: ahead of the queue at the limiter.
    admin_matcher: Matcher,
    worker: Worker,
    assets: Arc<dyn object_store::ObjectStore>,
}

impl App {
    /// Opens the database (running migrations), then reconciles once, so
    /// that outputs gone (or back) while the asset server was down are
    /// noticed, and fills the TMDB queue with everything due. Restarts of
    /// Transcode jobs go to `tasks`.
    pub async fn start(
        config: Config,
        buckets: Buckets,
        clock: Arc<dyn Clock>,
        tmdb: Arc<dyn Tmdb>,
        tasks: Arc<dyn TranscodeTasks>,
    ) -> Result<App> {
        let database = config.database.clone();
        let db = tokio::task::spawn_blocking(move || Db::open(&database)).await??;
        let catalogue = Catalogue::new(db.clone(), clock.clone(), buckets.final_.clone());
        let queue = Queue::new();
        let reconciler = Reconciler::new(catalogue.clone(), buckets.final_, &config.final_bucket);
        let jobs = Jobs::new(
            catalogue.clone(),
            queue.clone(),
            buckets.ingest,
            tasks,
            &config.final_bucket,
            clock.clone(),
        );
        let limiter = Arc::new(Limiter::new(
            clock.clone(),
            config.tmdb_concurrency,
            config.tmdb_rate,
        ));
        let matcher = |urgency| {
            let limited = Limited::new(tmdb.clone(), limiter.clone(), urgency);
            Matcher::new(
                catalogue.clone(),
                Arc::new(limited),
                buckets.assets.clone(),
                queue.clone(),
            )
        };
        let (queued_matcher, admin_matcher) = (matcher(Urgency::Queued), matcher(Urgency::Admin));
        let worker = Worker::new(
            queue,
            queued_matcher,
            catalogue.clone(),
            clock,
            config.tmdb_concurrency,
            config.rating_max_age,
        );
        let app = App {
            db,
            catalogue,
            reconciler,
            jobs,
            admin_matcher,
            worker,
            assets: buckets.assets,
        };
        app.reconcile().await?;
        app.worker.fill_from_catalogue().await?;
        Ok(app)
    }

    pub fn router(&self) -> Router {
        let state = http::ApiState {
            catalogue: self.catalogue.clone(),
            matcher: self.admin_matcher.clone(),
            jobs: self.jobs.clone(),
        };
        http::router(state, self.assets.clone())
    }

    /// Works off the TMDB queue until it is empty.
    pub async fn drain_tmdb_queue(&self) -> Result<()> {
        self.worker.drain().await
    }

    /// Works off the TMDB queue whenever something is queued or a retry is
    /// due.
    pub fn spawn_tmdb_worker(&self) -> JoinHandle<()> {
        self.worker.clone().spawn()
    }

    /// One rating sweep: queues every Rating older than the maximum age.
    pub async fn sweep_ratings(&self) -> Result<()> {
        self.worker.sweep_ratings().await.map(|_| ())
    }

    /// Runs a rating sweep now and then every `interval`.
    pub fn spawn_periodic_rating_sweep(&self, interval: Duration) -> JoinHandle<()> {
        let worker = self.worker.clone();
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(interval);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                if let Err(e) = worker.sweep_ratings().await {
                    error!(error = format!("{e:#}"), "rating sweep failed");
                }
            }
        })
    }

    /// One reconcile pass.
    pub async fn reconcile(&self) -> Result<()> {
        self.reconciler.run_once().await
    }

    /// Handles the broker's messages (uploads, job events, workers) from
    /// `messages` until it closes.
    pub fn spawn_job_listener(&self, messages: impl BrokerMessages) -> JoinHandle<()> {
        tokio::spawn(jobs::run(messages, self.jobs.clone()))
    }

    /// One check that the open Transcode jobs are still backed by something.
    pub async fn check_jobs(&self) -> Result<()> {
        self.jobs.check().await
    }

    /// Checks the open Transcode jobs every `interval`.
    pub fn spawn_periodic_job_check(&self, interval: Duration) -> JoinHandle<()> {
        let jobs = self.jobs.clone();
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(interval);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticks.tick().await;
                if let Err(e) = jobs.check().await {
                    error!(error = format!("{e:#}"), "job check failed");
                }
            }
        })
    }

    /// Reconciles every `interval` (the first pass after one interval:
    /// [`start`](App::start) already did one).
    pub fn spawn_periodic_reconcile(&self, interval: Duration) -> JoinHandle<()> {
        let reconciler = self.reconciler.clone();
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(interval);
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticks.tick().await;
            loop {
                ticks.tick().await;
                if let Err(e) = reconciler.run_once().await {
                    error!(error = format!("{e:#}"), "reconcile failed");
                }
            }
        })
    }

    /// The database handle; the database stays open while one is held.
    pub fn database(&self) -> Db {
        self.db.clone()
    }
}
