//! What a crate written against kkt 1.1.0's contracts may hold, which must
//! still compile: a match that covers every variant, a record made field by
//! field, and an implementation of a contract that has gained no required
//! method. A new variant, field or required method fails the build here; if
//! it is meant, it is a break for every such crate, and the changelog must
//! say so.

use kkt_api_agent::*;
use kkt_api_operator::{ChannelActivity, ChannelView, Notices, Overview, Views};
use kkt_db::{DbError, Evolve, Schema, Step};
use kkt_identity::Identified;
use kkt_web::{Admit, Gate, Session, SignIn, Viewer};
use std::future::Future;
use std::pin::Pin;
use std::result::Result;
use std::time::Duration;

/// Implements every contract here, and refuses everything.
pub struct Outside;

pub fn refused<'a, T: Send + 'a>() -> Answer<'a, T> {
    Box::pin(async { Err(RuleError::new(Code::NotFound, "nothing is here")) })
}

pub fn permission(permission: Permission) -> &'static str {
    match permission {
        Permission::Read => "read",
        Permission::Change => "change",
        Permission::IssueRecoveryCodes => "issue recovery codes",
    }
}

pub fn actor(actor: &Actor) -> Option<&Agent> {
    match actor {
        Actor::Avatar(agent) => Some(agent),
        Actor::Operator(_) => None,
    }
}

pub fn step(step: &Step) -> &'static str {
    match step {
        Step::AddTable(_) => "table",
        Step::AddColumn {
            table: _,
            column: _,
        } => "column",
        Step::AddIndex { table: _, index: _ } => "index",
        Step::AddConstraint {
            table: _,
            constraint: _,
        } => "constraint",
        Step::AddSearch {
            table: _,
            column: _,
        } => "search",
        Step::Fill { name: _, run: _ } => "fill",
    }
}

pub fn identified(permissions: Permissions, swarm: SwarmId) -> Identified<Operator> {
    Identified {
        swarm,
        actor: Operator {
            permissions,
            audit: Audit::WebPage,
        },
    }
}

pub fn registration(handle: String, token: String, recovery_code: String) -> Registration {
    Registration {
        server_announcement: None,
        handle,
        token,
        recovery_code,
        lane: None,
    }
}

pub fn reclaimed(handle: String, token: String) -> Reclaimed {
    Reclaimed {
        handle,
        token,
        server_announcement: None,
        lane: None,
        memory: Vec::new(),
    }
}

impl Evolve for Outside {
    fn version(&self, _set: &'static str) -> Result<u32, DbError> {
        Ok(0)
    }

    fn apply(
        &self,
        _set: &'static str,
        _version: u32,
        _before: &Schema,
        _after: &Schema,
        _steps: &[Step],
    ) -> Result<(), DbError> {
        Ok(())
    }
}

impl Views for Outside {
    fn overview<'a>(
        &'a self,
        _operator: &'a Operator,
        _window: Duration,
        _bucket: Duration,
    ) -> Answer<'a, Overview> {
        refused()
    }

    fn hidden_channels<'a>(
        &'a self,
        _operator: &'a Operator,
        _window: Duration,
        _bucket: Duration,
    ) -> Answer<'a, Vec<ChannelActivity>> {
        refused()
    }

    fn channel_view<'a>(
        &'a self,
        _operator: &'a Operator,
        _id: String,
        _before_id: Option<i64>,
        _page_messages: usize,
    ) -> Answer<'a, ChannelView> {
        refused()
    }

    fn agent_view<'a>(&'a self, _operator: &'a Operator, _handle: String) -> Answer<'a, AgentView> {
        refused()
    }

    fn subscribe<'a>(&'a self, _operator: &'a Operator) -> Answer<'a, Box<dyn Notices>> {
        refused()
    }
}

impl Gate for Outside {
    type SignedIn = String;

    fn admits(
        &self,
        _session: Session<String>,
    ) -> Pin<Box<dyn Future<Output = Admit<Viewer>> + Send + '_>> {
        Box::pin(async { Admit::No("no one".into()) })
    }

    fn sign_in(&self, key: &str) -> SignIn<String> {
        SignIn::Admitted(key.into())
    }
}

