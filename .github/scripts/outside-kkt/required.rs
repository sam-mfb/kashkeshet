//! The contracts that have gained a required method since kkt 1.1.0, each
//! implemented in full, so one more fails the build here. Each method marked
//! "new" is one the changelog tells such a crate to add; so is the retention
//! `kkt_rules::start` takes.

use crate::unchanged::{Outside, refused};
use kkt_admission::Principal;
use kkt_api_agent::*;
use kkt_db::search::{Found, Reindex, Terms};
use kkt_db::{
    BackendConnection, Count, DbError, Delete, Group, Insert, Row, Select, Update, Value,
};
use kkt_identity::{CredentialId, Identified, Identify, Identifying, Tokens};
use std::result::Result;
use std::sync::Arc;

/// Starts the rules for one run, as every program must: with the days its
/// change log is kept (new).
pub async fn start(
    run: kkt_rules::NewServerRun,
    startup: kkt_rules::Startup,
    days: std::num::NonZeroU32,
) -> Option<kkt_rules::Rules> {
    kkt_rules::start(run, startup, kkt_rules::ChangeLogRetention { days })
        .await
        .ok()
}

/// What `Permissions::of(list)` made before: the scope, the user and the
/// swarm are new.
pub fn permissions(list: &[Permission]) -> Permissions {
    Permissions::of(list, Scope::Server, UserId::main(), None)
}

impl Agents for Outside {
    fn authenticate<'a>(&'a self, _token: Option<&'a str>) -> Answer<'a, Agent> {
        refused()
    }

    fn register_with_client(
        &self,
        _client: Option<ClientInfo>,
        _proposed: Option<String>,
        _lane: Option<String>,
    ) -> Answer<'_, Registration> {
        refused()
    }

    /// New.
    fn register_owned(
        &self,
        _owner: UserId,
        _client: Option<ClientInfo>,
        _proposed: Option<String>,
        _lane: Option<String>,
    ) -> Answer<'_, Registration> {
        refused()
    }

    fn reclaim_with_client(
        &self,
        _handle: String,
        _recovery_code: String,
        _client: Option<ClientInfo>,
        _lane: Option<String>,
    ) -> Answer<'_, Reclaimed> {
        refused()
    }

    fn unregister<'a>(&'a self, _me: &'a Agent) -> Answer<'a, ()> {
        refused()
    }

    fn set_description<'a>(&'a self, _me: &'a Agent, _text: String) -> Answer<'a, AgentInfo> {
        refused()
    }

    fn list_agents<'a>(
        &'a self,
        _me: &'a Agent,
        _query: Option<String>,
        _lane: Option<String>,
        _limit: usize,
        _cursor: Option<String>,
    ) -> Answer<'a, Page<AgentInfo>> {
        refused()
    }
}

impl Lanes for Outside {
    fn held_lane<'a>(&'a self, _me: &'a Agent) -> Answer<'a, Option<HeldLane>> {
        refused()
    }

    fn take_lane<'a>(&'a self, _me: &'a Agent, _lane: Option<String>) -> Answer<'a, LaneTaking> {
        refused()
    }

    fn takeable_lanes_page(
        &self,
        _limit: usize,
        _cursor: Option<String>,
    ) -> Answer<'_, Page<Lane>> {
        refused()
    }

    /// New.
    fn takeable_lanes_in(
        &self,
        _org: OrgId,
        _limit: usize,
        _cursor: Option<String>,
    ) -> Answer<'_, Page<Lane>> {
        refused()
    }
}

impl Api for Outside {
    fn in_swarm(&self, _swarm: SwarmId) -> Arc<dyn Api> {
        Arc::new(Outside)
    }

    fn limits(&self) -> Limits {
        kkt_rules::Settings::DEFAULT.limits()
    }

    fn current_server_announcement(&self) -> Answer<'_, Option<ServerAnnouncement>> {
        refused()
    }

    /// New.
    fn reply_announcements<'a>(
        &'a self,
        _handle: Option<&'a str>,
        _owner: &'a UserId,
    ) -> Answer<'a, ReplyAnnouncements> {
        refused()
    }
}

impl Identify for Outside {
    fn avatar<'a>(
        &'a self,
        _tokens: &'a dyn Tokens,
        _principal: &'a Principal,
        _token: Option<&'a str>,
    ) -> Identifying<'a, Identified<Agent>> {
        refused()
    }

    fn newcomer<'a>(&'a self, _principal: &'a Principal) -> Identifying<'a, SwarmId> {
        refused()
    }

    /// New.
    fn org<'a>(&'a self, _principal: &'a Principal) -> Identifying<'a, OrgId> {
        refused()
    }

    /// New.
    fn newcomer_owner<'a>(&'a self, _principal: &'a Principal) -> Identifying<'a, UserId> {
        refused()
    }

    fn operator<'a>(&'a self, _principal: &'a Principal) -> Identifying<'a, Identified<Operator>> {
        refused()
    }

    /// New.
    fn operator_in<'a>(
        &'a self,
        _principal: &'a Principal,
        _swarm: SwarmId,
    ) -> Identifying<'a, Identified<Operator>> {
        refused()
    }

    /// New.
    fn operators_in<'a>(
        &'a self,
        _principal: &'a Principal,
        _swarms: &'a [SwarmId],
    ) -> Identifying<'a, Vec<Identified<Operator>>> {
        refused()
    }

    /// New.
    fn credential<'a>(
        &'a self,
        _principal: &'a Principal,
    ) -> Identifying<'a, Option<CredentialId>> {
        refused()
    }
}

impl BackendConnection for Outside {
    fn select(&self, _select: &Select) -> Result<Vec<Row>, DbError> {
        Ok(Vec::new())
    }

    fn count(&self, _count: &Count) -> Result<i64, DbError> {
        Ok(0)
    }

    fn group(&self, _group: &Group) -> Result<Vec<Row>, DbError> {
        Ok(Vec::new())
    }

    fn search(&self, _select: &Select, _terms: &Terms) -> Result<Vec<Found>, DbError> {
        Ok(Vec::new())
    }

    /// New.
    fn search_partition(
        &self,
        _select: &Select,
        _partition: &Value,
        _terms: &Terms,
    ) -> Result<Vec<Found>, DbError> {
        Err(DbError::Schema("no partitioned search".into()))
    }

    fn insert(&self, _insert: &Insert, _index: &Reindex) -> Result<Option<i64>, DbError> {
        Ok(None)
    }

    fn insert_unless_present(&self, _insert: &Insert, _index: &Reindex) -> Result<bool, DbError> {
        Ok(false)
    }

    fn save(&self, _insert: &Insert, _index: &Reindex) -> Result<(), DbError> {
        Ok(())
    }

    fn update(&self, _update: &Update, _index: &Reindex) -> Result<u64, DbError> {
        Ok(0)
    }

    fn delete(&self, _delete: &Delete) -> Result<u64, DbError> {
        Ok(0)
    }
}
