//! Who a caller is: the [`Identify`] contract, the one place that decides
//! who someone is and what they may do, for the MCP endpoints and the web
//! page alike. Admission has already let the caller in, and hands on the
//! [`Principal`] it was admitted as; `Identify` takes it from there, and a
//! caller becomes the swarm it acts in and its actor, or a refusal.
//!
//! It is a contract: each product brings its own implementation, as
//! kkt-identity-keymode's `KeyMode` is kashkeshet's. A stand-in for tests,
//! [`testing::FixedIdentify`], is behind the `testing` feature.
//!
//! Each surface reads the principal off its own requests and passes it in.

use kkt_admission::Principal;
use kkt_api_agent::Api;
use kkt_records::{Agent, Operator, OrgId, SwarmId, UserId};
use std::future::Future;
use std::pin::Pin;

/// A future an [`Identify`] implementation returns.
pub type Identifying<'a, T> = Pin<Box<dyn Future<Output = kkt_records::Result<T>> + Send + 'a>>;

/// What a caller was identified as: the swarm it acts in, and who acts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identified<A> {
    pub swarm: SwarmId,
    pub actor: A,
}

/// How each caller becomes (swarm, actor), or a refusal. A refusal is a
/// [`kkt_records::RuleError`]; each surface gives it to the caller in its own way.
pub trait Identify: Send + Sync {
    /// An agent tool call carrying `token`, from a caller admitted as
    /// `principal`: the avatar it acts as, and in which swarm. `tokens`
    /// looks the token up, in whichever swarm the implementation chooses.
    /// The swarm returned must be the one the avatar was found in: the call
    /// acts there.
    fn avatar<'a>(
        &'a self,
        tokens: &'a dyn Tokens,
        principal: &'a Principal,
        token: Option<&'a str>,
    ) -> Identifying<'a, Identified<Agent>>;

    /// `register` or `reclaim`, from a caller admitted as `principal`: the
    /// swarm the avatar is registered or reclaimed in, or why neither may
    /// be done.
    fn newcomer<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, SwarmId>;

    /// The org of a caller admitted as `principal` with no avatar token,
    /// such as one listing the lanes it might take, or a refusal.
    fn org<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, OrgId>;

    /// `register`, from a caller admitted as `principal`: the user who will
    /// own the new avatar, or a refusal. A user of the org of the swarm
    /// [`Identify::newcomer`] names.
    fn newcomer_owner<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, UserId>;

    /// The operator a caller admitted as `principal` acts as, and in which
    /// swarm, or why it is not an operator. Asked by the admin endpoint for
    /// each call, and by the web page for each request.
    fn operator<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, Identified<Operator>>;
}

/// What [`Identify::avatar`] looks an agent's token up with.
pub trait Tokens: Send + Sync {
    /// The avatar `token` names in `swarm`, or the refusal the agent
    /// operations give for it, such as `unauthenticated`.
    fn authenticate<'a>(&'a self, swarm: SwarmId, token: Option<&'a str>)
    -> Identifying<'a, Agent>;
}

/// The agent operations as [`Tokens`]: a token is looked up by
/// [`Api::in_swarm`]'s `authenticate` in the swarm asked for.
pub struct ApiTokens<'a>(pub &'a dyn Api);

impl Tokens for ApiTokens<'_> {
    fn authenticate<'a>(
        &'a self,
        swarm: SwarmId,
        token: Option<&'a str>,
    ) -> Identifying<'a, Agent> {
        Box::pin(async move { self.0.in_swarm(swarm).authenticate(token).await })
    }
}

#[cfg(any(test, feature = "testing"))]
pub mod testing {
    use super::*;
    use kkt_records::{Code, RuleError};

    /// A stand-in [`Identify`] for tests: the avatar, swarm and operator
    /// each call is given, set up front. Every caller acts in the one
    /// swarm, in `org_main`, and registers avatars for `user_main`; an agent
    /// call is the avatar given, whatever its token; a call
    /// for an avatar or operator that was not given is refused as
    /// unauthenticated.
    pub struct FixedIdentify {
        pub swarm: SwarmId,
        pub avatar: Option<Agent>,
        pub operator: Option<Operator>,
    }

    fn refused(what: &str) -> RuleError {
        RuleError::new(
            Code::Unauthenticated,
            format!("this test identity has no {what}"),
        )
    }

    impl Identify for FixedIdentify {
        fn avatar<'a>(
            &'a self,
            _tokens: &'a dyn Tokens,
            _principal: &'a Principal,
            _token: Option<&'a str>,
        ) -> Identifying<'a, Identified<Agent>> {
            Box::pin(async move {
                let actor = self.avatar.clone().ok_or_else(|| refused("avatar"))?;
                Ok(Identified {
                    swarm: self.swarm.clone(),
                    actor,
                })
            })
        }

        fn newcomer<'a>(&'a self, _principal: &'a Principal) -> Identifying<'a, SwarmId> {
            Box::pin(async move { Ok(self.swarm.clone()) })
        }

        fn org<'a>(&'a self, _principal: &'a Principal) -> Identifying<'a, OrgId> {
            Box::pin(async { Ok(OrgId::main()) })
        }

        fn newcomer_owner<'a>(&'a self, _principal: &'a Principal) -> Identifying<'a, UserId> {
            Box::pin(async { Ok(UserId::main()) })
        }

        fn operator<'a>(
            &'a self,
            _principal: &'a Principal,
        ) -> Identifying<'a, Identified<Operator>> {
            Box::pin(async move {
                let actor = self.operator.clone().ok_or_else(|| refused("operator"))?;
                Ok(Identified {
                    swarm: self.swarm.clone(),
                    actor,
                })
            })
        }
    }
}

#[cfg(test)]
mod tests;
