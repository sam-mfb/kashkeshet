use super::*;
use futures::poll;
use kkt_api_admin::{Ending, Orgs, Users};
use kkt_api_operator::{ChangeLog, Notices, Views};
use kkt_clock::testing::FixedClock;
use kkt_db::testing::FastPlace;
use kkt_db::{Column, Condition, Insert, Migration, Plan, Select, Step, Table, Update, col};
use kkt_entropy::testing::SeqEntropy;
use std::future::Future;
use std::num::NonZeroU32;
use std::time::Duration;
use tokio::task::JoinHandle;

mod contract;

fn via(label: &str) -> Via {
    Via(label.into())
}

fn avatar(owner: UserId, proposed: &str, parent: Option<&Agent>) -> AtomicChange {
    AtomicChange::CreateAvatar(NewAvatar {
        owner,
        proposed: Some(proposed.into()),
        parent: parent.map(|agent| agent.handle.clone()),
        lane: None,
        description: None,
    })
}

fn server(swarm: SwarmId) -> Initiator {
    Initiator::Server { swarm }
}

fn operator(swarm: Option<SwarmId>, user: UserId, permissions: &[Permission]) -> Operator {
    Operator::new(
        Permissions::of(permissions, Scope::Server, user, swarm),
        Audit::WebPage,
    )
}

fn admin() -> Operator {
    operator(
        Some(SwarmId::main()),
        UserId::main(),
        &[Permission::Read, Permission::Change],
    )
}

fn refused_callback() -> ProductWrite {
    Box::new(|_, _| panic!("a refused core change must not run the product write"))
}

fn started_at() -> Time {
    Time::from_parts(2026, 1, 1, 0, 0, 0).unwrap()
}

async fn product() -> ProductRules {
    let fixture = Plan {
        name: "atomic_test",
        migrations: vec![Migration::Ordinary(vec![Step::AddTable(Table::new(
            "product_grants",
            vec![Column::text("handle"), Column::int("places")],
            vec!["handle"],
        ))])],
    };
    let backend = FastPlace::new()
        .unwrap()
        .open_plans(&[plan(), fixture])
        .unwrap();
    start_for_product(
        NewServerRun {
            version: "test".into(),
            git_commit: "test".into(),
            settings: "test".into(),
            instructions_sha256: "test".into(),
        },
        Startup {
            db: Db::new(backend),
            swarm: SwarmId::main(),
            shutdown: kkt_shutdown::Shutdown::new(),
            clock: Arc::new(FixedClock::new(started_at())),
            entropy: Arc::new(SeqEntropy::new(1)),
            settings: Settings::DEFAULT,
            wording: Arc::new(DefaultWording),
        },
        ChangeLogRetention {
            days: NonZeroU32::new(90).unwrap(),
        },
    )
    .await
    .unwrap()
}

async fn make_avatar(product: &ProductRules, swarm: SwarmId, owner: UserId, handle: &str) -> Agent {
    match product
        .atomic
        .apply(
            server(swarm),
            via("create"),
            avatar(owner, handle, None),
            Box::new(|_, _| Ok(())),
        )
        .await
        .unwrap()
    {
        AtomicOutcome::Avatar(agent) => agent,
        _ => panic!("expected an avatar"),
    }
}

async fn make_swarm(product: &ProductRules, swarm: SwarmId) -> Rules {
    product
        .rules
        .create_swarm_in(
            Actor::Operator(admin()),
            via("swarm"),
            OrgId::main(),
            swarm.clone(),
        )
        .await
        .unwrap();
    product.rules.in_swarm(swarm)
}

async fn begin_wait(rules: &Rules, agent: &Agent) -> JoinHandle<Result<WaitResult>> {
    let task = tokio::spawn({
        let rules = rules.clone();
        let agent = agent.clone();
        async move {
            rules
                .wait_for_messages(
                    &agent,
                    WaitQuery {
                        after_id: 0,
                        channel_ids: None,
                        timeout: None,
                        limit: 10,
                    },
                )
                .await
        }
    });
    promptly(async {
        while !rules.inner.waiting.has_wait(
            &rules.swarm,
            &agent.handle,
            rules.inner.deps.clock.now(),
        ) {
            assert!(!task.is_finished());
            tokio::task::yield_now().await;
        }
    })
    .await;
    task
}

async fn ended(task: JoinHandle<Result<WaitResult>>) {
    let result = promptly(task).await.unwrap();
    assert_eq!(result.unwrap_err().code, Code::Unauthenticated);
}

