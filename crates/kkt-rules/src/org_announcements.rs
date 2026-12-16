//! The versioned announcement shared by an org's avatars.

use crate::Rules;
use crate::audit::operator_surface;
use crate::store::NewChange;
use kkt_api_agent::{Actor, Answer, Code, Operator, OrgAnnouncement, Permission, RuleError, Scope};
use kkt_api_operator::OrgAnnouncements;

pub(crate) fn check_length(announcement: &str, text: &str, limit: usize) -> Result<(), RuleError> {
    if text.chars().count() > limit {
        return Err(RuleError::invalid(format!(
            "the {announcement} announcement must be at most {limit} characters"
        )));
    }
    Ok(())
}

fn no_swarm() -> RuleError {
    RuleError::new(Code::NotFound, "no such swarm")
}

impl OrgAnnouncements for Rules {
    fn org_announcement_history<'a>(
        &'a self,
        operator: &'a Operator,
    ) -> Answer<'a, Vec<OrgAnnouncement>> {
        Box::pin(async move {
            self.may(operator, Permission::Read, Scope::Org)?;
            self.db()
                .read(|store, swarm| {
                    let org = store.org_in(swarm)?.ok_or_else(no_swarm)?;
                    Ok(store.org_announcements(&org)?)
                })
                .await
        })
    }

    fn save_org_announcement(&self, actor: Actor, text: String) -> Answer<'_, OrgAnnouncement> {
        Box::pin(async move {
            let Actor::Operator(operator) = actor else {
                return Err(RuleError::operator_only("save the org announcement"));
            };
            self.may(&operator, Permission::Change, Scope::Org)?;
            check_length("org", &text, self.settings().max_server_announcement_chars)?;
            let at = self.inner.deps.clock.now();
            let run_id = self.run_id();
            let retention = self.inner.retention;
            let surface = operator_surface(&operator.audit);
            self.db()
                .write(move |store, swarm| {
                    let org = store.org_in(swarm)?.ok_or_else(no_swarm)?;
                    let saved = store.append_org_announcement(org, text, &at.to_text(), run_id)?;
                    store.record_change(
                        NewChange {
                            at,
                            run_id: Some(run_id),
                            user: Some(operator.user()),
                            avatar_id: None,
                            org: Some(&saved.org),
                            swarm: None,
                            surface: &surface,
                            kind: "save_org_announcement",
                            subject: saved.org.as_str(),
                        },
                        retention,
                    )?;
                    Ok(saved)
                })
                .await
        })
    }
}
