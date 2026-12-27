//! The rules' store on the real backend. kkt-rules' own tests run on
//! kkt-db's fast stand-in, whose SQL is its own; this runs the store's
//! questions and changes on kkt-db-sqlite's translation, which the program
//! ships. It is purpose-built integration coverage, not a repeat of the
//! rules' tests: keep it even though they pass.
//!
//! `swarms_stay_apart_in` asks every store read that takes a swarm, many
//! ways, and makes every change, in two swarms and then in two orgs, and
//! checks that neither sees the other: the store's whole surface, on SQLite.

#[tokio::test]
async fn the_store_keeps_swarms_and_orgs_apart_on_sqlite() {
    let place = kkt_db_sqlite::MemoryPlace::new().expect("an in-memory SQLite database");
    let db = kkt_rules::Db::new(
        place
            .open_plans(&[kkt_rules::plan()])
            .expect("the core's tables"),
    );
    if let Err(leak) = kkt_rules::testing::swarms_stay_apart_in(&db).await {
        panic!("{leak}");
    }
}

/// The steps SQLite takes for each read, by name, in a swarm whose busy
/// channel has `busy` messages and whose two quiet ones have five each.
async fn steps_of_reads(busy: usize) -> Vec<(&'static str, u64)> {
    use kkt_api_agent::{
        Actor, Audit, NewChannel, Operator, Permission, Permissions, Position, ReadQuery, Scope,
        SearchQuery, UserId, WaitQuery,
    };
    use std::sync::{Arc, atomic::Ordering};
    use std::time::Duration;

    let place = kkt_db_sqlite::MemoryPlace::new().expect("an in-memory SQLite database");
    let db = place
        .open_plans(&[kkt_rules::plan()])
        .expect("the core's tables");
    let mut parts = kkt_rules::testing::Memory::new(
        Arc::new(kkt_clock::testing::FixedClock::new(
            kkt_clock::from_text("2026-10-23T14:00:00Z").expect("a time"),
        )),
        Arc::new(kkt_entropy::testing::SeqEntropy::new(1)),
    );
    parts.settings.sends_per_minute = u32::MAX;
    let rules = kkt_rules::testing::rules_on(kkt_rules::Db::new(db), parts)
        .await
        .expect("rules");
    let token = rules.register().await.expect("register").token;
    let me = rules
        .authenticate(Some(&token))
        .await
        .expect("authenticate");
    let silent = rules.register().await.expect("register").handle;
    let operator = Operator::new(
        Permissions::of(
            &[Permission::Read, Permission::Change],
            Scope::Server,
            UserId::main(),
            None,
        ),
        Audit::CommandLine,
    );
    let actor = Actor::Operator(operator.clone());
    let mut channels = Vec::new();
    for name in ["quiet", "still", "busy"] {
        let new = NewChannel {
            name: name.into(),
            open: true,
            purpose: None,
            members: vec![],
        };
        let made = if name == "busy" {
            rules
                .create_channel_as_operator(
                    actor.clone(),
                    NewChannel {
                        members: vec![me.handle.clone()],
                        ..new
                    },
                )
                .await
        } else {
            rules.create_channel(&me, new).await
        };
        channels.push(made.expect("channel").id);
    }
    let [quiet, still, crowded] = &channels[..] else {
        unreachable!("three channels")
    };
    for i in 0..5 {
        for channel in [quiet, still] {
            let body = format!("rare {i}");
            rules.send(&me, channel.clone(), body).await.expect("send");
        }
    }
    let mut newest = 0;
    for i in 0..busy {
        let body = format!("common {i}");
        let sent = rules.send(&me, crowded.clone(), body).await.expect("send");
        newest = sent.id;
    }

    let read = |channel: &String, position| ReadQuery {
        channel_id: channel.clone(),
        position,
        from_agent: None,
        limit: 20,
    };
    let search = || SearchQuery {
        query: Some("rare".into()),
        phrase: None,
        channel_id: None,
        from_agent: None,
        after_id: None,
        before_id: None,
        since: None,
        until: None,
        limit: 20,
    };
    let wait = |after_id, channel_ids| WaitQuery {
        after_id,
        channel_ids,
        timeout: Some(Duration::ZERO),
        limit: 20,
    };
    let hour = Duration::from_secs(3600);
    let steps = place.count_steps().expect("a step counter");
    let mut taken = Vec::new();
    macro_rules! count {
        ($name:expr, $read:expr) => {{
            steps.store(0, Ordering::Relaxed);
            $read.await.expect($name);
            taken.push(($name, steps.load(Ordering::Relaxed)));
        }};
    }
    count!(
        "newest, quiet",
        rules.read(&me, read(quiet, Position::Latest))
    );
    count!(
        "from the first, quiet",
        rules.read(&me, read(quiet, Position::After(0)))
    );
    count!(
        "newest, busy",
        rules.read(&me, read(crowded, Position::Latest))
    );
    let from_silent = ReadQuery {
        from_agent: Some(silent.clone()),
        ..read(crowded, Position::Latest)
    };
    count!("from a silent avatar, busy", rules.read(&me, from_silent));
    let from_operator = ReadQuery {
        from_agent: Some("operator".into()),
        ..read(crowded, Position::Latest)
    };
    steps.store(0, Ordering::Relaxed);
    let page = rules
        .read(&me, from_operator.clone())
        .await
        .expect("operator messages");
    taken.push(("from the operator, busy", steps.load(Ordering::Relaxed)));
    let [message] = page.messages.as_slice() else {
        panic!("expected one operator message: {:?}", page.messages);
    };
    assert_eq!(message.agent, "operator");
    assert_eq!(message.channel_id, *crowded);
    assert_eq!(page.more, None);
    for position in [
        Position::After(message.id - 1),
        Position::Before(message.id + 1),
    ] {
        let page = rules
            .read(
                &me,
                ReadQuery {
                    position,
                    ..from_operator.clone()
                },
            )
            .await
            .expect("operator messages in range");
        assert_eq!(page.messages.as_slice(), std::slice::from_ref(message));
        assert_eq!(page.more, None);
    }
    count!("one message", rules.get_message(&me, newest));
    count!("recent activity", rules.activity(&me, newest - 5));
    count!(
        "a wait",
        rules.wait_for_messages(&me, wait(newest - 5, None))
    );
    let one = Some(vec![quiet.clone()]);
    let two = Some(vec![quiet.clone(), still.clone()]);
    count!(
        "a wait on one channel from the first",
        rules.wait_for_messages(&me, wait(0, one))
    );
    count!(
        "a wait on two from the first",
        rules.wait_for_messages(&me, wait(0, two.clone()))
    );
    count!(
        "new messages in two, for the admin",
        rules.admin_new_messages(&operator, 0, two, 20)
    );
    count!("a rare word", rules.search(&me, search()));
    count!("the front page", rules.overview(&operator, hour, hour));

    // Two newer operator messages in another channel fill the sender
    // window of a one-message read. The older match must still be found.
    for name in ["later", "latest"] {
        rules
            .create_channel_as_operator(
                actor.clone(),
                NewChannel {
                    name: name.into(),
                    open: true,
                    purpose: None,
                    members: vec![],
                },
            )
            .await
            .expect("an operator message in another channel");
    }
    let page = rules
        .read(
            &me,
            ReadQuery {
                limit: 1,
                ..from_operator
            },
        )
        .await
        .expect("operator messages in the requested channel");
    assert_eq!(page.messages.as_slice(), std::slice::from_ref(message));
    assert_eq!(page.more, None);
    taken
}

/// What a read costs follows what it returns, not how much else the swarm
/// holds. The store names the swarm in every question, so SQLite could
/// answer each by walking the swarm; the indexes are there so that it need
/// not. The front page counts every message, so its cost grows, but by a
/// few steps a message: it reads no message's row, and sorts none.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_costs_the_same_however_many_messages_the_swarm_has() {
    const FEW: usize = 200;
    const MANY: usize = 1200;
    /// Nine when this was written.
    const FRONT_PAGE_STEPS_A_MESSAGE: u64 = 12;

    let (few, many) = (steps_of_reads(FEW).await, steps_of_reads(MANY).await);
    for (&(name, few), &(_, many)) in few.iter().zip(&many) {
        if name == "from the operator, busy" {
            eprintln!("{name}: {few} steps with {FEW} messages, {many} with {MANY}");
        }
        let allowed = match name {
            "the front page" => (MANY - FEW) as u64 * FRONT_PAGE_STEPS_A_MESSAGE,
            // How a search's index is laid out varies with what is in it.
            "a rare word" => few / 5,
            _ => few / 10,
        };
        assert!(
            many <= few + allowed,
            "{name}: {few} steps with {FEW} messages, {many} with {MANY}"
        );
    }
}
