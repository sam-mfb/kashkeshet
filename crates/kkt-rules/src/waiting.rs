//! Open waits and the short grace after normal completion, held in memory
//! only.
use super::*;
use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
#[cfg(feature = "multi_org")]
use tokio::sync::oneshot;

#[derive(Default)]
pub struct Waiting(Mutex<State>);
#[derive(Default)]
struct State {
    next: u64,
    calls: HashMap<u64, Call>,
}
struct Call {
    swarm: SwarmId,
    agent: String,
    channels: Option<Vec<String>>,
    until: Option<Time>,
    #[cfg(feature = "multi_org")]
    ending: Option<(UserId, oneshot::Sender<()>)>,
}
pub(super) struct Guard<'a> {
    waiting: &'a Waiting,
    id: u64,
    completed: bool,
    #[cfg(feature = "multi_org")]
    ended: Option<oneshot::Receiver<()>>,
}
impl Waiting {
    /// Records that `agent` of `swarm` is waiting, on `channels` or on all
    /// of its own.
    pub(super) fn start(
        &self,
        swarm: &SwarmId,
        agent: &str,
        channels: Option<Vec<String>>,
        now: Time,
        #[cfg(feature = "multi_org")] owner: Option<UserId>,
    ) -> Guard<'_> {
        let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        state
            .calls
            .retain(|_, c| c.until.is_none_or(|end| !c.is(swarm, agent) && end > now));
        state.next += 1;
        let id = state.next;
        #[cfg(feature = "multi_org")]
        let (ending, ended) = match owner {
            Some(owner) => {
                let (tx, rx) = oneshot::channel();
                (Some((owner, tx)), Some(rx))
            }
            None => (None, None),
        };
        state.calls.insert(
            id,
            Call {
                swarm: swarm.clone(),
                agent: agent.into(),
                channels,
                until: None,
                #[cfg(feature = "multi_org")]
                ending,
            },
        );
        Guard {
            waiting: self,
            id,
            completed: false,
            #[cfg(feature = "multi_org")]
            ended,
        }
    }

    #[cfg(feature = "multi_org")]
    pub(super) fn end_avatar(&self, swarm: &SwarmId, handle: &str) {
        self.end_matching(|call, _| call.is(swarm, handle));
    }

    #[cfg(feature = "multi_org")]
    pub(super) fn end_user(&self, swarm: &SwarmId, user: &UserId) {
        self.end_matching(|call, owner| &call.swarm == swarm && owner == user);
    }

    #[cfg(feature = "multi_org")]
    fn end_matching(&self, covers: impl Fn(&Call, &UserId) -> bool) {
        let mut signals = Vec::new();
        {
            let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
            state.calls.retain(|_, call| {
                let Some((owner, _)) = &call.ending else {
                    return true;
                };
                if !covers(call, owner) {
                    return true;
                }
                if let Some((_, signal)) = call.ending.take() {
                    signals.push(signal);
                }
                false
            });
        }
        for signal in signals {
            let _ = signal.send(());
        }
    }
    /// Whether `agent` of `swarm` has an open wait, or one in its grace
    /// after finishing.
    pub(super) fn has_wait(&self, swarm: &SwarmId, agent: &str, now: Time) -> bool {
        !self.filters(swarm, agent, now).is_empty()
    }
    fn filters(&self, swarm: &SwarmId, agent: &str, now: Time) -> Vec<Option<Vec<String>>> {
        let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        state
            .calls
            .retain(|_, c| c.until.is_none_or(|end| end > now));
        state
            .calls
            .values()
            .filter(|c| c.is(swarm, agent))
            .map(|c| c.channels.clone())
            .collect()
    }
}
impl Call {
    fn is(&self, swarm: &SwarmId, agent: &str) -> bool {
        self.swarm == *swarm && self.agent == agent
    }
}
impl Guard<'_> {
    #[cfg(feature = "multi_org")]
    pub(super) async fn ended(&mut self) {
        match &mut self.ended {
            Some(ended) => {
                let _ = ended.await;
            }
            None => std::future::pending().await,
        }
    }

    pub(super) fn finish(mut self, until: Time) -> Result<()> {
        let mut state = self.waiting.0.lock().unwrap_or_else(|p| p.into_inner());
        let call = state.calls.get_mut(&self.id).ok_or_else(access_ended)?;
        call.until = Some(until);
        self.completed = true;
        Ok(())
    }
}

