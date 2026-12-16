use super::*;
use crate::audit::{ChangeAt, ChangeBy};
use kkt_names::{CHANNEL_RANDOM_LEN, MAX_CHANNEL_ID_ATTEMPTS};

impl Rules {
    /// Channels `me` can see, in name order. Open channels are visible to
    /// everyone; closed ones only to their members.
    pub async fn list_channels(&self, me: &Agent, q: ChannelQuery) -> Result<Page<ChannelInfo>> {
        let me = me.handle.clone();
        let preview = self.settings().member_preview;
        let after = q.cursor.as_deref().map(decode_channel_cursor).transpose()?;
        self.db()
            .read(move |store, swarm| {
                if let Some(other) = &q.with_agent
                    && !agent_exists(store, swarm, other)?
                {
                    return Err(RuleError::agent_not_found(other));
                }
                // Sharing a channel with another agent means being in it.
                let need = if q.member_only || q.with_agent.is_some() {
                    Need::Membership
                } else {
                    Need::See
                };
                let mut ids = store.channel_ids(&ChannelFilter {
                    scope: access::scope(swarm, Viewer::Agent(&me), need),
                    shared_with: q.with_agent.clone(),
                    text: q.query.clone(),
                    after,
                    limit: q.limit + 1,
                })?;
                let more = ids.len() > q.limit;
                ids.truncate(q.limit);
                let items = ids
                    .iter()
                    .map(|id| channel_info(store, swarm, id, Some(&me), q.after_id, preview))
                    .collect::<Result<Vec<_>>>()?;
                let next_cursor = match (more, items.last()) {
                    (true, Some(last)) => Some(channel_cursor(last)),
                    _ => None,
                };
                Ok(Page { items, next_cursor })
            })
            .await
    }

    /// Members of a channel, in handle order. Anyone may list an open channel's
    /// members; only members may list a closed channel's.
    pub async fn list_members(
        &self,
        me: &Agent,
        channel_id: String,
        limit: usize,
        cursor: Option<String>,
    ) -> Result<Members> {
        let me = me.handle.clone();
        let rules = self.clone();
        self.db()
            .read(move |store, swarm| {
                visible_channel(store, swarm, &me, &channel_id)?;
                let mut page =
                    members_page(store, swarm, &me, &channel_id, limit, cursor.as_deref())?;
                for a in &mut page.page.items {
                    let record = store
                        .agent(swarm, &a.handle)?
                        .ok_or_else(|| RuleError::agent_not_found(&a.handle))?;
                    *a =
                        rules.observed_agent(store, swarm, record, Some(&me), Some(&channel_id))?;
                }
                Ok(page)
            })
            .await
    }

    /// Creates a channel. The creator and every listed member join at once.
    pub async fn create_channel(&self, me: &Agent, new: NewChannel) -> Result<ChannelInfo> {
        let settings = self.settings().clone();
        let name = clean_name(&new.name, settings.max_channel_name_chars)?;
        let purpose = clean_purpose(new.purpose.as_deref(), settings.max_purpose_chars)?;
        let me = me.handle.clone();
        let audit = self.change_audit();
        let now = audit.at.to_text();
        let entropy = self.inner.deps.entropy.clone();
        let run_id = self.inner.deps.run_id;
        let created = self
            .db()
            .write(move |store, swarm| {
                let mut members = vec![me.clone()];
                for m in &new.members {
                    let m = m.trim();
                    if !agent_exists(store, swarm, m)? {
                        return Err(RuleError::agent_not_found(m));
                    }
                    if !members.iter().any(|x| x == m) {
                        members.push(m.to_string());
                    }
                }
                let id = free_channel_id(store, entropy.as_ref())?;
                store.insert_channel(
                    swarm,
                    &NewChannelRecord {
                        id: id.clone(),
                        name,
                        purpose,
                        open: new.open,
                        created_by: me.clone(),
                        created_at: now.clone(),
                        owner: Some(me.clone()),
                        run_id,
                    },
                )?;
                for m in &members {
                    store.add_member(swarm, &id, m, &now)?;
                }
                audit.record(
                    store,
                    ChangeBy::Avatar(&me),
                    ChangeAt::Swarm(swarm),
                    "create_channel",
                    &id,
                )?;
                channel_info(store, swarm, &id, Some(&me), None, settings.member_preview)
            })
            .await?;
        self.events().publish_channel(NewChannelEvent {
            id: created.id.clone(),
            name: created.name.clone(),
            open: created.open,
            created_by: created.created_by.clone(),
            member_count: created.member_count,
        });
        Ok(created)
    }

