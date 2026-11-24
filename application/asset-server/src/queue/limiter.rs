//! The one rate limiter every TMDB request goes through (ADR 0007): at most
//! `concurrency` requests in flight, at most `rate` started in any second,
//! and none while TMDB has asked to wait (HTTP 429 with `Retry-After`).
//! Admin requests are let through ahead of every queued job's.
//!
//! It waits on the injected [`Clock`], so tests move a fake clock instead of
//! waiting. [`Limited`] puts it in front of a [`Tmdb`]: images too.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::Notify;
use tracing::warn;

use crate::ports::clock::Clock;
use crate::ports::tmdb::{
    EpisodeDetails, MovieDetails, MovieSummary, SeasonDetails, ShowDetails, ShowSummary, Tmdb,
    TmdbError,
};

/// How long to wait after HTTP 429 when TMDB sends no `Retry-After`.
pub const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(10);

/// The window [`Limiter`]'s rate counts requests in.
const WINDOW_MS: i64 = 1000;

/// Whose request it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Urgency {
    /// An admin's lookup, within its HTTP request: goes first.
    Admin,
    /// A job of the TMDB queue.
    Queued,
}

pub struct Limiter {
    clock: Arc<dyn Clock>,
    concurrency: usize,
    rate: usize,
    state: Mutex<State>,
    /// Woken whenever a request ends, an admin's starts, or a pause is set.
    changed: Notify,
}

#[derive(Default)]
struct State {
    in_flight: usize,
    /// When the last `rate` requests started (ms), oldest first.
    starts: VecDeque<i64>,
    /// No request starts before this (ms): TMDB's `Retry-After`.
    paused_until_ms: i64,
    /// Admin requests waiting for their turn: queued ones wait behind them.
    admins_waiting: usize,
}

/// A request in flight; it ends when dropped.
pub struct Permit<'a>(&'a Limiter);

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().in_flight -= 1;
        self.0.changed.notify_waiters();
    }
}

/// An admin request waiting; counted until dropped.
struct AdminWaiting<'a>(&'a Limiter);

impl Drop for AdminWaiting<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().admins_waiting -= 1;
        self.0.changed.notify_waiters();
    }
}

impl Limiter {
    /// At most `concurrency` requests in flight and `rate` per second (each
    /// at least 1).
    pub fn new(clock: Arc<dyn Clock>, concurrency: usize, rate: usize) -> Self {
        Limiter {
            clock,
            concurrency: concurrency.max(1),
            rate: rate.max(1),
            state: Mutex::default(),
            changed: Notify::new(),
        }
    }

    /// Waits until a request may start, and counts it as in flight until
    /// the permit is dropped.
    pub async fn acquire(&self, urgency: Urgency) -> Permit<'_> {
        let _waiting = (urgency == Urgency::Admin).then(|| {
            self.state.lock().unwrap().admins_waiting += 1;
            AdminWaiting(self)
        });
        loop {
            // Before looking, so that a change after the look still wakes it.
            let changed = self.changed.notified();
            let start_at = {
                let mut state = self.state.lock().unwrap();
                let behind_admin = urgency == Urgency::Queued && state.admins_waiting > 0;
                if behind_admin || state.in_flight >= self.concurrency {
                    None
                } else {
                    let mut start_at = state.paused_until_ms;
                    if state.starts.len() >= self.rate {
                        start_at = start_at.max(state.starts[0] + WINDOW_MS);
                    }
                    let now = self.clock.now_ms();
                    if now >= start_at {
                        state.in_flight += 1;
                        state.starts.push_back(now);
                        while state.starts.len() > self.rate {
                            state.starts.pop_front();
                        }
                        return Permit(self);
                    }
                    Some(start_at)
                }
            };
            match start_at {
                None => changed.await,
                Some(at) => {
                    tokio::select! {
                        _ = self.clock.sleep_until(at) => {}
                        _ = changed => {}
                    }
                }
            }
        }
    }

    /// No request starts for `wait` from now (TMDB said `Retry-After`).
    pub fn pause_for(&self, wait: Duration) {
        let until = self
            .clock
            .now_ms()
            .saturating_add(i64::try_from(wait.as_millis()).unwrap_or(i64::MAX));
        {
            let mut state = self.state.lock().unwrap();
            state.paused_until_ms = state.paused_until_ms.max(until);
        }
        self.changed.notify_waiters();
    }
}

/// A [`Tmdb`] whose every request goes through a [`Limiter`] first, as an
/// admin's or as a queued job's. HTTP 429 pauses the limiter for everyone.
pub struct Limited {
    tmdb: Arc<dyn Tmdb>,
    limiter: Arc<Limiter>,
    urgency: Urgency,
}

