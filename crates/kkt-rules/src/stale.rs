//! Agents that have gone quiet, and hiding them together. The human (or an
//! admin agent) picks how long an agent must have been quiet, sees the list,
//! and chooses which to hide; only then are they hidden. Each is hidden by the same rule
//! as hiding one agent. A channel owner is never hidden this way.

use super::administration::{HIDDEN, Removal, hidden_body};
use super::*;
use crate::audit::{ChangeAt, ChangeBy};
use std::time::Duration;

impl Rules {
    /// Every agent that has made no authenticated call for longer than
    /// `idle` and has no open wait, the longest quiet first. Owners are
    /// listed too, with the channels they own. `invalid` if `idle` is zero
    /// or reaches before any time the clock can name.
    pub async fn stale_agents(
        &self,
        operator: &Operator,
        idle: Duration,
    ) -> Result<Vec<StaleAgent>> {
        self.may(operator, Permission::Read, Scope::Swarm)?;
        let cutoff = self.stale_cutoff(idle)?;
        let rules = self.clone();
        self.db()
            .read(move |store, swarm| {
                let mut stale = Vec::new();
                // Most recently seen first, so reversed: the longest quiet first.
                for record in store.agents_by_last_seen(swarm)?.into_iter().rev() {
                    if rules.is_stale(&record, cutoff) {
                        stale.push(stale_agent(store, swarm, record)?);
                    }
                }
                Ok(stale)
            })
            .await
    }

    /// Hides each agent in `chosen` that is still stale for `idle` and owns
    /// no channel, as [`Rules::hide_agent`] does, all in one write. The
    /// others are kept, with the reason. Only the human or an admin agent
    /// may do this.
    pub async fn hide_stale_agents(
        &self,
        actor: Actor,
        idle: Duration,
        chosen: Vec<String>,
    ) -> Result<StaleHidden> {
        self.may_change(&actor, Scope::Swarm)?;
        let who = self.operator_words(&actor)?;
        if self.inner.product {
            return Err(RuleError::invalid(
                "avatars are deactivated through the product",
            ));
        }
        let cutoff = self.stale_cutoff(idle)?;
        let rules = self.clone();
        let audit = self.change_audit();
        let now = audit.at.to_text();
        let (outcome, removals) = self
            .db()
            .write(move |store, swarm| {
                let mut outcome = StaleHidden {
                    hidden: Vec::new(),
                    kept: Vec::new(),
                };
                let mut removals = Vec::new();
                for handle in chosen {
                    let seen = outcome.hidden.contains(&handle)
                        || outcome.kept.iter().any(|k| k.handle == handle);
                    if seen {
                        continue;
                    }
                    let reason = match store.agent(swarm, &handle)? {
                        None => Some(KeptReason::Gone),
                        Some(record) if !rules.is_stale(&record, cutoff) => {
                            Some(KeptReason::Active)
                        }
                        Some(_) if !store.owned_channel_ids(swarm, &handle)?.is_empty() => {
                            Some(KeptReason::Owner)
                        }
                        Some(_) => None,
                    };
                    match reason {
                        Some(reason) => outcome.kept.push(Kept { handle, reason }),
                        None => {
                            removals.push(rules.remove_avatar_in(
                                store,
                                swarm,
                                Removal {
                                    handle: &handle,
                                    author: names::OPERATOR,
                                    body: &hidden_body(&who, &handle),
                                    what: HIDDEN,
                                    now: &now,
                                },
                            )?);
                            audit.record(
                                store,
                                ChangeBy::from(&actor),
                                ChangeAt::Swarm(swarm),
                                "hide_stale_agents",
                                &handle,
                            )?;
                            outcome.hidden.push(handle);
                        }
                    }
                }
                Ok::<_, RuleError>((outcome, removals))
            })
            .await?;
        for removed in removals {
            self.publish_removed(removed);
        }
        Ok(outcome)
    }

    /// The time an agent's last call must be before to count as stale.
    fn stale_cutoff(&self, idle: Duration) -> Result<Time> {
        if idle.is_zero() {
            return Err(RuleError::invalid(
                "the idle period must be longer than zero",
            ));
        }
        Span::from_std(idle)
            .ok()
            .and_then(|d| self.inner.deps.clock.now().checked_sub(d))
            .ok_or_else(|| RuleError::invalid("the idle period is too long"))
    }

    /// Whether `record` made its last call before `cutoff` and has no wait.
    /// An agent that never called counts from when it registered. A time
    /// that cannot be read counts as not stale.
    fn is_stale(&self, record: &AgentRecord, cutoff: Time) -> bool {
        let last_call = record.last_seen.as_deref().unwrap_or(&record.created_at);
        let quiet = clock::from_text(last_call).is_some_and(|at| at < cutoff);
        quiet
            && !self
                .inner
                .waiting
                .has_wait(&self.swarm, &record.name, self.inner.deps.clock.now())
    }
}

fn stale_agent(store: &Reader<'_>, swarm: &SwarmId, record: AgentRecord) -> Result<StaleAgent> {
    let handle = record.name.clone();
    Ok(StaleAgent {
        channels: channel_refs(store, swarm, store.all_channel_ids(swarm, Some(&handle))?)?,
        owns: channel_refs(store, swarm, store.owned_channel_ids(swarm, &handle)?)?,
        memory_entries: store.memory_entries(swarm, &handle)?.len(),
        info: AgentInfo::from(record),
    })
}

fn channel_refs(store: &Reader<'_>, swarm: &SwarmId, ids: Vec<String>) -> Result<Vec<ChannelRef>> {
    let mut refs = Vec::new();
    for id in ids {
        if let Some(facts) = store.channel(swarm, &id)? {
            refs.push(ChannelRef {
                id: facts.id,
                name: facts.name,
            });
        }
    }
    Ok(refs)
}
