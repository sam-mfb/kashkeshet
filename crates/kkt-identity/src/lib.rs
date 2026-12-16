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
    /// acts there. The caller's own credential is checked before `token` is
    /// looked up, so one that is no longer good is refused whatever `token`
    /// is.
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
    ///
    /// This is also how a surface for agents asks whether the credential
    /// alone is good. A refusal as `unauthenticated` with no
    /// [`Refusal`](kkt_records::Refusal) says that it is not good for an
    /// agent: it has ended, is unknown, or is an operator's. No other fault
    /// is refused so.
    fn org<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, OrgId>;

    /// `register`, from a caller admitted as `principal`: the user who will
    /// own the new avatar, or a refusal. A user of the org of the swarm
    /// [`Identify::newcomer`] names.
    fn newcomer_owner<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, UserId>;

    /// The operator a caller admitted as `principal` acts as, and in which
    /// swarm, or why it is not an operator. Asked by the admin endpoint for
    /// each call, and by the web page for each request.
    ///
    /// This is also how a surface for operators asks whether the credential
    /// alone is good. A refusal as `unauthenticated` with no
    /// [`Refusal`](kkt_records::Refusal) says that it is not good for an
    /// operator: it has ended, is unknown, or is an agent's. A live user
    /// with no role is refused as
    /// [`LacksPermission`](kkt_records::Refusal::LacksPermission).
    fn operator<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, Identified<Operator>>;

    /// The operator a caller admitted as `principal` acts as in `swarm`, a
    /// swarm it named, bound to that swarm where the implementation has
    /// several; or a refusal: `not_found` for a swarm it may not act in, as
    /// if it did not exist.
    fn operator_in<'a>(
        &'a self,
        principal: &'a Principal,
        swarm: SwarmId,
    ) -> Identifying<'a, Identified<Operator>>;

    /// The operator a caller admitted as `principal` acts as in each of
    /// `swarms`, in their order, or a refusal if it may not act in one of
    /// them. All are answered from one consistent read of who may act
    /// where, so the answers hold together at one point.
    fn operators_in<'a>(
        &'a self,
        principal: &'a Principal,
        swarms: &'a [SwarmId],
    ) -> Identifying<'a, Vec<Identified<Operator>>>;

    /// The credential a caller admitted as `principal` came with, or `None`
    /// where callers have none of their own. The same principal always
    /// names the same credential.
    fn credential<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, Option<CredentialId>>;
}

/// The credential a call came with, in the words of the [`Identify`] that
/// gave it. The shared crates pass it on and never read it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CredentialId(pub String);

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
    /// swarm, in `org_main`, with no credential, and registers avatars for `user_main`; an agent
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

        fn operator_in<'a>(
            &'a self,
            principal: &'a Principal,
            swarm: SwarmId,
        ) -> Identifying<'a, Identified<Operator>> {
            Box::pin(async move {
                if swarm != self.swarm {
                    return Err(RuleError::new(Code::NotFound, "no such swarm"));
                }
                self.operator(principal).await
            })
        }

        fn operators_in<'a>(
            &'a self,
            principal: &'a Principal,
            swarms: &'a [SwarmId],
        ) -> Identifying<'a, Vec<Identified<Operator>>> {
            Box::pin(async move {
                if swarms.iter().any(|swarm| *swarm != self.swarm) {
                    return Err(RuleError::new(Code::NotFound, "no such swarm"));
                }
                let me = self.operator(principal).await?;
                Ok(swarms.iter().map(|_| me.clone()).collect())
            })
        }

        fn credential<'a>(
            &'a self,
            _principal: &'a Principal,
        ) -> Identifying<'a, Option<CredentialId>> {
            Box::pin(async { Ok(None) })
        }
    }
}

#[cfg(test)]
mod tests;
