use crate::Via;
use kkt_records::{Answer, SwarmId, UserId};

/// Access to end promptly after a product commits a change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ending {
    /// A user's feeds and its avatars' waits in `swarm`.
    User { swarm: SwarmId, user: UserId },
    /// One avatar's waits in `swarm`.
    Avatar { swarm: SwarmId, handle: String },
}

pub trait Endings: Send + Sync {
    /// Checks that every named swarm exists, then ends the covered waits and
    /// feeds without changing stored data. Absent users, avatars, waits, and
    /// feeds are allowed.
    fn end(&self, via: Via, endings: Vec<Ending>) -> Answer<'_, ()>;
}
