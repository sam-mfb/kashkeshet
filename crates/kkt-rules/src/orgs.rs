//! Making organizations and recording who made them.

use crate::{Rules, store::NewChange};
use kkt_api_admin::Via;
use kkt_api_agent::{Actor, OrgId, Permission, Result, RuleError, Scope};

impl Rules {
    pub(crate) async fn create_org(&self, actor: Actor, via: Via, org: OrgId) -> Result<()> {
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
                        run_id,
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
    }
}
