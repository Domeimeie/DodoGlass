//! The transcoders registered at the broker right now, in memory: the broker
//! sends their retained registrations again after every (re)connect.

use std::collections::HashMap;

use serde::Deserialize;

use crate::catalogue::Held;

/// What the job check needs of a registration (`dodoglass/workers/<worker>`).
#[derive(Debug, Clone, Deserialize)]
pub struct Registration {
    /// How many jobs it runs at once.
    #[serde(default = "one")]
    slots: usize,
    /// When its process started, by its own clock.
    started_ms: Option<i64>,
}

/// Without a number it counts as full soonest: nothing is published twice.
fn one() -> usize {
    1
}

impl Registration {
    pub fn read(payload: &[u8]) -> Self {
        serde_json::from_slice(payload).unwrap_or(Registration {
            slots: one(),
            started_ms: None,
        })
    }

    /// Whether this process is the one that accepted at `accepted_ms`, and
    /// not a later one under the same name.
    fn accepted(&self, accepted_ms: Option<i64>) -> bool {
        match (self.started_ms, accepted_ms) {
            (Some(started), Some(accepted)) => accepted >= started,
            _ => true,
        }
    }
}

#[derive(Default)]
pub struct Workers {
    /// `None` while the broker is away.
    connected_ms: Option<i64>,
    registered: HashMap<String, Registration>,
    /// Since when at least one transcoder is registered and none is full.
    room_since_ms: Option<i64>,
}

/// Whether the transcoder a job is Running on still runs it.
#[derive(Debug, PartialEq, Eq)]
pub enum Backing {
    Registered,
    /// Not registered, since this time at the latest.
    MissingSince(i64),
    /// A new process registered under its name.
    Replaced,
}

impl Workers {
    /// Connected at `now`: who is registered, the broker says next.
    pub fn connected(&mut self, now: i64) {
        *self = Workers {
            connected_ms: Some(now),
            ..Workers::default()
        };
    }

    pub fn disconnected(&mut self) {
        *self = Workers::default();
    }

    pub fn registered(&mut self, worker: &str, registration: Registration) {
        self.registered.insert(worker.into(), registration);
    }

    pub fn gone(&mut self, worker: &str) {
        self.registered.remove(worker);
    }

    pub fn none_registered(&self) -> bool {
        self.registered.is_empty()
    }

    /// Takes note at `now` of the slots `held` by jobs.
    pub fn note_room(&mut self, held: &[Held], now: i64) {
        let full = |(worker, registration): (&String, &Registration)| {
            let taken = held
                .iter()
                .filter(|h| h.worker == *worker && registration.accepted(h.accepted_ms))
                .count();
            taken >= registration.slots
        };
        if self.registered.is_empty() || self.registered.iter().any(full) {
            self.room_since_ms = None;
        } else {
            self.room_since_ms.get_or_insert(now);
        }
    }

    pub fn room_since_ms(&self) -> Option<i64> {
        self.room_since_ms
    }

    /// What backs a Running job; `None` while the broker is away.
    pub fn backing(&self, held: &Held) -> Option<Backing> {
        let connected_ms = self.connected_ms?;
        Some(match self.registered.get(&held.worker) {
            Some(r) if r.accepted(held.accepted_ms) => Backing::Registered,
            Some(_) => Backing::Replaced,
            None => Backing::MissingSince(connected_ms.max(held.updated_ms)),
        })
    }
}
