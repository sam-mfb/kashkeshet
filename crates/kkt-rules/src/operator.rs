//! The operator as an actor: whoever runs the server, acting through the
//! web page or the admin endpoint. An [`Operator`] carries what it may do,
//! its [`Permission`]s, which the rules check, never which surface asked;
//! and an [`Audit`] record of where the request came from, which the rules
//! store with what it changes and which [`OperatorWording`] turns into the
//! words of a notice. The edges that admit a caller build its `Operator`.
//!
//! Every rule an operator asks for has a level, a [`Scope`]: channels,
//! avatars, memory and messages are the swarm's; lanes the org's; the server
//! announcement and server runs the server's. The rule checks that the
//! operator holds the permission and reaches that level. An operator bound
//! to a swarm finds nothing in any other.

use super::*;

/// The words a notice uses for an operator, such as "The operator" or
/// "The operator (via sentinel)". The rules write notices but do not word
/// the operator: this is given to them.
pub trait OperatorWording: Send + Sync {
    /// How a notice names the operator that made a change, at the start of
    /// a sentence.
    fn operator(&self, audit: &Audit) -> String;
}

/// Refuses, in `swarm`, an operator bound to another swarm, as `not_found`;
/// then one that lacks `permission` or does not reach `level`.
fn check(swarm: &SwarmId, operator: &Operator, permission: Permission, level: Scope) -> Result<()> {
    if operator.swarm().is_some_and(|bound| bound != swarm) {
        return Err(RuleError::new(Code::NotFound, "no such swarm"));
    }
    operator.may_at(permission, level)
}

impl Rules {
    /// Whether `operator` may do, here, what needs `permission` at `level`.
    /// Each rule an operator asks for calls this, or
    /// [`Rules::may_change`], before anything else.
    pub(super) fn may(
        &self,
        operator: &Operator,
        permission: Permission,
        level: Scope,
    ) -> Result<()> {
        if self.inner.product && operator.swarm().is_none() {
            return Err(RuleError::new(Code::NotFound, "no such swarm"));
        }
        check(&self.swarm, operator, permission, level)
    }

    /// Whether `actor` may make a change at `level`: for an operator, with
    /// [`Permission::Change`]. What an avatar may change is each rule's own
    /// to say.
    pub(super) fn may_change(&self, actor: &Actor, level: Scope) -> Result<()> {
        match actor {
            Actor::Avatar(_) => Ok(()),
            Actor::Operator(operator) => self.may(operator, Permission::Change, level),
        }
    }
}

impl DirectAccess {
    /// As [`Rules::may`], for what a command does on the database directly.
    pub(super) fn may(
        &self,
        operator: &Operator,
        permission: Permission,
        level: Scope,
    ) -> Result<()> {
        check(&self.db.swarm, operator, permission, level)
    }
}
