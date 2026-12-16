//! The rules' store on the real backend. kkt-rules' own tests run on
//! kkt-db's fast stand-in, whose SQL is its own; this runs the store's
//! questions and changes on kkt-db-sqlite's translation, which the program
//! ships. It is purpose-built integration coverage, not a repeat of the
//! rules' tests: keep it even though they pass.
//!
//! `swarms_stay_apart` asks every store read that takes a swarm, many ways,
//! and makes every change, in two swarms, and checks that neither sees the
//! other: the store's whole surface, on SQLite.

#[tokio::test]
async fn the_store_keeps_swarms_apart_on_sqlite() {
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
        Audit, NewChannel, Operator, Permission, Permissions, Position, ReadQuery, Scope,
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
    let mut channels = Vec::new();
    for name in ["quiet", "still", "busy"] {
        let new = NewChannel {
            name: name.into(),
            open: true,
            purpose: None,
            members: vec![],
        };
        channels.push(rules.create_channel(&me, new).await.expect("channel").id);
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

    let operator = Operator::new(
        Permissions::of(&[Permission::Read], Scope::Server, UserId::main(), None),
        Audit::CommandLine,
    );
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
        let allowed = match name {
            "the front page" => (MANY - FEW) as u64 * FRONT_PAGE_STEPS_A_MESSAGE,
            // A walk takes several steps a message. A search varies by less
            // than this, with how its index is laid out.
            _ => (MANY - FEW) as u64 / 4,
        };
        assert!(
            many <= few + allowed,
            "{name}: {few} steps with {FEW} messages, {many} with {MANY}"
        );
    }
}
