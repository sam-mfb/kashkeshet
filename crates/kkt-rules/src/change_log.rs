//! Who changed what, within the scope and retention of the caller.

use crate::Rules;
use crate::store::{ChangeCursor, ChangeScope};
use kkt_api_agent::{Answer, Audit, Code, Operator, Page, Permission, RuleError, Scope};
use kkt_api_operator::{ChangeLog, ChangeRecord};

pub(crate) fn operator_surface(audit: &Audit) -> String {
    match audit {
        Audit::WebPage => "page".into(),
        Audit::AdminEndpoint {
            key_name: Some(name),
        } => format!("mcp-admin:{name}"),
        Audit::AdminEndpoint { key_name: None } => "mcp-admin".into(),
        Audit::CommandLine => "command-line".into(),
    }
}

impl ChangeLog for Rules {
    fn changes<'a>(
        &'a self,
        operator: &'a Operator,
        level: Scope,
        limit: usize,
        cursor: Option<String>,
    ) -> Answer<'a, Page<ChangeRecord>> {
        Box::pin(async move {
            self.may(operator, Permission::Change, level)?;
            let retention = self.inner.retention.ok_or_else(|| {
                RuleError::new(Code::Internal, "the change log retention was not set")
            })?;
            let cutoff = retention.cutoff(self.inner.deps.clock.now());
            let cursor = cursor
                .as_deref()
                .map(|cursor| ChangeCursor::decode(cursor).ok_or_else(bad_cursor))
                .transpose()?;
            self.db()
                .read(move |store, swarm| {
                    let scope = match level {
                        Scope::Swarm => ChangeScope::Swarm(swarm.clone()),
                        Scope::Org => ChangeScope::Org(
                            store
                                .swarm_org(swarm)?
                                .ok_or_else(|| RuleError::new(Code::NotFound, "no such swarm"))?,
                        ),
                        Scope::Server => ChangeScope::Server,
                    };
                    store
                        .change_page(scope, cutoff.as_deref(), limit, cursor)?
                        .ok_or_else(bad_cursor)
                })
                .await
        })
    }
}

fn bad_cursor() -> RuleError {
    RuleError::invalid("`cursor` is not one this server gave out")
}

#[cfg(test)]
mod tests;
