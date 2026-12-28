//! User records and their versioned announcements.

use crate::{
    Rules,
    org_announcements::check_length,
    orgs::{insert_new_swarm, require_org},
    store::NewChange,
};
use kkt_api_admin::{Users, UsersRead, Via};
use kkt_api_agent::{
    Actor, Answer, Code, OrgId, Permission, RuleError, Scope, SwarmId, UserAnnouncement, UserId,
};

impl Users for Rules {
    fn create_user(
        &self,
        by: Option<Actor>,
        via: Via,
        org: OrgId,
        user: UserId,
        personal: Option<SwarmId>,
    ) -> Answer<'_, ()> {
        Box::pin(async move {
            let operator = match by {
                Some(Actor::Operator(operator)) => {
                    self.may(&operator, Permission::Change, Scope::Org)?;
                    Some(operator)
                }
                Some(Actor::Avatar(_)) => return Err(RuleError::operator_only("create a user")),
                None => None,
            };
            let at = self.inner.deps.clock.now();
            let run_id = self.run_id();
            let retention = self.inner.retention;
            let surface = format!("product:{}", via.0);
            self.db()
                .write(move |store, swarm| {
                    require_org(store, swarm, operator.as_ref(), &org)?;
                    let time = at.to_text();
                    // User IDs are server-wide and drawn by the product from injected
                    // randomness, never taken from a caller (`kkt_api_admin::Users`),
                    // so the refusal names no org.
                    if !store.insert_user(&org, &user, &time, run_id)? {
                        return Err(RuleError::invalid("the user already exists"));
                    }
                    let change = NewChange {
                        at,
                        run_id: Some(run_id),
                        user: Some(operator.as_ref().map_or(&user, |operator| operator.user())),
                        avatar_id: None,
                        org: Some(&org),
                        swarm: None,
                        surface: &surface,
                        kind: "create_user",
                        subject: user.as_str(),
                    };
                    store.record_change(change, retention)?;
                    if let Some(personal) = personal {
                        insert_new_swarm(store, &org, &personal, &time, run_id)?;
                        store.record_change(
                            NewChange {
                                swarm: Some(&personal),
                                kind: "create_swarm",
                                subject: personal.as_str(),
                                ..change
                            },
                            retention,
                        )?;
                    }
                    Ok(())
                })
                .await
        })
    }

    fn save_user_announcement(
        &self,
        actor: Actor,
        via: Via,
        user: UserId,
        text: String,
    ) -> Answer<'_, UserAnnouncement> {
        Box::pin(async move {
            let Actor::Operator(operator) = actor else {
                return Err(RuleError::operator_only("save a user announcement"));
            };
            let own = operator.user() == &user;
            let level = if own { Scope::Swarm } else { Scope::Org };
            self.may(&operator, Permission::Change, level)?;
            check_length("user", &text, self.settings().max_server_announcement_chars)?;
            let at = self.inner.deps.clock.now();
            let run_id = self.run_id();
            let retention = self.inner.retention;
            let surface = format!("product:{}", via.0);
            self.db()
                .write(move |store, swarm| {
                    let missing = || RuleError::new(Code::NotFound, "no such user");
                    let org = store.user_org(&user)?.ok_or_else(missing)?;
                    if !own
                        && operator.scope() != Scope::Server
                        && store.org_in(swarm)?.as_ref() != Some(&org)
                    {
                        return Err(missing());
                    }
                    let saved =
                        store.append_user_announcement(user, text, &at.to_text(), run_id)?;
                    store.record_change(
                        NewChange {
                            at,
                            run_id: Some(run_id),
                            user: Some(operator.user()),
                            avatar_id: None,
                            org: Some(&org),
                            swarm: None,
                            surface: &surface,
                            kind: "save_user_announcement",
                            subject: saved.user.as_str(),
                        },
                        retention,
                    )?;
                    Ok(saved)
                })
                .await
        })
    }
}

impl UsersRead for Rules {
    fn user_org(&self, user: UserId) -> Answer<'_, Option<OrgId>> {
        Box::pin(async move {
            self.db()
                .read(move |store, _| Ok(store.user_org(&user)?))
                .await
        })
    }
}