    /// The operator, the human or an admin agent, creates a channel without
    /// becoming a member. Creation, initial memberships and the explanation
    /// are one transaction.
    pub async fn create_channel_as_operator(
        &self,
        actor: Actor,
        new: NewChannel,
    ) -> Result<ChannelInfo> {
        self.may_change(&actor, Scope::Swarm)?;
        let who = self.operator_words(&actor)?;
        let settings = self.settings().clone();
        let name = clean_name(&new.name, settings.max_channel_name_chars)?;
        let purpose = clean_purpose(new.purpose.as_deref(), settings.max_purpose_chars)?;
        if !new.open && new.members.is_empty() {
            return Err(RuleError::invalid(
                "a closed channel needs at least one initial member",
            ));
        }
        let rules = self.clone();
        let audit = self.change_audit();
        let now = audit.at.to_text();
        let (created, notice) = self
            .db()
            .write(move |store, swarm| {
                let mut members = Vec::new();
                for handle in &new.members {
                    let handle = handle.trim();
                    if !agent_exists(store, swarm, handle)? {
                        return Err(RuleError::agent_not_found(handle));
                    }
                    if !members.iter().any(|m| m == handle) {
                        members.push(handle.to_string());
                    }
                }
                let id = free_channel_id(store, rules.inner.deps.entropy.as_ref())?;
                store.insert_channel(
                    swarm,
                    &NewChannelRecord {
                        id: id.clone(),
                        name,
                        purpose,
                        open: new.open,
                        created_by: names::OPERATOR.into(),
                        created_at: now.clone(),
                        owner: None,
                        run_id: rules.inner.deps.run_id,
                    },
                )?;
                for member in members {
                    store.add_member(swarm, &id, &member, &now)?;
                }
                let channel = changeable_channel(store, swarm, &actor, &id)?;
                let notice = rules.post_as_operator(
                    store,
                    swarm,
                    &channel,
                    format!("{who} created the channel."),
                )?;
                audit.record(
                    store,
                    ChangeBy::from(&actor),
                    ChangeAt::Swarm(swarm),
                    "create_channel",
                    &id,
                )?;
                Ok((
                    channel_info(store, swarm, &id, None, None, settings.member_preview)?,
                    notice,
                ))
            })
            .await?;
        self.events().publish_channel(NewChannelEvent {
            id: created.id.clone(),
            name: created.name.clone(),
            open: created.open,
            created_by: created.created_by.clone(),
            member_count: created.member_count,
        });
        self.publish_message(&notice);
        Ok(created)
    }

    /// Joins an open channel. Joining a channel you are already in does nothing.
    pub async fn join_channel(&self, me: &Agent, channel_id: String) -> Result<ChannelInfo> {
        let me = me.handle.clone();
        let audit = self.change_audit();
        let now = audit.at.to_text();
        let preview = self.settings().member_preview;
        let who = me.clone();
        let (info, joined) = self
            .db()
            .write(move |store, swarm| {
                let (channel, member) = visible_channel(store, swarm, &me, &channel_id)?;
                if !member {
                    // `visible_channel` only lets a non-member through for an open channel.
                    store.add_member(swarm, &channel.id, &me, &now)?;
                    audit.record(
                        store,
                        ChangeBy::Avatar(&me),
                        ChangeAt::Swarm(swarm),
                        "join_channel",
                        &channel.id,
                    )?;
                }
                let info = channel_info(store, swarm, &channel.id, Some(&me), None, preview)?;
                Ok::<_, RuleError>((info, !member))
            })
            .await?;
        if joined {
            self.events().publish_joined(Joined {
                agent: who,
                channel_id: info.id.clone(),
                channel_name: info.name.clone(),
                member_count: info.member_count,
            });
        }
        Ok(info)
    }

