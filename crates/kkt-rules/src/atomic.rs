//! Core avatar changes that share a database transaction with a product.

use crate::administration::{Removal, Removed};
use crate::agents::clean_description;
use crate::store::NewChange;
use crate::*;
use kkt_api_admin::{Atomic, AtomicChange, AtomicOutcome, Initiator, NewAvatar, ProductWrite, Via};
use kkt_names::{MAX_HANDLE_CHARS, MAX_LANE_NAME_CHARS};

pub(crate) struct AtomicRules(pub(crate) Rules);

enum AfterCommit {
    Created(NewAgent),
    Deactivated { handle: String, removed: Removed },
}

impl Atomic for AtomicRules {
    fn apply(
        &self,
        by: Initiator,
        via: Via,
        change: AtomicChange,
        write: ProductWrite,
    ) -> Answer<'_, AtomicOutcome> {
        Box::pin(async move {
            let swarm = match &by {
                Initiator::Operator(operator) => {
                    let swarm = operator.swarm().ok_or_else(no_swarm)?;
                    operator.may_at(Permission::Change, Scope::Swarm)?;
                    swarm
                }
                Initiator::Avatar { swarm, .. } | Initiator::Server { swarm } => swarm,
                _ => return Err(RuleError::invalid("unknown change initiator")),
            };
            let rules = self.0.in_swarm(swarm.clone());
            let bound = rules.db().clone();
            let writer_rules = rules.clone();
            let at = rules.inner.deps.clock.now();
            let (outcome, after_commit) = bound
                .write(move |store, swarm| {
                    let org = store.org_in(swarm)?.ok_or_else(no_swarm)?;
                    let (user, avatar_id, surface) = initiator(store, swarm, by, &change, via)?;
                    let run_id = writer_rules.run_id();
                    let now = at.to_text();
                    let (outcome, after_commit, kind, subject) = match change {
                        AtomicChange::CreateAvatar(new) => {
                            let agent =
                                writer_rules.create_avatar_in(store, swarm, &org, new, &now)?;
                            let subject = agent.handle.clone();
                            let after_commit = AfterCommit::Created(NewAgent {
                                handle: subject.clone(),
                                created_at: now,
                            });
                            (
                                AtomicOutcome::Avatar(agent),
                                after_commit,
                                "create_avatar",
                                subject,
                            )
                        }
                        AtomicChange::Deactivate { handle, words } => {
                            let removed = writer_rules.remove_avatar_in(
                                store,
                                swarm,
                                Removal {
                                    handle: &handle,
                                    author: names::OPERATOR,
                                    body: &words,
                                    what: "was deactivated",
                                    now: &now,
                                },
                            )?;
                            let subject = handle.clone();
                            let after_commit = AfterCommit::Deactivated { handle, removed };
                            (
                                AtomicOutcome::Deactivated,
                                after_commit,
                                "deactivate_avatar",
                                subject,
                            )
                        }
                        _ => return Err(RuleError::invalid("unknown atomic change")),
                    };
                    store.record_change(
                        NewChange {
                            at,
                            run_id: Some(run_id),
                            user: user.as_ref(),
                            avatar_id,
                            org: Some(&org),
                            swarm: Some(swarm),
                            surface: &surface,
                            kind,
                            subject: &subject,
                        },
                        writer_rules.inner.retention,
                    )?;
                    write(store.connection(), &outcome)?;
                    Ok((outcome, after_commit))
                })
                .await?;
            match after_commit {
                AfterCommit::Created(agent) => rules.events().publish_agent(agent),
                AfterCommit::Deactivated { handle, removed } => {
                    rules.inner.waiting.end_avatar(&rules.swarm, &handle);
                    rules.publish_removed(removed);
                }
            }
            Ok(outcome)
        })
    }
}

fn initiator(
    store: &Reader<'_>,
    swarm: &SwarmId,
    by: Initiator,
    change: &AtomicChange,
    via: Via,
) -> Result<(Option<UserId>, Option<i64>, String)> {
    match by {
        Initiator::Operator(operator) => Ok((
            Some(operator.user().clone()),
            None,
            format!("product:{}", via.0),
        )),
        Initiator::Avatar { agent, .. } => {
            let AtomicChange::CreateAvatar(new) = change else {
                return Err(RuleError::operator_only("deactivate an avatar"));
            };
            let (id, owner) = store
                .visible_avatar_owner(swarm, &agent.handle)?
                .ok_or_else(|| RuleError::agent_not_found(&agent.handle))?;
            if new.parent.as_deref() != Some(agent.handle.as_str()) || new.owner != owner {
                return Err(RuleError::invalid(
                    "an avatar may only create a child with the same owner",
                ));
            }
            Ok((Some(owner), Some(id), format!("product:{}", via.0)))
        }
        Initiator::Server { .. } => Ok((None, None, format!("server:{}", via.0))),
        _ => Err(RuleError::invalid("unknown change initiator")),
    }
}

fn no_swarm() -> RuleError {
    RuleError::new(Code::NotFound, "no such swarm")
}

impl Rules {
    fn create_avatar_in(
        &self,
        store: &Writer<'_>,
        swarm: &SwarmId,
        org: &OrgId,
        new: NewAvatar,
        now: &str,
    ) -> Result<Agent> {
        if let Some(parent) = &new.parent {
            let (_, owner) = store
                .visible_avatar_owner(swarm, parent)?
                .ok_or_else(|| RuleError::agent_not_found(parent))?;
            if owner != new.owner {
                return Err(RuleError::invalid(
                    "the parent and the child must have the same owner",
                ));
            }
        }
        if store.user_org(&new.owner)?.as_ref() != Some(org) {
            return Err(RuleError::new(
                Code::NotFound,
                "no such user in this swarm's org",
            ));
        }
        if let Some(proposed) = &new.proposed {
            names::check_proposed_handle(proposed, MAX_HANDLE_CHARS)
                .map_err(|error| RuleError::invalid(error.to_string()))?;
        }
        let lane = new
            .lane
            .as_deref()
            .map(|name| {
                names::check_lane_name(name, MAX_LANE_NAME_CHARS).map_err(|error| {
                    RuleError::invalid(format!("{error}. No avatar was created."))
                })?;
                crate::lanes::takeable_lane(store, swarm, name, "No avatar was created.")
            })
            .transpose()?;
        let description = new
            .description
            .as_deref()
            .map(|text| clean_description(text, self.settings().max_description_chars))
            .transpose()?
            .flatten();
        let handle = self.wanted_handle(new.proposed).choose(store, swarm)?;
        let run_id = self.run_id();
        store.insert_agent(
            swarm,
            &new.owner,
            &NewAgentRecord {
                name: handle.clone(),
                token_hash: None,
                recovery_hash: None,
                created_at: now.into(),
                last_seen: None,
                run_id,
            },
        )?;
        if let Some(description) = description {
            store.set_description(swarm, &handle, Some(&description))?;
        }
        if let Some(lane) = lane {
            store.set_agent_lane(
                swarm,
                &handle,
                Some(&TakenLaneRecord {
                    lane: lane.name,
                    version: lane.current.version,
                    taken_at: now.into(),
                    run_id,
                }),
            )?;
        }
        Ok(Agent { handle })
    }
}

#[cfg(test)]
mod tests;