async fn feed(rules: &Rules, user: UserId) -> Box<dyn Notices> {
    let operator = operator(Some(rules.swarm.clone()), user, &[Permission::Read]);
    Views::subscribe(rules, &operator).await.unwrap()
}

async fn feed_ended(feed: &mut dyn Notices) {
    let notice = promptly(feed.next()).await;
    assert!(notice.is_none());
}

#[expect(
    clippy::disallowed_methods,
    reason = "bounds test coordination while the rules use a fixed clock"
)]
async fn promptly<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(3), future)
        .await
        .expect("the test task did not finish promptly")
}

fn deactivate(handle: &str) -> AtomicChange {
    AtomicChange::Deactivate {
        handle: handle.into(),
        words: "Access has ended.".into(),
    }
}

#[tokio::test]
async fn product_write_commits_with_the_avatar_and_the_notice() {
    let product = product().await;
    let rules = &product.rules;
    let mut notices = rules.subscribe();
    let by = server(SwarmId::main());
    let error = RuleError::invalid("the product refused the grant");
    let refused = product
        .atomic
        .apply(
            by.clone(),
            via("grant"),
            avatar(UserId::main(), "new-avatar", None),
            Box::new({
                let error = error.clone();
                move |conn, outcome| {
                    let AtomicOutcome::Avatar(agent) = outcome else {
                        panic!("expected the new avatar")
                    };
                    conn.insert(
                        &Insert::new("product_grants")
                            .value("handle", agent.handle.as_str())
                            .value("places", 1_i64),
                    )
                    .unwrap();
                    Err(error)
                }
            }),
        )
        .await;
    assert_eq!(refused.err().unwrap(), error);
    assert!(poll!(Box::pin(notices.next())).is_pending());
    assert!(
        rules
            .unbound_db()
            .read(|store| {
                assert!(
                    store
                        .0
                        .select(&Select::columns("product_grants", &["handle"]))?
                        .is_empty()
                );
                store.agent(&SwarmId::main(), "new-avatar")
            })
            .await
            .unwrap()
            .is_none()
    );

    let outcome = product
        .atomic
        .apply(
            by,
            via("grant"),
            AtomicChange::CreateAvatar(NewAvatar {
                owner: UserId::main(),
                parent: None,
                proposed: Some("new-avatar".into()),
                lane: None,
                description: Some("A pending avatar".into()),
            }),
            Box::new(|conn, outcome| {
                let AtomicOutcome::Avatar(agent) = outcome else {
                    panic!("expected the new avatar")
                };
                let row = conn
                    .first(
                        &Select::columns("agents_v2", &["token_hash", "recovery_hash"])
                            .filter(Condition::Eq(col("name"), agent.handle.as_str().into())),
                    )
                    .unwrap()
                    .unwrap();
                assert_eq!(row.get::<Option<Vec<u8>>>(0).unwrap(), None);
                assert_eq!(row.get::<Option<Vec<u8>>>(1).unwrap(), None);
                conn.insert(
                    &Insert::new("product_grants")
                        .value("handle", agent.handle.as_str())
                        .value("places", 1_i64),
                )
                .unwrap();
                Ok(())
            }),
        )
        .await
        .unwrap();
    assert!(matches!(outcome, AtomicOutcome::Avatar(Agent { handle }) if handle == "new-avatar"));
    let notice = promptly(notices.next()).await;
    assert!(
        matches!(notice, Some(crate::events::Notice::Agent(agent)) if agent.handle == "new-avatar")
    );
    let page = rules
        .changes(&admin(), Scope::Swarm, 10, None)
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].surface, "server:grant");
    assert_eq!(page.items[0].user, None);
}