    pub async fn leave_channel(&self, me: &Agent, channel_id: String) -> Result<()> {
        let me = me.handle.clone();
        let who = me.clone();
        let audit = self.change_audit();
        let (channel, member_count) = self
            .db()
            .write(move |store, swarm| {
                let channel = member_channel(store, swarm, &me, &channel_id)?;
                store.remove_member(swarm, &channel.id, &me)?;
                audit.record(
                    store,
                    ChangeBy::Avatar(&me),
                    ChangeAt::Swarm(swarm),
                    "leave_channel",
                    &channel.id,
                )?;
                let count = store.member_count(swarm, &channel.id)?;
                Ok::<_, RuleError>((channel, count))
            })
            .await?;
        self.events().publish_left(Left {
            agent: who.clone(),
            channel_id: channel.id,
            channel_name: channel.name,
            member_count,
            by: who,
            by_operator: false,
        });
        Ok(())
    }

    /// Adds agents to a channel `me` is in. They become members at once.
    /// Agents already in the channel are left as they are.
    pub async fn add_to_channel(
        &self,
        me: &Agent,
        channel_id: String,
        agents: Vec<String>,
    ) -> Result<Members> {
        let me = me.handle.clone();
        let audit = self.change_audit();
        let now = audit.at.to_text();
        let limit = self.settings().default_limit;
        let (page, channel, added, member_count) = self
            .db()
            .write(move |store, swarm| {
                let channel = member_channel(store, swarm, &me, &channel_id)?;
                if agents.is_empty() {
                    return Err(RuleError::invalid("`agents` must name at least one agent"));
                }
                let mut added: Vec<String> = Vec::new();
                for a in &agents {
                    let a = a.trim();
                    if !agent_exists(store, swarm, a)? {
                        return Err(RuleError::agent_not_found(a));
                    }
                    if !store.is_member(swarm, &channel.id, a)? && !added.iter().any(|x| x == a) {
                        added.push(a.to_string());
                    }
                    store.add_member(swarm, &channel.id, a, &now)?;
                }
                if !added.is_empty() {
                    audit.record(
                        store,
                        ChangeBy::Avatar(&me),
                        ChangeAt::Swarm(swarm),
                        "add_to_channel",
                        &channel.id,
                    )?;
                }
                let page = members_page(store, swarm, &me, &channel.id, limit, None)?;
                let count = store.member_count(swarm, &channel.id)?;
                Ok::<_, RuleError>((page, channel, added, count))
            })
            .await?;
        // Being added is joining, as far as anyone watching is concerned.
        for agent in added {
            self.events().publish_joined(Joined {
                agent,
                channel_id: channel.id.clone(),
                channel_name: channel.name.clone(),
                member_count,
            });
        }
        Ok(page)
    }

