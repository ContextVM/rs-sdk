//! Lets each signed inbound event through once, and only while it is fresh.
//!
//! A signed event can be kept and delivered again, inside a new gift wrap if
//! need be, so the signature alone does not say that the sender is asking now.
//!
//! One repeat is let through: the same plaintext event delivered again. Relays
//! redeliver, the relay pool drops those it has seen, and the request pipeline
//! is written to cope with the rest.

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use nostr_sdk::prelude::{EventId, Timestamp};

/// How far before the server's start an event may be dated, for clock skew.
const START_SKEW_SECS: u64 = 5;

/// Why an event was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// Dated outside the window, or before this server started.
    NotFresh,
    /// Already acted on.
    Repeated,
}

#[derive(Debug)]
pub(crate) struct ReplayGuard {
    window: u64,
    capacity: usize,
    /// Events dated before this are refused. Starts at the server's start and
    /// rises when an id has to be forgotten to make room.
    floor: u64,
    /// Signed event id, and whether it first arrived in a gift wrap.
    ids: HashMap<EventId, bool>,
    by_age: BTreeSet<(u64, EventId)>,
}

impl ReplayGuard {
    pub(crate) fn new(window: Duration, capacity: usize, started_at: Timestamp) -> Self {
        Self {
            window: window.as_secs(),
            capacity,
            floor: started_at.as_secs().saturating_sub(START_SKEW_SECS),
            ids: HashMap::new(),
            by_age: BTreeSet::new(),
        }
    }

    /// Whether an event dated `created_at` may be considered at all.
    pub(crate) fn is_fresh(&self, created_at: Timestamp, now: Timestamp) -> bool {
        let (created_at, now) = (created_at.as_secs(), now.as_secs());
        created_at >= self.floor && created_at.abs_diff(now) <= self.window
    }

    /// Records the event, refusing one that was recorded before.
    pub(crate) fn admit(
        &mut self,
        id: EventId,
        created_at: Timestamp,
        wrapped: bool,
        now: Timestamp,
    ) -> Result<(), Refusal> {
        if !self.is_fresh(created_at, now) {
            return Err(Refusal::NotFresh);
        }
        if let Some(&first_wrapped) = self.ids.get(&id) {
            return if wrapped || first_wrapped {
                Err(Refusal::Repeated)
            } else {
                Ok(())
            };
        }
        // Ids of events too old to pass `is_fresh` need no memory.
        let oldest = now.as_secs().saturating_sub(self.window);
        while let Some(&(at, old)) = self.by_age.first() {
            if at >= oldest && self.ids.len() < self.capacity {
                break;
            }
            self.by_age.pop_first();
            self.ids.remove(&old);
            if at >= oldest {
                // Forgotten while still fresh: refuse everything that old.
                self.floor = self.floor.max(at + 1);
            }
        }
        if created_at.as_secs() < self.floor {
            return Err(Refusal::NotFresh);
        }
        self.ids.insert(id, wrapped);
        self.by_age.insert((created_at.as_secs(), id));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Duration = Duration::from_secs(100);

    fn id(n: u8) -> EventId {
        EventId::from_byte_array([n; 32])
    }

    fn at(secs: u64) -> Timestamp {
        Timestamp::from(secs)
    }

    #[test]
    fn admits_an_event_once_however_it_is_wrapped() {
        let mut guard = ReplayGuard::new(WINDOW, 10, at(1_000));
        for (n, first, second) in [(1, true, true), (2, true, false), (3, false, true)] {
            assert_eq!(guard.admit(id(n), at(1_000), first, at(1_000)), Ok(()));
            assert_eq!(
                guard.admit(id(n), at(1_000), second, at(1_001)),
                Err(Refusal::Repeated),
                "{first} then {second}"
            );
        }
    }

    #[test]
    fn lets_a_plaintext_redelivery_through() {
        let mut guard = ReplayGuard::new(WINDOW, 10, at(1_000));
        assert_eq!(guard.admit(id(1), at(1_000), false, at(1_000)), Ok(()));
        assert_eq!(guard.admit(id(1), at(1_000), false, at(1_001)), Ok(()));
    }

    #[test]
    fn refuses_old_future_and_pre_start_events() {
        let mut guard = ReplayGuard::new(WINDOW, 10, at(1_000));
        for (created_at, now) in [(1_000, 1_101), (1_201, 1_100), (994, 1_000)] {
            assert_eq!(
                guard.admit(id(1), at(created_at), true, at(now)),
                Err(Refusal::NotFresh),
                "{created_at} at {now}"
            );
        }
    }

    #[test]
    fn a_flood_does_not_reopen_replay() {
        let mut guard = ReplayGuard::new(WINDOW, 2, at(1_000));
        for n in 1..=4 {
            assert_eq!(
                guard.admit(id(n), at(1_000 + u64::from(n)), true, at(1_010)),
                Ok(())
            );
        }
        assert_eq!(guard.ids.len(), 2);
        assert_eq!(
            guard.admit(id(1), at(1_001), true, at(1_010)),
            Err(Refusal::NotFresh)
        );
    }
}