#[tokio::test]
async fn a_mismatched_channel_in_the_product_transaction_rolls_back_the_avatar() {
    let product = product().await;
    let rules = &product.rules;
    let org = OrgId::new("org_other");
    rules
        .create_org(Actor::Operator(admin()), via("orgs"), org.clone())
        .await
        .unwrap();
    let run_id = rules.run_id();
    let mut notices = rules.subscribe();
    let refused = product
        .atomic
        .apply(
            server(SwarmId::main()),
            via("grant"),
            avatar(UserId::main(), "new-avatar", None),
            Box::new(move |conn, _| {
                conn.insert(
                    &Insert::new("channels_v2")
                        .value("id", "ch_wrong_org")
                        .value("org", org.as_str())
                        .value("swarm", SwarmId::main().as_str())
                        .value("name", "Wrong org")
                        .value("is_open", true)
                        .value("created_at", "2026-01-01T00:00:00Z")
                        .value("run_id", run_id),
                )
                .map_err(StoreError::from)?;
                Ok(())
            }),
        )
        .await;
    assert_eq!(refused.err().unwrap().code, Code::Internal);
    assert!(poll!(Box::pin(notices.next())).is_pending());
    let page = rules
        .changes(&admin(), Scope::Swarm, 10, None)
        .await
        .unwrap();
    assert!(page.items.is_empty());
    make_avatar(&product, SwarmId::main(), UserId::main(), "new-avatar").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn product_writes_for_the_last_place_commit_once() {
    let product = product().await;
    let parent = make_avatar(&product, SwarmId::main(), UserId::main(), "the-parent").await;
    let db = product.rules.unbound_db();
    let handle = parent.handle.clone();
    db.write(move |store| {
        store.0.insert(
            &Insert::new("product_grants")
                .value("handle", handle.as_str())
                .value("places", 1_i64),
        )?;
        Ok::<_, StoreError>(())
    })
    .await
    .unwrap();
    let start = Arc::new(tokio::sync::Barrier::new(2));
    let child = |handle: &'static str| {
        let atomic = product.atomic.clone();
        let parent = parent.clone();
        let start = start.clone();
        tokio::spawn(async move {
            start.wait().await;
            atomic
                .apply(
                    Initiator::Avatar {
                        swarm: SwarmId::main(),
                        agent: parent.clone(),
                    },
                    via("grant"),
                    avatar(UserId::main(), handle, Some(&parent)),
                    Box::new(|conn, _| {
                        let grant = Condition::Eq(col("handle"), "the-parent".into())
                            .and(Condition::Eq(col("places"), 1_i64.into()));
                        let spent = conn
                            .update(&Update::new("product_grants", grant).set("places", 0_i64))
                            .unwrap();
                        if spent == 0 {
                            return Err(RuleError::invalid("no grant places left"));
                        }
                        Ok(())
                    }),
                )
                .await
        })
    };
    let (a, b) = tokio::join!(child("first-child"), child("second-child"));
    let a = a.unwrap();
    let b = b.unwrap();
    assert_ne!(a.is_ok(), b.is_ok());
    let refusal = a.err().or_else(|| b.err()).unwrap();
    assert_eq!(refusal.message, "no grant places left");
    let state = db
        .read(|store| {
            let places = store
                .0
                .first(&Select::columns("product_grants", &["places"]))?
                .unwrap()
                .get::<i64>(0)?;
            let avatars = store.active_agent_count(&SwarmId::main())?;
            Ok::<_, StoreError>((places, avatars))
        })
        .await
        .unwrap();
    assert_eq!(state, (0, 2));
}