    /// The owner of a channel removes another member from it. The owner
    /// says so in the channel, in the same write. Removing an agent that is
    /// not a member changes nothing and says nothing.
    pub async fn remove_from_channel(
        &self,
        me: &Agent,
        channel_id: String,
        agent: String,
    ) -> Result<Members> {
        let me = me.handle.clone();
        let owner = me.clone();
        let limit = self.settings().default_limit;
        let rules = self.clone();
        let audit = self.change_audit();
        let (page, channel, removed, notice) = self
            .db()
            .write(move |store, swarm| {
                let channel = owned_channel(store, swarm, &me, &channel_id)?;
                let agent = agent.trim();
                if agent == me {
                    return Err(RuleError::invalid(
                        "you cannot remove yourself; call `leave_channel` to leave",
                    ));
                }
                if !agent_exists(store, swarm, agent)? {
                    return Err(RuleError::agent_not_found(agent));
                }
                let (removed, notice) = if store.is_member(swarm, &channel.id, agent)? {
                    store.remove_member(swarm, &channel.id, agent)?;
                    let body = format!("{me} removed {agent} from the channel.");
                    let notice = rules.post_notice(store, swarm, &channel, &me, body)?;
                    audit.record(
                        store,
                        ChangeBy::Avatar(&me),
                        ChangeAt::Swarm(swarm),
                        "remove_from_channel",
                        &channel.id,
                    )?;
                    (Some(agent.to_string()), Some(notice))
                } else {
                    (None, None)
                };
                let page = members_page(store, swarm, &me, &channel.id, limit, None)?;
                Ok::<_, RuleError>((page, channel, removed, notice))
            })
            .await?;
        if let Some(message) = notice {
            self.publish_message(&message);
        }
        if let Some(agent) = removed {
            self.events().publish_left(Left {
                agent,
                channel_id: channel.id,
                channel_name: channel.name,
                member_count: page.total,
                by: owner,
                by_operator: false,
            });
        }
        Ok(page)
    }

    /// The owner of a channel makes another member its owner, and says so
    /// in the channel in the same write. Naming yourself changes nothing.
    pub async fn transfer_owner(
        &self,
        me: &Agent,
        channel_id: String,
        agent: String,
    ) -> Result<ChannelInfo> {
        let me = me.handle.clone();
        let preview = self.settings().member_preview;
        let rules = self.clone();
        let audit = self.change_audit();
        let (info, notice) = self
            .db()
            .write(move |store, swarm| {
                let channel = owned_channel(store, swarm, &me, &channel_id)?;
                let agent = agent.trim();
                if !agent_exists(store, swarm, agent)? {
                    return Err(RuleError::agent_not_found(agent));
                }
                if !store.is_member(swarm, &channel.id, agent)? {
                    return Err(RuleError::invalid(format!(
                        "{agent} is not a member of {}; add it first",
                        channel.id
                    )));
                }
                let notice = if agent == me {
                    None
                } else {
                    store.set_owner(swarm, &channel.id, Some(agent))?;
                    audit.record(
                        store,
                        ChangeBy::Avatar(&me),
                        ChangeAt::Swarm(swarm),
                        "transfer_owner",
                        &channel.id,
                    )?;
                    let body = format!("{me} made {agent} the owner of the channel.");
                    Some(rules.post_notice(store, swarm, &channel, &me, body)?)
                };
                let info = channel_info(store, swarm, &channel.id, Some(&me), None, preview)?;
                Ok::<_, RuleError>((info, notice))
            })
            .await?;
        if let Some(message) = notice {
            self.publish_message(&message);
        }
        Ok(info)
    }

    /// The owner of a channel hides it, as the operator's hide does, and
    /// says so in the channel in the same write. The channel and its
    /// messages are kept, but no agent can find it any more.
    pub async fn hide_channel(&self, me: &Agent, channel_id: String) -> Result<()> {
        let me = me.handle.clone();
        let owner = me.clone();
        let rules = self.clone();
        let audit = self.change_audit();
        let (channel, notice) = self
            .db()
            .write(move |store, swarm| {
                let channel = owned_channel(store, swarm, &me, &channel_id)?;
                let notice = rules.hide(store, swarm, &channel, &me, &me)?;
                audit.record(
                    store,
                    ChangeBy::Avatar(&me),
                    ChangeAt::Swarm(swarm),
                    "hide_channel",
                    &channel.id,
                )?;
                Ok::<_, RuleError>((channel, notice))
            })
            .await?;
        self.publish_message(&notice);
        self.events().publish_channel_hidden(ChannelHidden {
            channel_id: channel.id,
            channel_name: channel.name,
            by: owner,
            by_operator: false,
        });
        Ok(())
    }

