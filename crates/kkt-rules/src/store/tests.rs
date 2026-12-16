//! Store tests: the methods that hold logic of their own (filters, paging
//! bounds, quoting), and that a failed write changes nothing. Files, copies
//! and reopening are the program's tests (`tests/database_files.rs`).

use super::*;
use kkt_db::{Condition, Select, Sort, Value, col, through};

/// A fresh database in memory, with the core's tables.
fn memory() -> Db {
    let place = kkt_db::testing::FastPlace::new().expect("an in-memory database");
    Db::new(place.open_plans(&[plan()]).expect("the core's tables"))
}

const T: &str = "2026-10-23T14:00:00Z";
/// The ID of the one server run [`world`] records.
const WORLD_RUN: i64 = 1;

fn run(version: &str) -> NewServerRunRecord {
    NewServerRunRecord {
        started_at: T.into(),
        version: version.into(),
        git_commit: "abc123".into(),
        settings: "default_limit=20".into(),
        instructions_sha256: "00".into(),
    }
}

/// Agents `a`, `b` and `c`; an open channel `ch_open` ("beta", purpose
/// "parser work") with `a` and `b`; a closed channel `ch_closed` ("alpha")
/// with `a` only; and one message per (channel, agent) pair listed.
async fn world(messages: &[(&'static str, &'static str, &'static str)]) -> Db {
    let db = memory();
    let messages = messages.to_vec();
    db.write(move |w| {
        let run_id = w.insert_server_run(&run("1.0.0"))?;
        for name in ["a", "b", "c"] {
            w.insert_agent(
                &SwarmId::main(),
                &UserId::main(),
                &NewAgentRecord {
                    name: name.into(),
                    token_hash: Some(name.as_bytes().to_vec()),
                    recovery_hash: None,
                    created_at: T.into(),
                    last_seen: None,
                    run_id,
                },
            )?;
        }
        for (id, name, purpose, open) in [
            ("ch_open", "beta", Some("parser work"), true),
            ("ch_closed", "alpha", None, false),
        ] {
            w.insert_channel(
                &SwarmId::main(),
                &NewChannelRecord {
                    id: id.into(),
                    name: name.into(),
                    purpose: purpose.map(str::to_string),
                    open,
                    created_by: "a".into(),
                    created_at: T.into(),
                    owner: Some("a".into()),
                    run_id,
                },
            )?;
        }
        w.add_member(&SwarmId::main(), "ch_open", "a", T)?;
        w.add_member(&SwarmId::main(), "ch_open", "b", T)?;
        w.add_member(&SwarmId::main(), "ch_closed", "a", T)?;
        for (channel_id, agent, body) in messages {
            w.insert_message(
                &SwarmId::main(),
                &NewMessageRecord {
                    channel_id: channel_id.into(),
                    agent: agent.into(),
                    body: body.into(),
                    created_at: T.into(),
                    run_id,
                },
            )?;
        }
        Ok::<_, StoreError>(())
    })
    .await
    .expect("seed");
    db
}

/// Live channels that are open or that `agent` is in. The rules decide what
/// a scope holds; these two stand in for what they ask for most.
fn visible(agent: &str) -> ChannelScope {
    ChannelScope::new(SwarmId::main(), Some(agent.into()), |k| {
        !k.hidden && (k.open || k.member)
    })
}

/// Live channels `agent` is in.
fn joined(agent: &str) -> ChannelScope {
    ChannelScope::new(SwarmId::main(), Some(agent.into()), |k| {
        !k.hidden && k.member
    })
}

fn filter(viewer: &str) -> ChannelFilter {
    ChannelFilter {
        scope: visible(viewer),
        shared_with: None,
        text: None,
        after: None,
        limit: 100,
    }
}

async fn channel_ids(db: &Db, f: ChannelFilter) -> Vec<String> {
    db.read(move |r| r.channel_ids(&f))
        .await
        .expect("channel_ids")
}

#[tokio::test]
async fn channel_ids_show_closed_channels_to_members_only() {
    let db = world(&[]).await;
    assert_eq!(
        channel_ids(&db, filter("a")).await,
        ["ch_closed", "ch_open"]
    );
    assert_eq!(channel_ids(&db, filter("c")).await, ["ch_open"]);
}

/// A scope selects a channel exactly when its kind is allowed: one channel of
/// each kind, and a scope that allows only that kind, finds only it. With no
/// viewer, no channel counts as joined or owned.
#[tokio::test]
async fn a_scope_selects_exactly_the_kinds_it_allows() {
    let db = world(&[]).await;
    let kinds: Vec<ChannelKind> = ChannelKind::all().collect();
    assert_eq!(kinds.len(), 16);
    let id = |k: &ChannelKind| {
        format!(
            "ch_{}{}{}{}",
            k.hidden as u8, k.open as u8, k.member as u8, k.owner as u8
        )
    };
    let setup: Vec<(String, ChannelKind)> = kinds.iter().map(|k| (id(k), *k)).collect();
    db.write(move |w| {
        for (id, k) in &setup {
            w.insert_channel(
                &SwarmId::main(),
                &NewChannelRecord {
                    id: id.clone(),
                    name: id.clone(),
                    purpose: None,
                    open: k.open,
                    created_by: "a".into(),
                    created_at: T.into(),
                    owner: Some(if k.owner { "c" } else { "a" }.into()),
                    run_id: WORLD_RUN,
                },
            )?;
            if k.hidden {
                w.hide_channel(&SwarmId::main(), id)?;
            }
            if k.member {
                w.add_member(&SwarmId::main(), id, "c", T)?;
            }
        }
        Ok::<_, StoreError>(())
    })
    .await
    .expect("seed");
    let in_world = ["ch_open", "ch_closed"];
    for want in &kinds {
        let only = |viewer: Option<&str>| ChannelFilter {
            scope: ChannelScope::new(SwarmId::main(), viewer.map(str::to_string), |k| k == *want),
            ..filter("c")
        };
        let mut found = channel_ids(&db, only(Some("c"))).await;
        // The world's two channels are live and `c` is not in them.
        found.retain(|id| !in_world.contains(&id.as_str()));
        assert_eq!(found, [id(want)], "{want:?}");
        let mut unseen = channel_ids(&db, only(None)).await;
        unseen.retain(|id| !in_world.contains(&id.as_str()));
        let expected: Vec<String> = if want.member || want.owner {
            vec![]
        } else {
            let mut ids: Vec<String> = kinds
                .iter()
                .filter(|k| k.hidden == want.hidden && k.open == want.open)
                .map(id)
                .collect();
            ids.sort();
            ids
        };
        assert_eq!(unseen, expected, "no viewer, {want:?}");
    }
}

#[tokio::test]
async fn channel_ids_filter_by_membership_sharing_and_text() {
    let db = world(&[]).await;
    let member_only = ChannelFilter {
        scope: joined("b"),
        ..filter("b")
    };
    assert_eq!(channel_ids(&db, member_only).await, ["ch_open"]);
    let shared = ChannelFilter {
        shared_with: Some("b".into()),
        ..filter("a")
    };
    assert_eq!(channel_ids(&db, shared).await, ["ch_open"]);
    // Text matches the purpose as well as the name, and `%` is literal.
    let by_purpose = ChannelFilter {
        text: Some("parser".into()),
        ..filter("a")
    };
    assert_eq!(channel_ids(&db, by_purpose).await, ["ch_open"]);
    let wildcard = ChannelFilter {
        text: Some("%".into()),
        ..filter("a")
    };
    assert!(channel_ids(&db, wildcard).await.is_empty());
}

#[tokio::test]
async fn channel_ids_continue_after_a_name_and_id() {
    let db = world(&[]).await;
    let first = ChannelFilter {
        limit: 1,
        ..filter("a")
    };
    assert_eq!(channel_ids(&db, first).await, ["ch_closed"]);
    let rest = ChannelFilter {
        after: Some(("alpha".into(), "ch_closed".into())),
        ..filter("a")
    };
    assert_eq!(channel_ids(&db, rest).await, ["ch_open"]);
}

#[tokio::test]
async fn channel_messages_respect_range_bounds_and_order() {
    let db = world(&[
        ("ch_open", "a", "1"),
        ("ch_open", "b", "2"),
        ("ch_open", "a", "3"),
        ("ch_open", "b", "4"),
    ])
    .await;
    let ids = |range: MessageRange, from: Option<&'static str>, limit: usize| {
        let db = db.clone();
        async move {
            db.read(move |r| r.channel_messages(&SwarmId::main(), "ch_open", from, range, limit))
                .await
                .expect("messages")
                .into_iter()
                .map(|m| m.id)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(ids(MessageRange::Latest, None, 2).await, [4, 3]);
    assert_eq!(ids(MessageRange::After(2), None, 10).await, [3, 4]);
    assert_eq!(ids(MessageRange::Before(3), None, 10).await, [2, 1]);
    assert_eq!(ids(MessageRange::Latest, Some("a"), 10).await, [3, 1]);
}

#[tokio::test]
async fn newer_messages_cover_only_my_channels_and_the_ones_listed() {
    let db = world(&[
        ("ch_open", "a", "1"),
        ("ch_closed", "a", "2"),
        ("ch_open", "b", "3"),
    ])
    .await;
    let newer = |member: &'static str, channel_ids: Option<Vec<String>>| {
        let db = db.clone();
        async move {
            db.read(move |r| {
                let f = NewerFilter {
                    scope: joined(member),
                    after_id: 1,
                    channel_ids,
                };
                Ok::<_, StoreError>((r.newer_messages(&f, 10)?, r.count_newer_messages(&f)?))
            })
            .await
            .expect("newer")
        }
    };
    let (messages, count) = newer("a", None).await;
    assert_eq!(messages.iter().map(|m| m.id).collect::<Vec<_>>(), [2, 3]);
    assert_eq!(count, 2);
    let (messages, count) = newer("a", Some(vec!["ch_open".into()])).await;
    assert_eq!(messages.iter().map(|m| m.id).collect::<Vec<_>>(), [3]);
    assert_eq!(count, 1);
    // `b` is not in the closed channel, so message 2 is not theirs to see.
    let (messages, _) = newer("b", None).await;
    assert_eq!(messages.iter().map(|m| m.id).collect::<Vec<_>>(), [3]);
}

/// Listed channels are asked about one at a time. That must answer exactly
/// as the one question over them all does: the same messages in the same
/// order, cut at the same place, and the same count, whatever the list
/// repeats or may not see.
#[tokio::test]
async fn listed_channels_answer_as_one_question_over_them_all_would() {
    const CHANNELS: u64 = 8;
    // The same numbers every time: a multiplicative generator.
    let mut state: u64 = 20_261_023;
    let mut draw = move |below: u64| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        (state >> 33) % below
    };
    let db = world(&[]).await;
    let sent: Vec<u64> = (0..400).map(|_| draw(CHANNELS)).collect();
    db.write(move |w| {
        let home = SwarmId::main();
        for i in 0..CHANNELS {
            let id = format!("ch_{i}");
            w.insert_channel(&home, &open_channel(&id, "a"))?;
            // `a` is in all but the last two.
            if i < CHANNELS - 2 {
                w.add_member(&home, &id, "a", T)?;
            }
        }
        for i in sent {
            w.insert_message(&home, &message(&format!("ch_{i}"), "b"))?;
        }
        Ok::<_, StoreError>(())
    })
    .await
    .expect("channels and messages");

    for _ in 0..300 {
        // Up to twelve of eight channels and one there is not, so most
        // lists repeat some.
        let listed: Vec<String> = (0..=draw(12))
            .map(|_| format!("ch_{}", draw(CHANNELS + 1)))
            .collect();
        let after_id = draw(420) as i64;
        let n = draw(30) as usize;
        db.read(move |r| {
            let home = SwarmId::main();
            let one_question = |members_only: bool| {
                let mut all = vec![
                    Condition::Gt(col("number"), after_id.into()),
                    Condition::Eq(col("swarm"), home.as_str().into()),
                    Condition::OneOf(col("channel_id"), listed.iter().map(Value::from).collect()),
                ];
                if members_only {
                    let mine = Select::columns("memberships_v2", &["channel_id"])
                        .filter(Condition::Eq(through("agent_id", "name"), "a".into()));
                    all.push(Condition::In(col("channel_id"), Box::new(mine)));
                }
                let select = Select::columns("messages_v2", &["number", "channel_id"])
                    .filter(Condition::All(all))
                    .order(Sort::asc(col("number")));
                r.0.select(&select)?
                    .iter()
                    .map(|row| Ok((row.get(0)?, row.get(1)?)))
                    .collect::<StoreResult<Vec<(i64, String)>>>()
            };
            let seen = |messages: Vec<Message>| -> Vec<(i64, String)> {
                messages.into_iter().map(|m| (m.id, m.channel_id)).collect()
            };
            let about = format!("{listed:?} after {after_id}, {n}");

            let expected = one_question(true)?;
            let filter = NewerFilter {
                scope: joined("a"),
                after_id,
                channel_ids: Some(listed.clone()),
            };
            assert_eq!(
                r.count_newer_messages(&filter)?,
                expected.len() as i64,
                "{about}"
            );
            let cut: Vec<_> = expected.into_iter().take(n).collect();
            assert_eq!(seen(r.newer_messages(&filter, n)?), cut, "{about}");

            let expected = one_question(false)?;
            let count = r.count_any_newer_messages(&home, after_id, Some(&listed))?;
            assert_eq!(count, expected.len() as i64, "{about}");
            let cut: Vec<_> = expected.into_iter().take(n).collect();
            let found = r.any_newer_messages(&home, after_id, Some(&listed), n)?;
            assert_eq!(seen(found), cut, "{about}");
            Ok::<_, StoreError>(())
        })
        .await
        .expect("the same answers");
    }
}

/// A page from many backlogged channels reads the bodies on that page and no
/// others, however many channels are listed.
#[tokio::test]
async fn a_page_from_many_channels_reads_only_its_own_bodies() {
    const CHANNELS: usize = 30;
    const PAGE: usize = 10;
    const BODY: usize = 1000;
    let place = kkt_db::testing::FastPlace::new().expect("an in-memory database");
    let backend = place.open_plans(&[plan()]).expect("the core's tables");
    let counted = kkt_db::testing::FaultyBackend::new(backend);
    let db = Db::new(std::sync::Arc::new(counted.clone()));
    let ids: Vec<String> = (0..CHANNELS).map(|i| format!("ch_{i}")).collect();
    let made = ids.clone();
    db.write(move |w| {
        let home = SwarmId::main();
        w.insert_server_run(&run("1.0.0"))?;
        w.insert_agent(&home, &UserId::main(), &avatar("a", ""))?;
        for id in &made {
            w.insert_channel(&home, &open_channel(id, "a"))?;
            w.add_member(&home, id, "a", T)?;
        }
        for _ in 0..PAGE {
            for id in &made {
                let long = NewMessageRecord {
                    body: "x".repeat(BODY),
                    ..message(id, "a")
                };
                w.insert_message(&home, &long)?;
            }
        }
        Ok::<_, StoreError>(())
    })
    .await
    .expect("a backlog in every channel");

    for admin in [false, true] {
        let before = counted.text_given();
        let ids = ids.clone();
        let page = db
            .read(move |r| {
                if admin {
                    return r.any_newer_messages(&SwarmId::main(), 0, Some(&ids), PAGE);
                }
                let filter = NewerFilter {
                    scope: joined("a"),
                    after_id: 0,
                    channel_ids: Some(ids),
                };
                r.newer_messages(&filter, PAGE)
            })
            .await
            .expect("a page");
        assert_eq!(page.len(), PAGE);
        let given = counted.text_given() - before;
        assert!(given >= (PAGE * BODY) as u64, "{given}");
        assert!(
            given < (2 * PAGE * BODY) as u64,
            "{given} bytes for the page"
        );
    }
}

/// Several avatars last seen in the same second are in the order they
/// registered, whatever their names or tokens.
#[tokio::test]
async fn avatars_last_seen_together_are_in_the_order_they_registered() {
    let db = memory();
    let names = ["mole", "wren", "ant", "toad", "bee"];
    db.write(move |w| {
        w.insert_server_run(&run("1.0.0"))?;
        for (i, name) in names.iter().enumerate() {
            let agent = avatar(name, &format!("{}", 9 - i));
            w.insert_agent(&SwarmId::main(), &UserId::main(), &agent)?;
        }
        w.set_last_seen(&SwarmId::main(), "toad", "2026-10-24T00:00:00Z")?;
        Ok::<_, StoreError>(())
    })
    .await
    .expect("avatars");
    let order = db
        .read(|r| r.agents_by_last_seen(&SwarmId::main()))
        .await
        .expect("avatars");
    let order: Vec<_> = order.into_iter().map(|agent| agent.name).collect();
    assert_eq!(order, ["toad", "mole", "wren", "ant", "bee"]);
}

#[tokio::test]
async fn runs_are_listed_newest_first_and_stamp_what_they_create() {
    let db = world(&[("ch_open", "a", "hello")]).await;
    let second = db
        .write(|w| w.insert_server_run(&run("2.0.0")))
        .await
        .expect("second run");
    let runs = db.read(|r| r.server_runs()).await.expect("runs");
    assert_eq!(
        runs.iter().map(|r| r.version.as_str()).collect::<Vec<_>>(),
        ["2.0.0", "1.0.0"]
    );
    assert_eq!(runs[0].id, second);
    let first = runs[1].id;
    let agent = db
        .read(|r| r.agent(&SwarmId::main(), "a"))
        .await
        .expect("agent")
        .expect("a");
    assert_eq!(agent.run_id, Some(first));
    let message = db
        .read(|r| r.message(&SwarmId::main(), 1))
        .await
        .expect("message")
        .expect("1");
    assert_eq!(message.run_id, Some(first));
}

#[tokio::test]
async fn name_pages_start_after_the_cursor() {
    let db = world(&[]).await;
    let names = |text: Option<&'static str>, after: Option<&'static str>, limit: usize| {
        let db = db.clone();
        async move {
            db.read(move |r| r.agents(&SwarmId::main(), text, None, after, limit))
                .await
                .expect("agents")
                .into_iter()
                .map(|a| a.name)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(names(None, Some("a"), 1).await, ["b"]);
    assert_eq!(names(None, Some("c"), 10).await, Vec::<String>::new());
    // `_` is literal, not a one-character wildcard.
    assert_eq!(names(Some("_"), None, 10).await, Vec::<String>::new());
    let members = db
        .read(|r| r.members_by_name(&SwarmId::main(), "ch_open", Some("a"), 10))
        .await
        .expect("members");
    assert_eq!(
        members.into_iter().map(|a| a.name).collect::<Vec<_>>(),
        ["b"]
    );
}

#[tokio::test]
async fn agent_query_matches_descriptions_with_literal_patterns_and_name_cursors() {
    let db = world(&[]).await;
    db.write(|w| {
        w.set_description(&SwarmId::main(), "a", Some("a worker: #152 100%_\\"))?;
        w.set_description(&SwarmId::main(), "b", Some("WORKER: #152"))?;
        w.set_description(&SwarmId::main(), "c", Some("worker: #152"))?;
        w.hide_agent(&SwarmId::main(), "c", T)
    })
    .await
    .unwrap();
    let first = db
        .read(|r| r.agents(&SwarmId::main(), Some("worker: #152"), None, None, 1))
        .await
        .unwrap();
    assert_eq!(
        first.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
        ["a"]
    );
    let second = db
        .read(|r| r.agents(&SwarmId::main(), Some("worker: #152"), None, Some("a"), 10))
        .await
        .unwrap();
    assert_eq!(
        second.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
        ["b"]
    );
    for query in ["%_\\", "a"] {
        let rows = db
            .read(move |r| r.agents(&SwarmId::main(), Some(query), None, None, 10))
            .await
            .unwrap();
        assert_eq!(
            rows.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(),
            ["a"]
        );
    }
    db.write(|w| w.set_description(&SwarmId::main(), "a", None))
        .await
        .unwrap();
    assert!(
        db.read(|r| r.agents(&SwarmId::main(), Some("100%"), None, None, 10))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn clients_are_replaced_cleared_and_listed_with_members() {
    let db = world(&[]).await;
    let run_id = db.read(|r| r.server_runs()).await.unwrap()[0].id;
    let client = AgentClient {
        name: "Codex".into(),
        version: "1.2".into(),
        recorded_at: T.into(),
        run_id,
    };
    let saved = client.clone();
    db.write(move |w| w.set_agent_client(&SwarmId::main(), "b", Some(&saved)))
        .await
        .unwrap();
    let members = db
        .read(|r| r.members_by_name(&SwarmId::main(), "ch_open", None, 10))
        .await
        .unwrap();
    assert_eq!(members[0].client, None);
    assert_eq!(members[1].client, Some(client));
    assert!(
        db.write(|w| w.set_agent_client(
            &SwarmId::main(),
            "b",
            Some(&AgentClient {
                name: "bad".into(),
                version: "0".into(),
                recorded_at: T.into(),
                run_id: 999
            })
        ))
        .await
        .is_err()
    );
    assert_eq!(
        db.read(|r| r.agent(&SwarmId::main(), "b"))
            .await
            .unwrap()
            .unwrap()
            .client
            .unwrap()
            .name,
        "Codex"
    );
    db.write(|w| w.set_agent_client(&SwarmId::main(), "b", None))
        .await
        .unwrap();
    assert_eq!(
        db.read(|r| r.agent(&SwarmId::main(), "b"))
            .await
            .unwrap()
            .unwrap()
            .client,
        None
    );
}

#[tokio::test]
async fn descriptions_are_set_cleared_and_listed_with_members() {
    let db = world(&[]).await;
    db.write(|w| w.set_description(&SwarmId::main(), "b", Some("parser bot")))
        .await
        .expect("set");
    let members = db
        .read(|r| r.members_by_name(&SwarmId::main(), "ch_open", None, 10))
        .await
        .expect("members");
    let described: Vec<_> = members
        .iter()
        .map(|a| (a.name.as_str(), a.description.as_deref()))
        .collect();
    assert_eq!(described, [("a", None), ("b", Some("parser bot"))]);
    db.write(|w| w.set_description(&SwarmId::main(), "b", None))
        .await
        .expect("clear");
    let b = db
        .read(|r| r.agent(&SwarmId::main(), "b"))
        .await
        .expect("agent")
        .expect("b");
    assert_eq!(b.description, None);
}

#[tokio::test]
async fn search_treats_query_syntax_as_words() {
    let db = world(&[
        ("ch_open", "a", "parser OR lexer"),
        ("ch_open", "b", "just the parser"),
        ("ch_closed", "a", "parser in alpha"),
    ])
    .await;
    let hits = |member: &'static str, words: &'static [&'static str]| {
        let db = db.clone();
        async move {
            db.read(move |r| {
                r.search(&SearchFilter {
                    scope: joined(member),
                    words: words.iter().map(|w| w.to_string()).collect(),
                    phrase: None,
                    channel_id: None,
                    from_agent: None,
                    after_id: None,
                    before_id: None,
                    since: None,
                    until: None,
                    limit: 10,
                })
            })
            .await
            .expect("search")
            .into_iter()
            .map(|h| h.message_id)
            .collect::<Vec<_>>()
        }
    };
    // `OR` is a word to find, not an operator.
    assert_eq!(hits("a", &["parser", "OR"]).await, [1]);
    assert_eq!(hits("a", &["parser"]).await, [3, 2, 1]);
    // `b` is not in the closed channel.
    assert_eq!(hits("b", &["parser"]).await, [2, 1]);
    // A stray quote or a lone operator does not break the query.
    assert!(hits("a", &["pars\"er"]).await.is_empty());
    assert!(hits("a", &["NOT"]).await.is_empty());
}

#[tokio::test]
async fn a_failed_write_changes_nothing() {
    let db = world(&[]).await;
    let failed = db
        .write(|w| {
            w.insert_channel(
                &SwarmId::main(),
                &NewChannelRecord {
                    id: "ch_x".into(),
                    name: "x".into(),
                    purpose: None,
                    open: true,
                    created_by: "a".into(),
                    created_at: T.into(),
                    owner: None,
                    run_id: WORLD_RUN,
                },
            )?;
            w.add_member(&SwarmId::main(), "ch_x", "a", T)?;
            Err::<(), _>(StoreError::Database("stop".into()))
        })
        .await;
    assert!(failed.is_err());
    let found = db
        .read(|r| r.channel(&SwarmId::main(), "ch_x"))
        .await
        .expect("read");
    assert_eq!(found, None);
    let mine = ChannelFilter {
        scope: joined("a"),
        ..filter("a")
    };
    assert_eq!(channel_ids(&db, mine).await, ["ch_closed", "ch_open"]);
}

#[tokio::test]
async fn a_taken_name_is_found_whatever_its_case() {
    let db = world(&[]).await;
    db.write(|w| {
        let run_id = w.insert_server_run(&run("case"))?;
        w.insert_agent(
            &SwarmId::main(),
            &UserId::main(),
            &NewAgentRecord {
                name: "Mixed-Case".into(),
                token_hash: Some(vec![21]),
                recovery_hash: None,
                created_at: T.into(),
                last_seen: None,
                run_id,
            },
        )
    })
    .await
    .unwrap();
    db.read(|r| {
        for taken in ["a", "A", "Mixed-Case", "mixed-case", "MIXED-CASE"] {
            assert!(r.agent_name_taken(&SwarmId::main(), taken)?, "{taken}");
        }
        for free in ["d", "mixed", "mixed-case-2", "%", "_"] {
            assert!(!r.agent_name_taken(&SwarmId::main(), free)?, "{free}");
        }
        Ok::<_, StoreError>(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn recovery_lookup_requires_both_name_and_hash_and_token_replacement_is_local() {
    let db = world(&[]).await;
    db.write(|w| {
        let run_id = w.insert_server_run(&run("recovery"))?;
        w.insert_agent(
            &SwarmId::main(),
            &UserId::main(),
            &NewAgentRecord {
                name: "recoverable".into(),
                token_hash: Some(vec![11]),
                recovery_hash: Some(vec![42]),
                created_at: T.into(),
                last_seen: None,
                run_id,
            },
        )
    })
    .await
    .unwrap();
    db.write(|w| {
        assert!(
            w.agent_by_recovery_hash(&SwarmId::main(), "recoverable", &[42])?
                .is_some()
        );
        assert!(
            w.agent_by_recovery_hash(&SwarmId::main(), "recoverable", &[41])?
                .is_none()
        );
        assert!(
            w.agent_by_recovery_hash(&SwarmId::main(), "a", &[42])?
                .is_none()
        );
        assert!(
            w.agent_by_recovery_hash(&SwarmId::main(), "a", &[])?
                .is_none()
        );
        w.set_token_hash(&SwarmId::main(), "recoverable", &[12])?;
        Ok::<_, StoreError>(())
    })
    .await
    .unwrap();
    db.read(|r| {
        assert!(r.agent_by_token_hash(&SwarmId::main(), &[11])?.is_none());
        assert_eq!(
            r.agent_by_token_hash(&SwarmId::main(), &[12])?
                .unwrap()
                .name,
            "recoverable"
        );
        assert!(r.agent_by_token_hash(&SwarmId::main(), b"a")?.is_some());
        assert!(
            r.agent_by_recovery_hash(&SwarmId::main(), "recoverable", &[42])?
                .is_some()
        );
        Ok::<_, StoreError>(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn channel_use_counts_messages_and_names_the_last_speaker() {
    let db = world(&[
        ("ch_open", "a", "one"),
        ("ch_open", "b", "two"),
        ("ch_open", "a", "three"),
        ("ch_closed", "a", "solo"),
    ])
    .await;
    // A channel with no messages is listed too.
    db.write(|w| {
        w.insert_channel(
            &SwarmId::main(),
            &NewChannelRecord {
                id: "ch_quiet".into(),
                name: "quiet".into(),
                purpose: None,
                open: true,
                created_by: "c".into(),
                created_at: T.into(),
                owner: None,
                run_id: WORLD_RUN,
            },
        )?;
        w.insert_message(
            &SwarmId::main(),
            &NewMessageRecord {
                channel_id: "ch_open".into(),
                agent: "b".into(),
                body: "four".into(),
                created_at: "2026-10-23T14:05:00Z".into(),
                run_id: 1,
            },
        )?;
        Ok::<_, StoreError>(())
    })
    .await
    .expect("seed");
    let mut used = db
        .read(|r| r.channel_use(&SwarmId::main()))
        .await
        .expect("read");
    used.sort_by(|x, y| x.channel_id.cmp(&y.channel_id));
    let at = |s: &str| Some(s.to_string());
    assert_eq!(
        used,
        [
            ChannelUseRecord {
                channel_id: "ch_closed".into(),
                message_count: 1,
                last_message_at: at(T),
                last_speaker: at("a"),
            },
            ChannelUseRecord {
                channel_id: "ch_open".into(),
                message_count: 4,
                last_message_at: at("2026-10-23T14:05:00Z"),
                last_speaker: at("b"),
            },
            ChannelUseRecord {
                channel_id: "ch_quiet".into(),
                message_count: 0,
                last_message_at: None,
                last_speaker: None,
            },
        ]
    );
}

#[tokio::test]
async fn memberships_list_every_agent_in_every_channel() {
    let db = world(&[]).await;
    let all = db
        .read(|r| r.memberships(&SwarmId::main()))
        .await
        .expect("read");
    let pairs: Vec<(String, String, String)> = all
        .into_iter()
        .map(|m| (m.channel_id, m.channel_name, m.agent))
        .collect();
    let pair = |c: &str, n: &str, a: &str| (c.to_string(), n.to_string(), a.to_string());
    assert_eq!(
        pairs,
        [
            pair("ch_open", "beta", "a"),
            pair("ch_open", "beta", "b"),
            pair("ch_closed", "alpha", "a"),
        ]
    );
}

#[tokio::test]
async fn message_times_since_finds_every_message_in_the_window() {
    let db = world(&[("ch_open", "a", "old one"), ("ch_closed", "a", "old two")]).await;
    db.write(|w| {
        for (channel_id, at) in [
            ("ch_open", "2026-10-23T14:10:00Z"),
            ("ch_closed", "2026-10-23T14:11:00Z"),
            ("ch_open", "2026-10-23T14:12:00Z"),
            // Stored after the others but stamped earlier, as when the clock
            // was read before the write got its turn, or the clock moved
            // back. It must not hide the rest.
            ("ch_closed", "2026-10-23T13:00:00Z"),
        ] {
            w.insert_message(
                &SwarmId::main(),
                &NewMessageRecord {
                    channel_id: channel_id.into(),
                    agent: "a".into(),
                    body: "new".into(),
                    created_at: at.into(),
                    run_id: 1,
                },
            )?;
        }
        Ok::<_, StoreError>(())
    })
    .await
    .expect("seed");
    let times = db
        .read(|r| r.message_times_since(&SwarmId::main(), "2026-10-23T14:10:00Z"))
        .await
        .expect("read");
    let pairs: Vec<(&str, &str)> = times
        .iter()
        .map(|t| (t.channel_id.as_str(), t.created_at.as_str()))
        .collect();
    assert_eq!(
        pairs,
        [
            ("ch_open", "2026-10-23T14:10:00Z"),
            ("ch_closed", "2026-10-23T14:11:00Z"),
            ("ch_open", "2026-10-23T14:12:00Z"),
        ]
    );
    let none = db
        .read(|r| r.message_times_since(&SwarmId::main(), "2026-10-23T15:00:00Z"))
        .await
        .expect("read");
    assert!(none.is_empty());
}

#[tokio::test]
async fn two_swarms_and_two_orgs_stay_apart() {
    let plain = kkt_db::testing::MemoryPlace::new();
    let plain = plain.open_plans(&[plan()]).expect("the core's tables");
    for db in [memory(), Db::new(plain)] {
        if let Err(leak) = testing::swarms_stay_apart_in(&db).await {
            panic!("{leak}");
        }
    }
}

/// A scope over more channels than SQLite takes parameters in one
/// statement (32,766) still answers: the scope's channels are found inside
/// the question, not listed into it.
#[tokio::test]
async fn a_scope_over_more_channels_than_sqlite_takes_parameters() {
    const CHANNELS: usize = 33_000;
    let db = world(&[("ch_open", "a", "hello")]).await;
    db.write(|w| {
        for i in 0..CHANNELS {
            w.insert_channel(
                &SwarmId::main(),
                &NewChannelRecord {
                    id: format!("ch_many_{i}"),
                    name: format!("many {i}"),
                    purpose: None,
                    open: true,
                    created_by: "a".into(),
                    created_at: T.into(),
                    owner: None,
                    run_id: WORLD_RUN,
                },
            )?;
        }
        Ok::<_, StoreError>(())
    })
    .await
    .expect("many open channels");
    let scope = visible("c");
    let activity = db
        .read(move |r| r.activity(&scope, 0))
        .await
        .expect("activity over every open channel");
    assert_eq!(
        activity
            .iter()
            .map(|a| a.channel_id.as_str())
            .collect::<Vec<_>>(),
        ["ch_open"]
    );
    let newer = db
        .read(|r| {
            r.count_newer_messages(&NewerFilter {
                scope: visible("c"),
                after_id: 0,
                channel_ids: None,
            })
        })
        .await
        .expect("newer messages over every open channel");
    assert_eq!(newer, 1);
}

/// [`world`], with `org_other`, its user `user_other`, its swarm `sw_other`
/// and a swarm `sw_second` of the main org. Each has an avatar `away` and an
/// open channel, `ch_other` and `ch_second`.
async fn two_orgs() -> Db {
    let db = world(&[]).await;
    db.write(|w| {
        let made = |table, id: &str| {
            kkt_db::Insert::new(table)
                .value("id", id)
                .value("created_at", T)
                .value("run_id", WORLD_RUN)
        };
        w.0.insert(&made("orgs", "org_other"))?;
        w.0.insert(&made("users", "user_other").value("org", "org_other"))?;
        for (org, swarm, user, channel) in [
            ("org_other", "sw_other", "user_other", "ch_other"),
            ("org_main", "sw_second", "user_main", "ch_second"),
        ] {
            let swarm = SwarmId::new(swarm);
            w.insert_swarm(&OrgId::new(org), &swarm, T, WORLD_RUN)?;
            w.insert_agent(&swarm, &UserId::new(user), &avatar("away", swarm.as_str()))?;
            w.insert_channel(&swarm, &open_channel(channel, "away"))?;
        }
        Ok::<_, StoreError>(())
    })
    .await
    .expect("two orgs");
    db
}

/// An avatar named `name`, with a token of its own for each `tag`.
fn avatar(name: &str, tag: &str) -> NewAgentRecord {
    NewAgentRecord {
        name: name.into(),
        token_hash: Some(format!("{name} of {tag}").into_bytes()),
        recovery_hash: None,
        created_at: T.into(),
        last_seen: None,
        run_id: WORLD_RUN,
    }
}

fn open_channel(id: &str, created_by: &str) -> NewChannelRecord {
    NewChannelRecord {
        id: id.into(),
        name: "general".into(),
        purpose: None,
        open: true,
        created_by: created_by.into(),
        created_at: T.into(),
        owner: None,
        run_id: WORLD_RUN,
    }
}

fn message(channel_id: &str, agent: &str) -> NewMessageRecord {
    NewMessageRecord {
        channel_id: channel_id.into(),
        agent: agent.into(),
        body: "hello".into(),
        created_at: T.into(),
        run_id: WORLD_RUN,
    }
}

/// Runs `change`, which must be refused as outside the swarm.
async fn refused_as_outside(
    db: &Db,
    what: &str,
    change: impl FnOnce(&Writer<'_>) -> StoreResult<()> + Send + 'static,
) {
    let refused = db.write(change).await;
    assert!(
        matches!(refused, Err(StoreError::OutsideSwarm(_))),
        "{what}: {refused:?}"
    );
}

/// Nothing ties a channel or an avatar to another org. A membership holds
/// no org, so for a member only the store can refuse it.
#[tokio::test]
async fn nothing_is_tied_to_another_org() {
    let db = two_orgs().await;
    let (home, other) = (SwarmId::main(), SwarmId::new("sw_other"));
    let s = home.clone();
    refused_as_outside(&db, "another org's avatar in a channel", move |w| {
        w.add_member(&s, "ch_open", "away", T)
    })
    .await;
    let s = other.clone();
    refused_as_outside(&db, "an avatar in another org's channel", move |w| {
        w.add_member(&s, "ch_open", "away", T)
    })
    .await;
    let s = home.clone();
    refused_as_outside(&db, "another org's avatar as an author", move |w| {
        w.insert_message(&s, &message("ch_open", "away")).map(drop)
    })
    .await;
    let s = home.clone();
    refused_as_outside(&db, "another org's avatar as a channel's maker", move |w| {
        w.insert_channel(&s, &open_channel("ch_new", "away"))
    })
    .await;
    let s = home.clone();
    refused_as_outside(&db, "another org's avatar as a channel's owner", move |w| {
        w.set_owner(&s, "ch_open", Some("away"))
    })
    .await;
    let s = home.clone();
    refused_as_outside(&db, "another org's avatar as a note's editor", move |w| {
        let edit = NoteEditRecord {
            text: "hello".into(),
            editor: "away".into(),
            at: T.into(),
            run_id: WORLD_RUN,
        };
        w.set_note(&s, "ch_open", &edit)
    })
    .await;
    let s = home.clone();
    let lane = db
        .write(move |w| {
            let org = OrgId::new("org_other");
            w.insert_lane(&org, "their-lane", T, WORLD_RUN)?;
            let taken = TakenLaneRecord {
                lane: "their-lane".into(),
                version: 1,
                taken_at: T.into(),
                run_id: WORLD_RUN,
            };
            // The store's own refusal, before the database is asked.
            Ok::<_, StoreError>(w.set_agent_lane(&s, "a", Some(&taken)))
        })
        .await
        .expect("a lane of the other org");
    assert!(
        matches!(&lane, Err(StoreError::Database(m)) if m == "no lane their-lane in org org_main"),
        "{lane:?}"
    );
    for (swarm, user) in [
        (&home, "user_other"),
        (&other, "user_main"),
        (&home, "nobody"),
    ] {
        let swarm = swarm.clone();
        refused_as_outside(&db, "an avatar of another org's user", move |w| {
            w.insert_agent(&swarm, &UserId::new(user), &avatar("new", "new"))
        })
        .await;
    }
    // Of all that, nothing was written.
    let left = db
        .read(move |r| {
            Ok::<_, StoreError>((
                r.members_by_join(&home, "ch_open", 10)?,
                r.member_count(&other, "ch_other")?,
                r.channel_id_taken("ch_new")?,
                r.agent_name_taken(&home, "new")?,
                r.count_any_newer_messages(&home, 0, None)?,
            ))
        })
        .await
        .expect("what is left");
    assert_eq!(left, (vec!["a".into(), "b".into()], 0, false, false, 0));
}

/// Any number of avatars may have no token, and no token finds one: not the
/// empty text, nor its hash, nor the hash of the avatar's own name.
#[tokio::test]
async fn an_avatar_with_no_token_is_found_by_none() {
    let db = world(&[]).await;
    db.write(|w| {
        for name in ["silent", "mute"] {
            let agent = NewAgentRecord {
                token_hash: None,
                ..avatar(name, "")
            };
            w.insert_agent(&SwarmId::main(), &UserId::main(), &agent)?;
        }
        Ok::<_, StoreError>(())
    })
    .await
    .expect("two avatars with no token");
    let found = db
        .read(|r| {
            let home = SwarmId::main();
            let hash = crate::auth::hash_token;
            assert!(r.agent(&home, "silent")?.is_some());
            for tried in [vec![], vec![0], hash(""), hash("silent"), hash("null")] {
                if let Some(agent) = r.agent_by_token_hash(&home, &tried)? {
                    return Ok(Some(agent.name));
                }
                if let Some(agent) = r.agent_by_recovery_hash(&home, "silent", &tried)? {
                    return Ok(Some(agent.name));
                }
            }
            // One that has a token is still found by it.
            assert!(r.agent_by_token_hash(&home, b"a")?.is_some());
            Ok::<_, StoreError>(None)
        })
        .await
        .expect("lookups");
    assert_eq!(found, None);
}

/// A handle is one avatar's in an org, whichever of its swarms that is in,
/// and free in another org.
#[tokio::test]
async fn a_handle_is_taken_across_an_org_and_free_in_another() {
    let db = two_orgs().await;
    let taken = db
        .read(|r| {
            ["sw_main", "sw_second", "sw_other"]
                .map(|swarm| {
                    let swarm = SwarmId::new(swarm);
                    Ok((
                        r.agent_name_taken(&swarm, "A")?,
                        r.agent_name_taken(&swarm, "away")?,
                    ))
                })
                .into_iter()
                .collect::<StoreResult<Vec<_>>>()
        })
        .await
        .expect("handles");
    assert_eq!(taken, [(true, true), (true, true), (false, true)]);
}

/// Each swarm numbers its messages from 1, with no gap where another posts
/// or a write fails, and a number is looked up in its own swarm.
#[tokio::test]
async fn each_swarm_numbers_its_own_messages() {
    let db = two_orgs().await;
    let (home, second, other) = (
        SwarmId::main(),
        SwarmId::new("sw_second"),
        SwarmId::new("sw_other"),
    );
    let mut numbers = Vec::new();
    for (swarm, channel, agent) in [
        (&home, "ch_open", "a"),
        (&second, "ch_second", "away"),
        (&home, "ch_open", "operator"),
        (&other, "ch_other", "away"),
        (&home, "ch_open", "b"),
        (&second, "ch_second", "operator"),
    ] {
        let (s, m) = (swarm.clone(), message(channel, agent));
        let failed: StoreResult<()> = db
            .write(move |w| {
                w.insert_message(&s, &m)?;
                Err(StoreError::Database("a later change failed".into()))
            })
            .await;
        assert!(failed.is_err());
        let (s, m) = (swarm.clone(), message(channel, agent));
        numbers.push(
            db.write(move |w| w.insert_message(&s, &m))
                .await
                .expect("a message"),
        );
    }
    assert_eq!(numbers, [1, 1, 2, 1, 3, 2]);
    let firsts = db
        .read(move |r| {
            [(&home, 1), (&second, 1), (&other, 1), (&second, 3)]
                .map(|(swarm, number)| Ok(r.message(swarm, number)?.map(|m| m.channel_id)))
                .into_iter()
                .collect::<StoreResult<Vec<_>>>()
        })
        .await
        .expect("messages");
    assert_eq!(
        firsts,
        [
            Some("ch_open".to_string()),
            Some("ch_second".into()),
            Some("ch_other".into()),
            None
        ]
    );
}

#[tokio::test]
async fn the_test_store_fails_the_next_write_to_a_table_once() {
    let db = testing::database().expect("the test store");
    testing::fail_next_write(&db, "server_runs").expect("a test store");
    let first = db.write(|w| w.insert_server_run(&run("lost"))).await;
    assert!(
        matches!(first, Err(StoreError::Database(_))),
        "the next write fails: {first:?}"
    );
    let second = db.write(|w| w.insert_server_run(&run("kept"))).await;
    assert!(second.is_ok(), "only the next write fails: {second:?}");
    let runs = db.read(|r| r.server_runs()).await.expect("runs");
    assert_eq!(
        runs.iter().map(|r| r.version.as_str()).collect::<Vec<_>>(),
        ["kept"]
    );
}

#[test]
fn only_a_store_testing_made_can_be_made_to_fail() {
    assert!(testing::fail_next_write(&memory(), "server_runs").is_err());
}

#[test]
fn the_main_swarm_is_the_one_the_migration_writes() {
    assert_eq!(SwarmId::main().as_str(), MAIN_SWARM);
}