#[tokio::test]
async fn an_initiator_is_tied_to_its_swarm_and_an_avatar_to_its_own_child() {
    let product = product().await;
    let main = SwarmId::main();
    let other_swarm = SwarmId::new("sw_other");
    let other = make_swarm(&product, other_swarm.clone()).await;
    let main_owner = UserId::main();
    let peer = UserId::new("user_peer");
    product
        .rules
        .create_user(None, via("sign_in"), OrgId::main(), peer.clone(), None)
        .await
        .unwrap();
    let theirs = make_avatar(&product, other_swarm, main_owner.clone(), "other-agent").await;
    let mine = make_avatar(&product, main.clone(), main_owner.clone(), "main-agent").await;
    let by = Initiator::Operator(admin());
    for change in [
        deactivate(&theirs.handle),
        avatar(main_owner.clone(), "alien-child", Some(&theirs)),
    ] {
        let result = product
            .atomic
            .apply(by.clone(), via("page"), change, refused_callback())
            .await;
        assert_eq!(result.err().unwrap().code, Code::NotFound);
    }
    assert!(
        other
            .agent_view(
                &operator(
                    Some(other.swarm.clone()),
                    main_owner.clone(),
                    &[Permission::Read]
                ),
                theirs.handle.clone()
            )
            .await
            .is_ok()
    );
    let unbound = Initiator::Operator(operator(None, main_owner.clone(), &[Permission::Change]));
    let read_only = Initiator::Operator(operator(
        Some(main.clone()),
        main_owner.clone(),
        &[Permission::Read],
    ));
    for (by, code) in [
        (unbound, Code::NotFound),
        (read_only, Code::Unauthenticated),
    ] {
        let result = product
            .atomic
            .apply(
                by,
                via("page"),
                deactivate(&mine.handle),
                refused_callback(),
            )
            .await;
        assert_eq!(result.err().unwrap().code, code);
    }

    let by_avatar = Initiator::Avatar {
        swarm: main,
        agent: mine.clone(),
    };
    for change in [
        avatar(peer.clone(), "wrong-owner", Some(&mine)),
        avatar(main_owner.clone(), "no-parent", None),
    ] {
        let result = product
            .atomic
            .apply(by_avatar.clone(), via("child"), change, refused_callback())
            .await;
        assert_eq!(result.err().unwrap().code, Code::InvalidArgument);
    }
    let refused = product
        .atomic
        .apply(
            by_avatar.clone(),
            via("child"),
            deactivate(&mine.handle),
            refused_callback(),
        )
        .await;
    assert_eq!(refused.err().unwrap().code, Code::OperatorOnly);
    let refused = product
        .atomic
        .apply(
            by,
            via("child"),
            avatar(peer, "wrong-owner", Some(&mine)),
            refused_callback(),
        )
        .await;
    assert_eq!(refused.err().unwrap().code, Code::InvalidArgument);

    product
        .atomic
        .apply(
            by_avatar,
            via("child"),
            avatar(main_owner.clone(), "my-child", Some(&mine)),
            Box::new(|_, _| Ok(())),
        )
        .await
        .unwrap();
    let changes = product
        .rules
        .changes(&admin(), Scope::Swarm, 10, None)
        .await
        .unwrap()
        .items;
    assert_eq!(changes[0].avatar.as_deref(), Some(mine.handle.as_str()));
    assert_eq!(changes[0].user, Some(main_owner));
    assert_eq!(changes[0].surface, "product:child");
}

#[tokio::test]
async fn deactivation_rolls_back_cleanly_and_a_commit_ends_the_wait() {
    let product = product().await;
    let rules = &product.rules;
    let registered = rules
        .register_owned(UserId::main(), None, Some("channel-owner".into()), None)
        .await
        .unwrap();
    let agent = Agent {
        handle: registered.handle.clone(),
    };
    let member = rules
        .create_channel(
            &agent,
            NewChannel {
                name: "Joined".into(),
                open: true,
                purpose: None,
                members: Vec::new(),
            },
        )
        .await
        .unwrap();
    let left = rules
        .create_channel(
            &agent,
            NewChannel {
                name: "Left".into(),
                open: true,
                purpose: None,
                members: Vec::new(),
            },
        )
        .await
        .unwrap();
    rules.leave_channel(&agent, left.id.clone()).await.unwrap();
    let task = begin_wait(rules, &agent).await;
    let mut notices = rules.subscribe();
    let by = Initiator::Operator(admin());
    let refused = product
        .atomic
        .apply(
            by.clone(),
            via("deactivate"),
            deactivate(&agent.handle),
            Box::new(|_, _| Err(RuleError::invalid("product refused"))),
        )
        .await;
    assert_eq!(refused.err().unwrap().message, "product refused");
    assert!(poll!(Box::pin(notices.next())).is_pending());
    assert!(rules.inner.waiting.has_wait(
        &rules.swarm,
        &agent.handle,
        rules.inner.deps.clock.now()
    ));
    assert!(rules.authenticate(Some(&registered.token)).await.is_ok());
    let unchanged = rules
        .admin_channel(&admin(), member.id.clone())
        .await
        .unwrap();
    assert_eq!(unchanged.info.owner.as_deref(), Some(agent.handle.as_str()));

    let result = product
        .atomic
        .apply(
            by,
            via("deactivate"),
            deactivate(&agent.handle),
            Box::new(|_, _| Ok(())),
        )
        .await
        .unwrap();
    assert!(matches!(result, AtomicOutcome::Deactivated));
    ended(task).await;
    for id in [member.id.clone(), left.id.clone()] {
        let channel = rules.admin_channel(&admin(), id).await.unwrap();
        assert_eq!(channel.info.owner, None);
        assert_eq!(channel.info.member_count, 0);
    }
    let mut bodies = Vec::new();
    for _ in 0..2 {
        let event = promptly(notices.next()).await;
        let Some(crate::events::Notice::Message(message)) = event else {
            panic!("expected a channel notice")
        };
        bodies.push((message.channel_id, message.body));
    }
    assert!(
        bodies
            .iter()
            .any(|(id, body)| id == &member.id && body.contains("Access has ended."))
    );
    assert!(
        bodies
            .iter()
            .all(|(_, body)| body.contains("The channel no longer has an owner."))
    );
    assert_eq!(
        rules
            .authenticate(Some(&registered.token))
            .await
            .unwrap_err()
            .code,
        Code::Unauthenticated
    );
    assert_eq!(
        rules
            .reclaim(agent.handle, registered.recovery_code)
            .await
            .unwrap_err()
            .code,
        Code::Unauthenticated
    );
}