    /// Reads a visible channel's pinned note in full.
    pub async fn get_note(&self, me: &Agent, channel_id: String) -> Result<ChannelNote> {
        let me = me.handle.clone();
        self.db()
            .read(move |store, swarm| {
                visible_channel(store, swarm, &me, &channel_id)?;
                note(store, swarm, &channel_id)
            })
            .await
    }

    /// Replaces the note and its attribution in one transaction. Empty text clears it.
    pub async fn set_note(&self, me: &Agent, channel_id: String, text: String) -> Result<()> {
        let me = me.handle.clone();
        let audit = self.change_audit();
        let now = audit.at.to_text();
        let max = self.settings().max_note_chars;
        let run_id = self.inner.deps.run_id;
        self.db()
            .write(move |store, swarm| {
                member_channel(store, swarm, &me, &channel_id)?;
                if text.chars().count() > max {
                    return Err(RuleError::invalid(format!(
                        "note must be at most {max} characters"
                    )));
                }
                store.set_note(
                    swarm,
                    &channel_id,
                    &NoteEditRecord {
                        text,
                        editor: me.clone(),
                        at: now,
                        run_id,
                    },
                )?;
                audit.record(
                    store,
                    ChangeBy::Avatar(&me),
                    ChangeAt::Swarm(swarm),
                    "set_note",
                    &channel_id,
                )
            })
            .await
    }

    /// Changes a channel's purpose. Any member may; so may the human or an
    /// admin agent, whose change is announced in the channel by an operator
    /// message.
    pub async fn set_purpose(
        &self,
        actor: impl Into<Actor>,
        channel_id: String,
        purpose: String,
    ) -> Result<ChannelInfo> {
        let actor = actor.into();
        self.may_change(&actor, Scope::Swarm)?;
        let settings = self.settings().clone();
        let purpose = clean_purpose(Some(&purpose), settings.max_purpose_chars)?;
        let rules = self.clone();
        let audit = self.change_audit();
        let (info, notice) = self
            .db()
            .write(move |store, swarm| {
                let channel = changeable_channel(store, swarm, &actor, &channel_id)?;
                store.set_purpose(swarm, &channel.id, purpose.as_deref())?;
                audit.record(
                    store,
                    ChangeBy::from(&actor),
                    ChangeAt::Swarm(swarm),
                    "set_purpose",
                    &channel.id,
                )?;
                let (viewer, notice) = match &actor {
                    Actor::Avatar(agent) => (Some(agent.handle.as_str()), None),
                    Actor::Operator(_) => {
                        let who = rules.operator_words(&actor)?;
                        let text = match &purpose {
                            Some(p) => format!("{who} changed the purpose to: {p}"),
                            None => format!("{who} cleared the purpose."),
                        };
                        (
                            None,
                            Some(rules.post_as_operator(store, swarm, &channel, text)?),
                        )
                    }
                };
                let info = channel_info(
                    store,
                    swarm,
                    &channel.id,
                    viewer,
                    None,
                    settings.member_preview,
                )?;
                Ok::<_, RuleError>((info, notice))
            })
            .await?;
        if let Some(message) = notice {
            self.publish_message(&message);
        }
        Ok(info)
    }
}

fn note(store: &Reader<'_>, swarm: &SwarmId, channel_id: &str) -> Result<ChannelNote> {
    let summary = store
        .channel_summary(swarm, channel_id, None, None)?
        .ok_or_else(|| RuleError::channel_not_found(channel_id))?;
    Ok(ChannelNote {
        channel_id: channel_id.to_string(),
        text: summary.note.text,
        edited_by: summary.note.edited_by,
        edited_at: summary.note.edited_at,
    })
}

