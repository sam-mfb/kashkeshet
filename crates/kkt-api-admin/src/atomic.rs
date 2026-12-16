use crate::Via;
use kkt_db::Connection;
use kkt_records::{Agent, Answer, Operator, RuleError, SwarmId, UserId};

/// Core changes that commit with a product's own rows.
#[non_exhaustive]
pub enum AtomicChange {
    /// Creates an avatar with no token, recovery code, or channel membership.
    CreateAvatar(NewAvatar),
    /// Permanently deactivates an avatar and sends `words` to its channels.
    Deactivate { handle: String, words: String },
}

/// An avatar to create in the initiator's swarm.
pub struct NewAvatar {
    pub owner: UserId,
    /// The parent must have the same owner.
    pub parent: Option<String>,
    /// Checked as in registration. `None` draws a handle.
    pub proposed: Option<String>,
    pub lane: Option<String>,
    pub description: Option<String>,
}

/// Who started a change and the swarm it acts in.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Initiator {
    /// An operator acting in the swarm bound to its identity.
    Operator(Operator),
    /// An avatar creating a child in its own swarm.
    Avatar { swarm: SwarmId, agent: Agent },
    /// The product acting in this swarm on its own behalf.
    Server { swarm: SwarmId },
}

/// The result of the core change, also passed to the product write.
#[non_exhaustive]
pub enum AtomicOutcome {
    Avatar(Agent),
    Deactivated,
}

/// Runs after the core change in the same transaction, with its full database
/// connection. The product writes its own rows. An error rolls back both writes.
pub type ProductWrite =
    Box<dyn FnOnce(&Connection<'_>, &AtomicOutcome) -> Result<(), RuleError> + Send>;

pub trait Atomic: Send + Sync {
    /// Makes `change` in the initiator's swarm and runs `write` in one transaction.
    fn apply(
        &self,
        by: Initiator,
        via: Via,
        change: AtomicChange,
        write: ProductWrite,
    ) -> Answer<'_, AtomicOutcome>;
}
