//! The current time, and waiting for a time, so that tests can move it
//! forward instead of waiting.

use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::future::BoxFuture;

pub trait Clock: Send + Sync + 'static {
    /// Milliseconds since the Unix epoch.
    fn now_ms(&self) -> i64;

    /// Waits until [`now_ms`](Self::now_ms) is `deadline_ms` or later.
    fn sleep_until(&self, deadline_ms: i64) -> BoxFuture<'_, ()>;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    fn sleep_until(&self, deadline_ms: i64) -> BoxFuture<'_, ()> {
        let wait = u64::try_from(deadline_ms.saturating_sub(self.now_ms())).unwrap_or(0);
        Box::pin(tokio::time::sleep(Duration::from_millis(wait)))
    }
}

/// A clock that only moves when told to, or when something waits for it:
/// waiting moves it forward to the deadline at once, so nothing waits in
/// real time. Starts at 2026-11-17T00:00:00Z.
pub struct FakeClock(Mutex<i64>);

impl Default for FakeClock {
    fn default() -> Self {
        FakeClock(Mutex::new(1_794_873_600_000))
    }
}

impl FakeClock {
    pub fn advance(&self, by: Duration) {
        *self.0.lock().unwrap() += by.as_millis() as i64;
    }
}

impl Clock for FakeClock {
    fn now_ms(&self) -> i64 {
        *self.0.lock().unwrap()
    }

    fn sleep_until(&self, deadline_ms: i64) -> BoxFuture<'_, ()> {
        let mut now = self.0.lock().unwrap();
        *now = (*now).max(deadline_ms);
        Box::pin(std::future::ready(()))
    }
}
