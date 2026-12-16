//! [`Held`], the answers `Identify` has already given for a call. kkt's
//! tools ask who the caller is themselves; run with these, they act for
//! exactly the caller the result is checked against afterwards.

use kkt_admission::Principal;
use kkt_api_agent::{Agent, Code, Operator, OrgId, RuleError, SwarmId, UserId};
use kkt_identity::{CredentialId, Identified, Identify, Identifying, Tokens};

/// The answers given for one call. A question that was not asked for it is
/// refused as `internal`.
#[derive(Clone, Default)]
pub(super) struct Held {
    pub avatar: Option<Identified<Agent>>,
    pub newcomer: Option<SwarmId>,
    pub owner: Option<UserId>,
    pub org: Option<OrgId>,
    pub operator: Option<Identified<Operator>>,
}

/// `answer`, or the refusal of a question that was not asked.
fn given<T: Clone + Send + Sync>(answer: &Option<T>) -> Identifying<'_, T> {
    Box::pin(async move { answer.clone().ok_or_else(not_asked) })
}

fn not_asked() -> RuleError {
    RuleError::new(
        Code::Internal,
        "a tool asked who is calling in a way its call was not checked for",
    )
}

impl Identify for Held {
    fn avatar<'a>(
        &'a self,
        _tokens: &'a dyn Tokens,
        _principal: &'a Principal,
        _token: Option<&'a str>,
    ) -> Identifying<'a, Identified<Agent>> {
        given(&self.avatar)
    }

    fn newcomer<'a>(&'a self, _principal: &'a Principal) -> Identifying<'a, SwarmId> {
        given(&self.newcomer)
    }

    fn org<'a>(&'a self, _principal: &'a Principal) -> Identifying<'a, OrgId> {
        given(&self.org)
    }

    fn newcomer_owner<'a>(&'a self, _principal: &'a Principal) -> Identifying<'a, UserId> {
        given(&self.owner)
    }

    fn operator<'a>(&'a self, _principal: &'a Principal) -> Identifying<'a, Identified<Operator>> {
        given(&self.operator)
    }

    fn operator_in<'a>(
        &'a self,
        _principal: &'a Principal,
        _swarm: SwarmId,
    ) -> Identifying<'a, Identified<Operator>> {
        Box::pin(async { Err(not_asked()) })
    }

    fn operators_in<'a>(
        &'a self,
        _principal: &'a Principal,
        _swarms: &'a [SwarmId],
    ) -> Identifying<'a, Vec<Identified<Operator>>> {
        Box::pin(async { Err(not_asked()) })
    }

    fn credential<'a>(
        &'a self,
        _principal: &'a Principal,
    ) -> Identifying<'a, Option<CredentialId>> {
        Box::pin(async { Err(not_asked()) })
    }
}
