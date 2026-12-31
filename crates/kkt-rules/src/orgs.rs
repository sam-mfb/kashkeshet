//! Making organizations and recording who made them.

use crate::{Reader, Rules, Writer, store::NewChange};
use kkt_api_admin::{Orgs, SwarmsRead, Via};
use kkt_api_agent::{
    Actor, Answer, Code, Operator, OrgId, Permission, Result, RuleError, Scope, SwarmId,
};

pub(crate) fn require_org(
    store: &Reader<'_>,
    swarm: &SwarmId,
    operator: Option<&Operator>,
    org: &OrgId,
) -> Result<()> {
    let visible = match operator {
        Some(operator) if operator.scope() != Scope::Server => {
            store.org_in(swarm)?.as_ref() == Some(org)
        }
        _ => store.org_exists(org)?,
    };
    if !visible {
        return Err(RuleError::new(Code::NotFound, "no such org"));
    }
    Ok(())
}

/// Swarm IDs are server-wide and drawn by the product from injected
/// randomness, never taken from a caller (`kkt_api_admin::Orgs`), so the
/// refusal names no org. Check and insert in the same write.
pub(crate) fn insert_new_swarm(
    store: &Writer<'_>,
    org: &OrgId,
    swarm: &SwarmId,
    at: &str,
    run_id: i64,
) -> Result<()> {
    if store.org_in(swarm)?.is_some() {
        return Err(RuleError::invalid("the swarm already exists"));
    }
    store.insert_swarm(org, swarm, at, run_id)?;
    Ok(())
}

impl Orgs for Rules {
    fn create_org(&self, actor: Actor, via: Via, org: OrgId) -> Answer<'_, ()> {
        Box::pin(async move {
            let Actor::Operator(operator) = actor else {
                return Err(RuleError::operator_only("create an org"));
            };
            self.may(&operator, Permission::Change, Scope::Server)?;
            let at = self.inner.deps.clock.now();
            let run_id = self.run_id();
            let retention = self.inner.retention;
            let surface = format!("product:{}", via.0);
            self.db()
                .write(move |store, _| {
                    if !store.insert_org(&org, &at.to_text(), run_id)? {
                        return Err(RuleError::invalid("the org already exists"));
                    }
                    store.record_change(
                        NewChange {
                            at,
                            run_id: Some(run_id),
                            user: Some(operator.user()),
                            avatar_id: None,
                            org: Some(&org),
                            swarm: None,
                            surface: &surface,
                            kind: "create_org",
                            subject: org.as_str(),
                        },
                        retention,
                    )?;
                    Ok(())
                })
                .await
        })
    }

    fn create_swarm_in(
        &self,
        actor: Actor,
        via: Via,
        org: OrgId,
        swarm: SwarmId,
    ) -> Answer<'_, ()> {
        Box::pin(async move {
            let Actor::Operator(operator) = actor else {
                return Err(RuleError::operator_only("create a swarm"));
            };
            self.may(&operator, Permission::Change, Scope::Org)?;
            let at = self.inner.deps.clock.now();
            let run_id = self.run_id();
            let retention = self.inner.retention;
            let surface = format!("product:{}", via.0);
            self.db()
                .write(move |store, acting_in| {
                    require_org(store, acting_in, Some(&operator), &org)?;
                    insert_new_swarm(store, &org, &swarm, &at.to_text(), run_id)?;
                    store.record_change(
                        NewChange {
                            at,
                            run_id: Some(run_id),
                            user: Some(operator.user()),
                            avatar_id: None,
                            org: Some(&org),
                            swarm: Some(&swarm),
                            surface: &surface,
                            kind: "create_swarm",
                            subject: swarm.as_str(),
                        },
                        retention,
                    )?;
                    Ok(())
                })
                .await
        })
    }
}

impl SwarmsRead for Rules {
    fn swarm_org(&self, swarm: SwarmId) -> Answer<'_, Option<OrgId>> {
        Box::pin(async move {
            self.db()
                .read(move |store, _| Ok(store.org_in(&swarm)?))
                .await
        })
    }
}