/// A page of a channel's members, each with when it last sent a message
/// there, as `viewer` sees it.
fn members_page(
    store: &Reader<'_>,
    swarm: &SwarmId,
    viewer: &str,
    channel_id: &str,
    limit: usize,
    cursor: Option<&str>,
) -> Result<Members> {
    let total = store.member_count(swarm, channel_id)?;
    let owner = store.channel(swarm, channel_id)?.and_then(|c| c.owner);
    let mut items: Vec<AgentInfo> = store
        .members_by_name(swarm, channel_id, cursor, limit + 1)?
        .into_iter()
        .map(|a| {
            let last_sent =
                super::waiting::last_sent(store, swarm, &a.name, Some(channel_id), Some(viewer))?;
            Ok(AgentInfo {
                last_sent,
                ..AgentInfo::from(a)
            })
        })
        .collect::<Result<_>>()?;
    let next_cursor = if items.len() > limit {
        items.truncate(limit);
        items.last().map(|a| a.handle.clone())
    } else {
        None
    };
    Ok(Members {
        channel_id: channel_id.to_string(),
        total,
        owner,
        page: Page { items, next_cursor },
    })
}

fn free_channel_id(store: &Reader<'_>, entropy: &dyn Entropy) -> Result<String> {
    for _ in 0..MAX_CHANNEL_ID_ATTEMPTS {
        let id = names::channel_id(entropy, CHANNEL_RANDOM_LEN);
        if !store.channel_id_taken(&id)? {
            return Ok(id);
        }
    }
    Err(RuleError::new(
        Code::Internal,
        "could not find a free channel ID",
    ))
}

fn clean_name(name: &str, max_chars: usize) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(RuleError::invalid("channel name must not be empty"));
    }
    if name.chars().count() > max_chars {
        return Err(RuleError::invalid(format!(
            "channel name must be at most {max_chars} characters"
        )));
    }
    if name.chars().any(char::is_control) {
        return Err(RuleError::invalid(
            "channel name must not contain line breaks or control characters",
        ));
    }
    Ok(name.to_string())
}

/// A trimmed purpose, or `None` if it is empty.
fn clean_purpose(purpose: Option<&str>, max_chars: usize) -> Result<Option<String>> {
    let Some(purpose) = purpose.map(str::trim).filter(|p| !p.is_empty()) else {
        return Ok(None);
    };
    if purpose.chars().count() > max_chars {
        return Err(RuleError::invalid(format!(
            "purpose must be at most {max_chars} characters"
        )));
    }
    Ok(Some(purpose.to_string()))
}

/// Reads back a cursor [`channel_cursor`] made: the last channel's name and
/// ID.
pub(super) fn decode_channel_cursor(cursor: &str) -> Result<(String, String)> {
    let bad = || RuleError::invalid("`cursor` is not one this server gave out");
    let (hex, id) = cursor.split_once('.').ok_or_else(bad)?;
    if hex.len() % 2 != 0 {
        return Err(bad());
    }
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16))
        .collect::<std::result::Result<Vec<u8>, _>>()
        .map_err(|_| bad())?;
    let name = String::from_utf8(bytes).map_err(|_| bad())?;
    Ok((name, id.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_round_trips() {
        let c = channel_cursor(&ChannelInfo {
            note: ChannelNote {
                channel_id: "ch_abc".into(),
                text: String::new(),
                edited_by: None,
                edited_at: None,
            },
            id: "ch_abc".into(),
            name: "général.x".into(),
            purpose: None,
            open: true,
            created_by: "a".into(),
            created_at: "t".into(),
            owner: None,
            member_count: 0,
            members_preview: Vec::new(),
            is_member: false,
            new_messages: None,
        });
        assert_eq!(
            decode_channel_cursor(&c).unwrap(),
            ("général.x".to_string(), "ch_abc".to_string())
        );
        assert!(decode_channel_cursor("zz.ch_abc").is_err());
        assert!(decode_channel_cursor("nodot").is_err());
    }

    #[test]
    fn names_and_purposes_are_checked() {
        assert_eq!(clean_name("  general ", 64).unwrap(), "general");
        assert!(clean_name("", 64).is_err());
        assert!(clean_name("a\nb", 64).is_err());
        assert!(clean_name(&"x".repeat(65), 64).is_err());
        assert_eq!(clean_purpose(Some("  "), 500).unwrap(), None);
        assert!(clean_purpose(Some(&"x".repeat(501)), 500).is_err());
    }
}
