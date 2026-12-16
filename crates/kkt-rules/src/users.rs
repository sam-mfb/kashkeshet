//! Versioned announcements made by a user or their org's administrator.

use crate::{Rules, org_announcements::check_length, store::NewChange};
use kkt_api_admin::Via;
use kkt_api_agent::{Actor, Code, Permission, Result, RuleError, Scope, UserAnnouncement, UserId};

impl Rules {
    pub(crate) async fn save_user_announcement(
        &self,
        actor: Actor,
        via: Via,
        user: UserId,
        text: String,
    ) -> Result<UserAnnouncement> {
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
                    && store.swarm_org(swarm)?.as_ref() != Some(&org)
                {
                    return Err(missing());
                }
                let saved = store.append_user_announcement(user, text, &at.to_text(), run_id)?;
                store.record_change(
                    NewChange {
                        at,
                        run_id,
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
    }
}
