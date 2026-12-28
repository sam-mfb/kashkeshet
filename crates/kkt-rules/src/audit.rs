//! Attribution for changes made through the agent and operator APIs.

use crate::store::NewChange;
use crate::{
    Actor, Audit, ChangeLogRetention, Operator, OrgId, Result, RuleError, Rules, SwarmId, UserId,
    Writer,
};
use kkt_clock::Time;

/// Where an operator's change came from, as the change log records it. An
/// admin key's name is part of it; a product's operator at the admin
/// endpoint is `mcp-admin`, since the change log records its user beside
/// it.
pub(crate) fn operator_surface(audit: &Audit) -> String {
    // The last arm stands for the forms only some builds have
    // (`Audit::ProductAdmin`, with kkt-records' `multi_org`), so this
    // crate builds whether or not another crate turns that feature on.
    match audit {
        Audit::WebPage => "page".into(),
        Audit::AdminEndpoint {
            key_name: Some(name),
        } => format!("mcp-admin:{name}"),
        Audit::CommandLine => "command-line".into(),
        _ => "mcp-admin".into(),
    }
}

pub(crate) enum ChangeBy<'a> {
    Operator(&'a Operator),
    Avatar(&'a str),
    Newcomer(&'a UserId),
}

impl<'a> From<&'a Actor> for ChangeBy<'a> {
    fn from(actor: &'a Actor) -> Self {
        match actor {
            Actor::Operator(operator) => Self::Operator(operator),
            Actor::Avatar(avatar) => Self::Avatar(&avatar.handle),
        }
    }
}

pub(crate) enum ChangeAt<'a> {
    Swarm(&'a SwarmId),
    Org(&'a OrgId),
    Server,
}

#[derive(Clone, Copy)]
pub(crate) struct ChangeAudit {
    pub(crate) at: Time,
    run_id: Option<i64>,
    retention: Option<ChangeLogRetention>,
}

impl Rules {
    pub(crate) fn change_audit(&self) -> ChangeAudit {
        ChangeAudit {
            at: self.inner.deps.clock.now(),
            run_id: Some(self.run_id()),
            retention: self.inner.retention,
        }
    }
}

impl ChangeAudit {
    pub(crate) fn direct(at: Time) -> Self {
        Self {
            at,
            run_id: None,
            retention: None,
        }
    }

    pub(crate) fn record(
        self,
        store: &Writer<'_>,
        by: ChangeBy<'_>,
        target: ChangeAt<'_>,
        kind: &str,
        subject: &str,
    ) -> Result<()> {
        let (org, swarm) = match target {
            ChangeAt::Swarm(swarm) => (Some(store.org_of(swarm)?), Some(swarm)),
            ChangeAt::Org(org) => (Some(org.clone()), None),
            ChangeAt::Server => (None, None),
        };
        let (user, avatar_id, surface) = match by {
            ChangeBy::Operator(operator) => (
                operator.user().clone(),
                None,
                operator_surface(&operator.audit),
            ),
            ChangeBy::Avatar(handle) => {
                let swarm = swarm.ok_or_else(|| RuleError::agent_not_found(handle))?;
                let (id, user) = store
                    .avatar_owner(swarm, handle)?
                    .ok_or_else(|| RuleError::agent_not_found(handle))?;
                (user, Some(id), "mcp".into())
            }
            ChangeBy::Newcomer(user) => (user.clone(), None, "mcp".into()),
        };
        store.record_change(
            NewChange {
                at: self.at,
                run_id: self.run_id,
                user: Some(&user),
                avatar_id,
                org: org.as_ref(),
                swarm,
                surface: &surface,
                kind,
                subject,
            },
            self.retention,
        )?;
        Ok(())
    }
}