#[tokio::test]
async fn endings_cover_only_the_named_avatars_and_users_in_their_swarms() {
    let product = product().await;
    let rules = &product.rules;
    let main = SwarmId::main();
    let other = SwarmId::new("sw_other");
    let other_rules = make_swarm(&product, other.clone()).await;
    let first = UserId::main();
    let peer = UserId::new("user_peer");
    let unrelated = UserId::new("user_unrelated");
    for user in [peer.clone(), unrelated.clone()] {
        rules
            .create_user(None, via("sign_in"), OrgId::main(), user, None)
            .await
            .unwrap();
    }
    let first_avatar = make_avatar(&product, main.clone(), first.clone(), "first-avatar").await;
    let second_avatar = make_avatar(&product, main.clone(), first.clone(), "second-avatar").await;
    let peer_avatar = make_avatar(&product, main.clone(), peer.clone(), "peer-avatar").await;
    let elsewhere = make_avatar(&product, other.clone(), first.clone(), "elsewhere-avatar").await;
    let single_wait = begin_wait(rules, &first_avatar).await;
    let first_wait = begin_wait(rules, &second_avatar).await;
    let peer_wait = begin_wait(rules, &peer_avatar).await;
    let elsewhere_wait = begin_wait(&other_rules, &elsewhere).await;
    let mut first_feed = feed(rules, first.clone()).await;
    let mut peer_feed = feed(rules, peer.clone()).await;
    let mut unrelated_feed = feed(rules, unrelated).await;
    let mut elsewhere_feed = feed(&other_rules, first.clone()).await;

    let first_ending = Ending::User {
        swarm: main.clone(),
        user: first.clone(),
    };
    let refused = product
        .endings
        .end(
            via("group"),
            vec![
                first_ending.clone(),
                Ending::Avatar {
                    swarm: SwarmId::new("sw_missing"),
                    handle: "missing".into(),
                },
            ],
        )
        .await;
    assert_eq!(refused.unwrap_err().code, Code::NotFound);
    assert!(poll!(first_feed.next()).is_pending());
    assert!(rules.inner.waiting.has_wait(
        &main,
        &second_avatar.handle,
        rules.inner.deps.clock.now()
    ));

    product
        .endings
        .end(
            via("grant"),
            vec![Ending::Avatar {
                swarm: main.clone(),
                handle: first_avatar.handle.clone(),
            }],
        )
        .await
        .unwrap();
    ended(single_wait).await;
    assert!(poll!(first_feed.next()).is_pending());
    assert!(rules.inner.waiting.has_wait(
        &main,
        &second_avatar.handle,
        rules.inner.deps.clock.now()
    ));

    make_avatar(&product, main.clone(), first.clone(), "queued-notice").await;
    product
        .endings
        .end(
            via("group"),
            vec![
                first_ending,
                Ending::User {
                    swarm: main,
                    user: peer,
                },
                Ending::Avatar {
                    swarm: other.clone(),
                    handle: "missing".into(),
                },
            ],
        )
        .await
        .unwrap();
    ended(first_wait).await;
    ended(peer_wait).await;
    feed_ended(first_feed.as_mut()).await;
    feed_ended(peer_feed.as_mut()).await;
    assert!(promptly(unrelated_feed.next()).await.is_some());
    assert!(poll!(elsewhere_feed.next()).is_pending());
    assert!(other_rules.inner.waiting.has_wait(
        &other,
        &elsewhere.handle,
        other_rules.inner.deps.clock.now()
    ));
    product
        .endings
        .end(
            via("test"),
            vec![Ending::User {
                swarm: other,
                user: first,
            }],
        )
        .await
        .unwrap();
    ended(elsewhere_wait).await;
    feed_ended(elsewhere_feed.as_mut()).await;
}