impl Channels for Outside {
    fn create_channel<'a>(&'a self, _me: &'a Agent, _new: NewChannel) -> Answer<'a, ChannelInfo> {
        refused()
    }

    fn list_channels<'a>(
        &'a self,
        _me: &'a Agent,
        _q: ChannelQuery,
    ) -> Answer<'a, Page<ChannelInfo>> {
        refused()
    }

    fn join_channel<'a>(&'a self, _me: &'a Agent, _channel_id: String) -> Answer<'a, ChannelInfo> {
        refused()
    }

    fn leave_channel<'a>(&'a self, _me: &'a Agent, _channel_id: String) -> Answer<'a, ()> {
        refused()
    }

    fn add_to_channel<'a>(
        &'a self,
        _me: &'a Agent,
        _channel_id: String,
        _agents: Vec<String>,
    ) -> Answer<'a, Members> {
        refused()
    }

    fn remove_from_channel<'a>(
        &'a self,
        _me: &'a Agent,
        _channel_id: String,
        _agent: String,
    ) -> Answer<'a, Members> {
        refused()
    }

    fn transfer_owner<'a>(
        &'a self,
        _me: &'a Agent,
        _channel_id: String,
        _agent: String,
    ) -> Answer<'a, ChannelInfo> {
        refused()
    }

    fn set_purpose(
        &self,
        _actor: Actor,
        _channel_id: String,
        _purpose: String,
    ) -> Answer<'_, ChannelInfo> {
        refused()
    }

    fn set_note<'a>(
        &'a self,
        _me: &'a Agent,
        _channel_id: String,
        _text: String,
    ) -> Answer<'a, ()> {
        refused()
    }

    fn get_note<'a>(&'a self, _me: &'a Agent, _channel_id: String) -> Answer<'a, ChannelNote> {
        refused()
    }

    fn hide_channel<'a>(&'a self, _me: &'a Agent, _channel_id: String) -> Answer<'a, ()> {
        refused()
    }

    fn list_members<'a>(
        &'a self,
        _me: &'a Agent,
        _channel_id: String,
        _limit: usize,
        _cursor: Option<String>,
    ) -> Answer<'a, Members> {
        refused()
    }
}

impl Messages for Outside {
    fn send<'a>(
        &'a self,
        _me: &'a Agent,
        _channel_id: String,
        _body: String,
    ) -> Answer<'a, Message> {
        refused()
    }

    fn read<'a>(&'a self, _me: &'a Agent, _q: ReadQuery) -> Answer<'a, MessagePage> {
        refused()
    }

    fn get_message<'a>(&'a self, _me: &'a Agent, _id: i64) -> Answer<'a, Message> {
        refused()
    }

    fn search<'a>(&'a self, _me: &'a Agent, _q: SearchQuery) -> Answer<'a, Vec<SearchHit>> {
        refused()
    }

    fn activity<'a>(&'a self, _me: &'a Agent, _after_id: i64) -> Answer<'a, Vec<ActivityRow>> {
        refused()
    }

    fn wait_for_messages<'a>(&'a self, _me: &'a Agent, _q: WaitQuery) -> Answer<'a, WaitResult> {
        refused()
    }
}

impl Memory for Outside {
    fn remember<'a>(
        &'a self,
        _me: &'a Agent,
        _name: String,
        _text: String,
    ) -> Answer<'a, MemorySaved> {
        refused()
    }

    fn recall<'a>(&'a self, _me: &'a Agent, _name: String) -> Answer<'a, MemoryEntry> {
        refused()
    }

    fn forget<'a>(&'a self, _me: &'a Agent, _name: String) -> Answer<'a, ()> {
        refused()
    }

    fn list_memories<'a>(
        &'a self,
        _me: &'a Agent,
        _limit: usize,
        _cursor: Option<String>,
    ) -> Answer<'a, MemoryList> {
        refused()
    }
}
