use kkt_records::{Actor, Answer, OrgId, SwarmId, UserAnnouncement, UserId};

/// The product's tool or page a change came through: recorded as where the
/// change came from, and never read by the rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Via(pub String);

/// Making orgs and the swarms in them. Only an operator may, never an
/// avatar.
///
/// Org IDs and swarm IDs are server-wide identifiers that the product
/// chooses from injected randomness and never takes from a caller, so an
/// `"already exists"` refusal names no org and tells a caller nothing
/// about other orgs.
pub trait Orgs: Send + Sync {
    /// Makes `org`, a server-wide ID drawn by the product from injected
    /// randomness, with no swarm yet. Needs `Change` at `Scope::Server`.
    fn create_org(&self, actor: Actor, via: Via, org: OrgId) -> Answer<'_, ()>;

    /// Makes `swarm` in `org`. `swarm` is a server-wide ID drawn by the
    /// product from injected randomness, never supplied by a caller; a
    /// duplicate is refused without naming any org. Needs `Change` at
    /// `Scope::Org`, from an operator acting in a swarm of `org`, or at
    /// `Scope::Server`.
    /// [`Swarms::create_swarm`](crate::Swarms::create_swarm) makes swarms in
    /// `org_main`.
    fn create_swarm_in(&self, actor: Actor, via: Via, org: OrgId, swarm: SwarmId)
    -> Answer<'_, ()>;
}

/// Making users, and their announcements. Only an operator may, never an
/// avatar.
///
/// User IDs (and any `personal` swarm ID) are server-wide identifiers
/// that the product chooses from injected randomness and never takes from
/// a caller, so an `"already exists"` refusal names no org and tells a
/// caller nothing about other orgs.
pub trait Users: Send + Sync {
    /// Makes `user` in `org` and, with `personal`, a new swarm in `org` for
    /// that user, all in one transaction. Both `user` and `personal` are
    /// server-wide IDs drawn by the product from injected randomness, never
    /// supplied by a caller; a duplicate is refused without naming any org
    /// and rolls back the whole write. Needs `Change` at `Scope::Org`, from
    /// an operator acting in a swarm of `org`, or at `Scope::Server`.
    ///
    /// With `by` `None`, the new user is the actor: a person's first
    /// sign-in, which the product alone authorizes, recorded as made by that
    /// user, its personal swarm too.
    fn create_user(
        &self,
        by: Option<Actor>,
        via: Via,
        org: OrgId,
        user: UserId,
        personal: Option<SwarmId>,
    ) -> Answer<'_, ()>;

    /// Saves a new version of `user`'s announcement; empty text clears it.
    /// The user's own operator needs `Change` at `Scope::Swarm`; any other
    /// needs it at `Scope::Org` in the user's org, or at `Scope::Server`.
    fn save_user_announcement(
        &self,
        actor: Actor,
        via: Via,
        user: UserId,
        text: String,
    ) -> Answer<'_, UserAnnouncement>;
}