pub(super) fn access_ended() -> RuleError {
    RuleError::new(Code::Unauthenticated, "access to this avatar ended")
}
impl Drop for Guard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.waiting
                .0
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .calls
                .remove(&self.id);
        }
    }
}
/// When `agent` last sent a message `viewer` can see: in `channel` if given,
/// else in any channel. `viewer` is `None` for the human and admin agents,
/// who see every channel, so for them it is the plain value.
pub(super) fn last_sent(
    store: &Reader<'_>,
    swarm: &SwarmId,
    agent: &str,
    channel: Option<&str>,
    viewer: Option<&str>,
) -> Result<Option<String>> {
    Ok(store
        .latest_message_from(&SentFilter {
            agent: agent.to_string(),
            channel_id: channel.map(str::to_string),
            scope: access::scope(
                swarm,
                viewer.map_or(Viewer::Operator, Viewer::Agent),
                Need::See,
            ),
        })?
        .map(|m| m.created_at))
}

impl Rules {
    /// Adds only channels the viewer can see, still joined by the waiting
    /// agent, and the agent's latest message the viewer can see: in
    /// `channel` if given, else in any channel. `viewer` is `None` for the
    /// human and admin agents, who see every channel.
    pub(super) fn observed_agent(
        &self,
        store: &Reader<'_>,
        swarm: &SwarmId,
        record: AgentRecord,
        viewer: Option<&str>,
        channel: Option<&str>,
    ) -> Result<AgentInfo> {
        let filters = self
            .inner
            .waiting
            .filters(swarm, &record.name, self.inner.deps.clock.now());
        let mut ids = BTreeSet::new();
        for filter in filters {
            let channels = match filter {
                Some(ids) => ids,
                None => store.all_channel_ids(swarm, Some(&record.name))?,
            };
            for id in channels {
                let Some(facts) = store.channel(swarm, &id)? else {
                    continue;
                };
                if !store.is_member(swarm, &id, &record.name)? {
                    continue;
                }
                let who = match viewer {
                    None => Who::Operator,
                    // Seeing needs no ownership.
                    Some(handle) => Who::Agent {
                        member: store.is_member(swarm, &id, handle)?,
                        owner: false,
                    },
                };
                let channel = access::Channel::Live { open: facts.open };
                let visible = access::decide(channel, who, Need::See) == Decision::Allowed;
                if visible {
                    ids.insert(id);
                }
            }
        }
        let last_sent = last_sent(store, swarm, &record.name, channel, viewer)?;
        let mut info = AgentInfo::from(record);
        info.last_sent = last_sent;
        info.waiting_channels = ids.into_iter().collect();
        info.listening = channel.map_or(!info.waiting_channels.is_empty(), |id| {
            info.waiting_channels.iter().any(|c| c == id)
        });
        Ok(info)
    }
}

#[cfg(test)]
mod waiting_tests {
    use super::*;

    #[cfg(feature = "multi_org")]
    #[test]
    fn finishing_a_wait_after_its_ending_cannot_restore_it() {
        let waiting = Waiting::default();
        let swarm = SwarmId::main();
        let now = Time::from_parts(2026, 1, 1, 0, 0, 0).unwrap();
        let open = waiting.start(&swarm, "a", None, now, Some(UserId::main()));
        waiting.end_avatar(&swarm, "a");
        assert_eq!(
            open.finish(now + Span::seconds(3)).unwrap_err().code,
            Code::Unauthenticated
        );
        assert!(!waiting.has_wait(&swarm, "a", now));
    }

    #[test]
    fn a_wait_belongs_to_a_handle_in_one_swarm() {
        let waiting = Waiting::default();
        let (main, other) = (SwarmId::main(), SwarmId::new("sw_other"));
        let now = Time::from_parts(2026, 1, 1, 0, 0, 0).unwrap();
        let later = now + Span::seconds(5);

        let open = waiting.start(
            &main,
            "a",
            None,
            now,
            #[cfg(feature = "multi_org")]
            None,
        );
        assert!(waiting.has_wait(&main, "a", now));
        assert!(!waiting.has_wait(&other, "a", now));
        assert!(!waiting.has_wait(&main, "b", now));

        // A finished wait in its grace is not ended by the same handle
        // starting one in another swarm.
        open.finish(later).unwrap();
        let elsewhere = waiting.start(
            &other,
            "a",
            Some(vec!["ch_x".into()]),
            now,
            #[cfg(feature = "multi_org")]
            None,
        );
        assert!(waiting.has_wait(&main, "a", now));
        assert_eq!(waiting.filters(&main, "a", now), vec![None]);
        assert_eq!(
            waiting.filters(&other, "a", now),
            vec![Some(vec!["ch_x".to_string()])]
        );
        drop(elsewhere);
        assert!(!waiting.has_wait(&other, "a", now));
        assert!(waiting.has_wait(&main, "a", now));
    }
}
