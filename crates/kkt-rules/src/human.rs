//! What the operator sees through the web page: everything, including
//! closed channels, with [`Permission::Read`]. Its changes are the same
//! rules as agents', made as [`Actor::Operator`].

use super::*;
use crate::audit::{ChangeAt, ChangeBy};
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

impl Rules {
    /// The front page: every channel with how much it is used, every agent
    /// with the channels it is in, and this server run, for an operator who
    /// may read server runs. Each channel's recent activity covers the last `window`, counted in stretches of
    /// `bucket`: the caller gives the activity chart's shape.
    pub async fn overview(
        &self,
        operator: &Operator,
        window: Duration,
        bucket: Duration,
    ) -> Result<Overview> {
        self.may(operator, Permission::Read, Scope::Swarm)?;
        let rules = self.clone();
        // The run and its settings are the server's, not the swarm's.
        let reads_runs = self.may(operator, Permission::Read, Scope::Server).is_ok();
        let run_id = reads_runs.then_some(self.inner.deps.run_id);
        let preview = self.settings().member_preview;
        let (since, now) = self.activity_window(window)?;
        self.db()
            .read(move |store, swarm| {
                let channels = channel_activity(
                    store,
                    swarm,
                    &store.all_channel_ids(swarm, None)?,
                    &since,
                    bucket,
                    |id| channel_info(store, swarm, id, None, None, preview),
                )?;
                let mut member_of: HashMap<String, Vec<ChannelRef>> = HashMap::new();
                for m in store.memberships(swarm)? {
                    member_of.entry(m.agent).or_default().push(ChannelRef {
                        id: m.channel_id,
                        name: m.channel_name,
                    });
                }
                let agents = store
                    .agents_by_last_seen(swarm)?
                    .into_iter()
                    .map(|a| {
                        Ok(AgentActivity {
                            channels: member_of.remove(&a.name).unwrap_or_default(),
                            info: rules.observed_agent(store, swarm, a, None, None)?,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                let current_run = match run_id {
                    Some(id) => store.server_runs()?.into_iter().find(|r| r.id == id),
                    None => None,
                };
                Ok(Overview {
                    channels,
                    agents,
                    current_run,
                    now,
                })
            })
            .await
    }

    /// The hidden channels, with how much they were used, in name order,
    /// their recent activity shaped by `window` and `bucket` as in
    /// [`Rules::overview`]. Only the human sees them; to agents they do not
    /// exist.
    pub async fn hidden_channels(
        &self,
        operator: &Operator,
        window: Duration,
        bucket: Duration,
    ) -> Result<Vec<ChannelActivity>> {
        self.may(operator, Permission::Read, Scope::Swarm)?;
        let preview = self.settings().member_preview;
        let (since, _) = self.activity_window(window)?;
        self.db()
            .read(move |store, swarm| {
                channel_activity(
                    store,
                    swarm,
                    &store.hidden_channel_ids(swarm)?,
                    &since,
                    bucket,
                    |id| human_readable_channel(store, swarm, id, preview).map(|(info, _)| info),
                )
            })
            .await
    }

    /// Every server run, newest first: the server's upgrade history.
    pub async fn server_runs(&self, operator: &Operator) -> Result<Vec<ServerRunInfo>> {
        self.may(operator, Permission::Read, Scope::Server)?;
        self.db()
            .read(|store, _| Ok(store.server_runs()?.into_iter().collect()))
            .await
    }

    /// The start of the last `window` and now, as stored times.
    fn activity_window(&self, window: Duration) -> Result<(String, String)> {
        let now = self.inner.deps.clock.now();
        let window =
            Span::from_std(window).map_err(|e| RuleError::new(Code::Internal, e.to_string()))?;
        Ok((clock::to_text(now - window), clock::to_text(now)))
    }

    /// One channel with a page of at most `page_messages` of its messages,
    /// hidden or not: the human may read a hidden channel, though nobody can
    /// change it.
    pub async fn channel_view(
        &self,
        operator: &Operator,
        id: String,
        before_id: Option<i64>,
        page_messages: usize,
    ) -> Result<ChannelView> {
        self.may(operator, Permission::Read, Scope::Swarm)?;
        let rules = self.clone();
        let preview = self.settings().member_preview;
        self.db()
            .read(move |store, swarm| {
                let (channel, hidden) = human_readable_channel(store, swarm, &id, preview)?;
                let members = store
                    .members_by_join(swarm, &id, usize::MAX >> 1)?
                    .iter()
                    .map(|handle| {
                        store
                            .agent(swarm, handle)?
                            .ok_or_else(|| RuleError::agent_not_found(handle))
                            .and_then(|a| rules.observed_agent(store, swarm, a, None, Some(&id)))
                    })
                    .collect::<Result<Vec<_>>>()?;
                let mut latest_messages = Vec::new();
                for m in &members {
                    latest_messages.extend(store.latest_message_from(&SentFilter {
                        agent: m.handle.clone(),
                        channel_id: Some(id.clone()),
                        scope: access::scope(swarm, Viewer::Operator, Need::See),
                    })?);
                }
                let page = super::messages::read_channel(
                    store,
                    swarm,
                    &ReadQuery {
                        channel_id: id.clone(),
                        position: before_id.map_or(Position::Latest, Position::Before),
                        from_agent: None,
                        limit: page_messages,
                    },
                )?;
                let older_before_id = match page.more {
                    Some(Position::Before(b)) => Some(b),
                    _ => None,
                };
                Ok(ChannelView {
                    channel,
                    hidden,
                    members,
                    latest_messages,
                    messages: page.messages,
                    older_before_id,
                })
            })
            .await
    }

    pub async fn agent_view(&self, operator: &Operator, handle: String) -> Result<AgentView> {
        self.may(operator, Permission::Read, Scope::Swarm)?;
        let rules = self.clone();
        let preview = self.settings().member_preview;
        self.db()
            .read(move |store, swarm| {
                let agent = store
                    .agent(swarm, &handle)?
                    .ok_or_else(|| RuleError::agent_not_found(&handle))
                    .and_then(|a| rules.observed_agent(store, swarm, a, None, None))?;
                let channels = store
                    .all_channel_ids(swarm, Some(&handle))?
                    .iter()
                    .map(|id| channel_info(store, swarm, id, Some(&handle), None, preview))
                    .collect::<Result<Vec<_>>>()?;
                let message_count = store.message_count_from(swarm, &handle)?;
                Ok(AgentView {
                    memory: super::memory::memory(store, swarm, &handle)?,
                    agent,
                    channels,
                    message_count,
                })
            })
            .await
    }

    /// Gives the agent with the handle `handle` a new recovery code, for the
    /// human to hand to a new session, which calls `reclaim` with it. The old
    /// code stops working; the agent's current token keeps working until a
    /// `reclaim`. Only a hash is stored, so the code is returned once and
    /// never again. A revoked agent cannot be reclaimed, so gets none.
    pub async fn new_recovery_code(&self, operator: &Operator, handle: String) -> Result<String> {
        self.may(operator, Permission::IssueRecoveryCodes, Scope::Swarm)?;
        if self.inner.product {
            return Err(RuleError::invalid(
                "recovery codes are not issued on a product",
            ));
        }
        let code = auth::recovery_code(self.inner.deps.entropy.as_ref());
        let hash = auth::hash_token(&code);
        let operator = operator.clone();
        let audit = self.change_audit();
        self.db()
            .write(move |store, swarm| {
                let agent = store
                    .agent(swarm, &handle)?
                    .ok_or_else(|| RuleError::agent_not_found(&handle))?;
                if agent.revoked_at.is_some() {
                    return Err(RuleError::invalid(format!(
                        "{handle} is revoked, and a revoked avatar cannot be reclaimed"
                    )));
                }
                store.set_recovery_hash(swarm, &handle, &hash)?;
                audit.record(
                    store,
                    ChangeBy::Operator(&operator),
                    ChangeAt::Swarm(swarm),
                    "new_recovery_code",
                    &handle,
                )
            })
            .await?;
        Ok(code)
    }
}

/// Each of `ids`, described by `info`, with how much it was used: its
/// messages, its newest one, and those since `since` counted in stretches of
/// `bucket`.
fn channel_activity(
    store: &Reader<'_>,
    swarm: &SwarmId,
    ids: &[String],
    since: &str,
    bucket: Duration,
    info: impl Fn(&str) -> Result<ChannelInfo>,
) -> Result<Vec<ChannelActivity>> {
    let mut used: HashMap<String, ChannelUseRecord> = store
        .channel_use(swarm)?
        .into_iter()
        .map(|u| (u.channel_id.clone(), u))
        .collect();
    let mut recent: HashMap<String, BTreeMap<String, i64>> = HashMap::new();
    for m in store.message_times_since(swarm, since)? {
        let start = clock::floor_text(&m.created_at, bucket).unwrap_or(m.created_at);
        *recent
            .entry(m.channel_id)
            .or_default()
            .entry(start)
            .or_default() += 1;
    }
    ids.iter()
        .map(|id| {
            let info = info(id)?;
            let use_ = used.remove(id);
            let recent_activity = recent
                .remove(id)
                .unwrap_or_default()
                .into_iter()
                .map(|(start, count)| ActivityCount { start, count })
                .collect();
            Ok(ChannelActivity {
                message_count: use_.as_ref().map_or(0, |u| u.message_count),
                last_message_at: use_.as_ref().and_then(|u| u.last_message_at.clone()),
                last_speaker: use_.and_then(|u| u.last_speaker),
                recent_activity,
                info,
            })
        })
        .collect()
}
