//! The TMDB queue (ADR 0007): all background TMDB work of the asset server,
//! one job per entry, worked off by one [`Worker`] behind one [`Limiter`].
//!
//! Jobs have three [`Priority`]s, first in, first out within each:
//! 1. **New**: entries without metadata (queued when a Media file is placed
//!    in them, and a matched Show's Seasons and Episodes);
//! 2. **Retry**: lookups whose backoff has run out after TMDB was
//!    unreachable, and jobs TMDB rate-limited (HTTP 429);
//! 3. **Rating**: the stale Ratings the rating sweep queues (ADR 0005).
//!
//! Queuing an entry that is already queued keeps one job, at the higher of
//! the two priorities. A job decides what to do when it runs, from the
//! catalogue (the source of truth): look the entry up if that is due, else
//! fetch its Rating if that is stale, else nothing. So the queue lives in
//! memory only; at startup it is filled again from the catalogue.

pub mod limiter;
mod worker;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

use crate::catalogue::EntryId;

pub use limiter::{DEFAULT_RETRY_AFTER, Limited, Limiter, Urgency};
pub use worker::{RATING_MAX_AGE, RATING_SWEEP_INTERVAL, TMDB_CONCURRENCY, TMDB_RATE, Worker};

/// How urgent a job is; a higher one is always taken first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Priority {
    /// A Rating older than the maximum age.
    Rating,
    /// A lookup again: its backoff ran out, or TMDB rate-limited it.
    Retry,
    /// An entry without metadata.
    New,
}

impl Priority {
    /// Highest first.
    const ALL: [Priority; 3] = [Priority::New, Priority::Retry, Priority::Rating];

    fn lane(self) -> usize {
        match self {
            Priority::New => 0,
            Priority::Retry => 1,
            Priority::Rating => 2,
        }
    }
}

/// The jobs: one lane per priority, one job per entry.
#[derive(Default)]
struct Jobs {
    lanes: [VecDeque<EntryId>; 3],
    /// The priority of every queued entry.
    queued: HashMap<EntryId, Priority>,
    /// Entries a job is running for now.
    running: HashSet<EntryId>,
    /// Entries queued again while their job ran: queued once it is done,
    /// so that one entry never has two jobs running.
    after_running: HashMap<EntryId, Priority>,
}

impl Jobs {
    /// Queues `entry` at `priority`; one already queued moves up to it if
    /// that is higher, and otherwise keeps its place.
    fn push(&mut self, entry: EntryId, priority: Priority) {
        if self.running.contains(&entry) {
            let again = self.after_running.entry(entry).or_insert(priority);
            *again = (*again).max(priority);
            return;
        }
        match self.queued.get(&entry) {
            Some(&queued) if queued >= priority => return,
            Some(&queued) => self.lanes[queued.lane()].retain(|e| *e != entry),
            None => {}
        }
        self.queued.insert(entry, priority);
        self.lanes[priority.lane()].push_back(entry);
    }

    /// The next job: the oldest of the highest priority. Its entry counts as
    /// running until [`Self::done`].
    fn pop(&mut self) -> Option<(EntryId, Priority)> {
        for priority in Priority::ALL {
            if let Some(entry) = self.lanes[priority.lane()].pop_front() {
                self.queued.remove(&entry);
                self.running.insert(entry);
                return Some((entry, priority));
            }
        }
        None
    }

    /// The job for `entry` is done; if it was queued again meanwhile, it is
    /// queued now.
    fn done(&mut self, entry: EntryId) {
        self.running.remove(&entry);
        if let Some(priority) = self.after_running.remove(&entry) {
            self.push(entry, priority);
        }
    }

    fn len(&self) -> usize {
        self.queued.len()
    }
}

/// The queue, shared by everything that queues jobs (placing, the matcher,
/// the rating sweep) and the worker that takes them.
#[derive(Clone, Default)]
pub struct Queue {
    jobs: Arc<Mutex<Jobs>>,
    pushed: Arc<Notify>,
}

impl Queue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues a job for `entry` (see [`Jobs::push`]) and wakes the worker.
    pub fn push(&self, entry: EntryId, priority: Priority) {
        self.jobs.lock().unwrap().push(entry, priority);
        self.pushed.notify_one();
    }

    /// Queues a job for each of `entries`, in order, and wakes the worker if
    /// there was any (else the worker, which calls this each round, would
    /// wake itself again and again).
    pub fn push_all(&self, entries: impl IntoIterator<Item = EntryId>, priority: Priority) {
        let mut jobs = self.jobs.lock().unwrap();
        let mut any = false;
        for entry in entries {
            jobs.push(entry, priority);
            any = true;
        }
        drop(jobs);
        if any {
            self.pushed.notify_one();
        }
    }

    /// How many jobs are queued (not counting running ones).
    pub fn len(&self) -> usize {
        self.jobs.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn pop(&self) -> Option<(EntryId, Priority)> {
        self.jobs.lock().unwrap().pop()
    }

    fn done(&self, entry: EntryId) {
        self.jobs.lock().unwrap().done(entry);
    }

    /// Waits until something is queued (at once if something was since the
    /// last wait).
    async fn pushed(&self) {
        self.pushed.notified().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: EntryId = EntryId::Movie(1);
    const B: EntryId = EntryId::Movie(2);
    const C: EntryId = EntryId::Show(1);

    fn drain(jobs: &mut Jobs) -> Vec<(EntryId, Priority)> {
        let mut taken = Vec::new();
        while let Some(job) = jobs.pop() {
            jobs.done(job.0);
            taken.push(job);
        }
        taken
    }

    #[test]
    fn higher_priorities_go_first_and_each_is_first_in_first_out() {
        let mut jobs = Jobs::default();
        jobs.push(A, Priority::Rating);
        jobs.push(B, Priority::Retry);
        jobs.push(C, Priority::New);
        jobs.push(EntryId::Season(1), Priority::New);
        assert_eq!(
            drain(&mut jobs),
            [
                (C, Priority::New),
                (EntryId::Season(1), Priority::New),
                (B, Priority::Retry),
                (A, Priority::Rating),
            ]
        );
    }

    #[test]
    fn an_entry_queued_twice_is_one_job_at_the_higher_priority() {
        let mut jobs = Jobs::default();
        jobs.push(A, Priority::Rating);
        jobs.push(B, Priority::Rating);
        jobs.push(A, Priority::New);
        jobs.push(B, Priority::Rating);
        jobs.push(A, Priority::Retry);
        assert_eq!(jobs.len(), 2);
        assert_eq!(
            drain(&mut jobs),
            [(A, Priority::New), (B, Priority::Rating)]
        );
    }

    #[test]
    fn an_entry_queued_while_its_job_runs_waits_for_it() {
        let mut jobs = Jobs::default();
        jobs.push(A, Priority::New);
        assert_eq!(jobs.pop(), Some((A, Priority::New)));
        jobs.push(A, Priority::Rating);
        jobs.push(A, Priority::Retry);
        assert_eq!(jobs.pop(), None);
        jobs.done(A);
        assert_eq!(drain(&mut jobs), [(A, Priority::Retry)]);
    }
}
