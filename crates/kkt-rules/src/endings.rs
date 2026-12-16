//! Promptly ends product waits and feeds after a committed change.

use crate::*;
use kkt_api_admin::{Ending, Endings, Via};
use std::collections::HashSet;

pub(crate) struct AccessEndings(pub(crate) Rules);

impl Endings for AccessEndings {
    fn end(&self, _via: Via, endings: Vec<Ending>) -> Answer<'_, ()> {
        Box::pin(async move {
            if endings.is_empty() {
                return Ok(());
            }
            let endings = self
                .0
                .db()
                .read(move |store, _| {
                    let swarms = endings
                        .iter()
                        .map(|ending| match ending {
                            Ending::User { swarm, .. } | Ending::Avatar { swarm, .. } => swarm,
                        })
                        .collect::<HashSet<_>>();
                    for swarm in swarms {
                        if store.org_in(swarm)?.is_none() {
                            return Err(RuleError::new(Code::NotFound, "no such swarm"));
                        }
                    }
                    Ok(endings)
                })
                .await?;
            for ending in endings {
                match ending {
                    Ending::User { swarm, user } => {
                        self.0.inner.waiting.end_user(&swarm, &user);
                        self.0
                            .inner
                            .events
                            .in_swarm(swarm.as_str())
                            .end_feeds(&user);
                    }
                    Ending::Avatar { swarm, handle } => {
                        self.0.inner.waiting.end_avatar(&swarm, &handle)
                    }
                }
            }
            Ok(())
        })
    }
}