impl Limited {
    pub fn new(tmdb: Arc<dyn Tmdb>, limiter: Arc<Limiter>, urgency: Urgency) -> Self {
        Limited {
            tmdb,
            limiter,
            urgency,
        }
    }

    async fn limited<T>(
        &self,
        request: impl Future<Output = Result<T, TmdbError>> + Send,
    ) -> Result<T, TmdbError> {
        let _permit = self.limiter.acquire(self.urgency).await;
        let answer = request.await;
        if let Err(TmdbError::RateLimited { retry_after }) = &answer {
            let wait = retry_after.unwrap_or(DEFAULT_RETRY_AFTER);
            warn!(
                wait_s = wait.as_secs(),
                "TMDB rate limiting: pausing all requests"
            );
            self.limiter.pause_for(wait);
        }
        answer
    }
}

#[async_trait]
impl Tmdb for Limited {
    async fn search_movie(&self, name: &str, year: i32) -> Result<Vec<MovieSummary>, TmdbError> {
        self.limited(self.tmdb.search_movie(name, year)).await
    }

    async fn movie(&self, tmdb_id: i64) -> Result<MovieDetails, TmdbError> {
        self.limited(self.tmdb.movie(tmdb_id)).await
    }

    async fn search_tv(&self, name: &str, year: i32) -> Result<Vec<ShowSummary>, TmdbError> {
        self.limited(self.tmdb.search_tv(name, year)).await
    }

    async fn tv(&self, tmdb_id: i64) -> Result<ShowDetails, TmdbError> {
        self.limited(self.tmdb.tv(tmdb_id)).await
    }

    async fn season(&self, tv_id: i64, number: i32) -> Result<Option<SeasonDetails>, TmdbError> {
        self.limited(self.tmdb.season(tv_id, number)).await
    }

    async fn episode(
        &self,
        tv_id: i64,
        season: i32,
        episode: i32,
    ) -> Result<Option<EpisodeDetails>, TmdbError> {
        self.limited(self.tmdb.episode(tv_id, season, episode))
            .await
    }

    async fn image(&self, path: &str) -> Result<Vec<u8>, TmdbError> {
        self.limited(self.tmdb.image(path)).await
    }
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt;

    use super::*;
    use crate::ports::clock::FakeClock;

    fn limiter(concurrency: usize, rate: usize) -> (Arc<FakeClock>, Arc<Limiter>) {
        let clock = Arc::new(FakeClock::default());
        let limiter = Arc::new(Limiter::new(clock.clone(), concurrency, rate));
        (clock, limiter)
    }

    #[test]
    fn no_more_than_the_concurrency_are_in_flight() {
        let (_, limiter) = limiter(2, 100);
        let first = limiter.acquire(Urgency::Queued).now_or_never();
        let second = limiter.acquire(Urgency::Queued).now_or_never();
        assert!(first.is_some() && second.is_some());
        assert!(limiter.acquire(Urgency::Queued).now_or_never().is_none());
        drop(first);
        assert!(limiter.acquire(Urgency::Queued).now_or_never().is_some());
    }

    #[tokio::test]
    async fn no_more_than_the_rate_start_in_a_second() {
        let (clock, limiter) = limiter(10, 3);
        let start = clock.now_ms();
        let mut starts = Vec::new();
        for _ in 0..7 {
            drop(limiter.acquire(Urgency::Queued).await);
            starts.push(clock.now_ms() - start);
        }
        assert_eq!(starts, [0, 0, 0, 1000, 1000, 1000, 2000]);
    }

    #[tokio::test]
    async fn a_pause_holds_every_request_back() {
        let (clock, limiter) = limiter(4, 20);
        let start = clock.now_ms();
        limiter.pause_for(Duration::from_secs(5));
        drop(limiter.acquire(Urgency::Admin).await);
        assert_eq!(clock.now_ms() - start, 5000);
    }

    #[tokio::test]
    async fn an_admin_request_goes_before_waiting_queued_ones() {
        let (_, limiter) = limiter(1, 100);
        let held = limiter.acquire(Urgency::Queued).await;
        let order = Arc::new(Mutex::new(Vec::new()));
        let wait = |urgency: Urgency, name: &'static str| {
            let (limiter, order) = (limiter.clone(), order.clone());
            tokio::spawn(async move {
                let _permit = limiter.acquire(urgency).await;
                order.lock().unwrap().push(name);
            })
        };
        let queued = wait(Urgency::Queued, "queued");
        tokio::task::yield_now().await;
        let admin = wait(Urgency::Admin, "admin");
        tokio::task::yield_now().await;
        drop(held);
        queued.await.unwrap();
        admin.await.unwrap();
        assert_eq!(*order.lock().unwrap(), ["admin", "queued"]);
    }
}
