//! Each rule acts in the swarm and org it is asked in, wherever that is.
//!
//! The main org holds the main swarm and `sw_second`; `org_other` holds
//! `sw_other`. An avatar named `twin` is in the main swarm and another in
//! `sw_other`, so a rule that looked in the main swarm by mistake would
//! find the wrong avatar, and not merely none.

use crate::events::Notice;
use crate::*;
use futures::{FutureExt, poll};
use kkt_api_admin::{AtomicChange, AtomicOutcome, Initiator, NewAvatar, Orgs, Users, Via};
use kkt_api_operator::{ChangeLog, LaneSave, OrgAnnouncements};
use kkt_clock::testing::FixedClock;
use kkt_clock::{Span, Time};
use kkt_entropy::testing::SeqEntropy;
use std::future::Future;
use std::num::NonZeroU32;
use std::time::Duration;

const TWIN: &str = "twin";

struct TwoOrgs {
    product: ProductRules,
    db: Db,
    clock: Arc<FixedClock>,
}

fn second() -> SwarmId {
    SwarmId::new("sw_second")
}

fn other() -> SwarmId {
    SwarmId::new("sw_other")
}

fn nowhere() -> SwarmId {
    SwarmId::new("sw_none")
}

fn other_org() -> OrgId {
    OrgId::new("org_other")
}

/// The user who owns the avatars of `swarm`.
fn user_of(swarm: &SwarmId) -> UserId {
    match swarm.as_str() {
        "sw_second" => UserId::new("user_second"),
        "sw_other" => UserId::new("user_other"),
        _ => UserId::main(),
    }
}

fn via() -> Via {
    Via("test".into())
}

/// An operator of `swarm`, bound to it, who reaches as far as `scope`.
fn operator(swarm: &SwarmId, scope: Scope) -> Operator {
    Operator::new(
        Permissions::of(
            &[Permission::Read, Permission::Change],
            scope,
            user_of(swarm),
            Some(swarm.clone()),
        ),
        Audit::WebPage,
    )
}

fn by(swarm: &SwarmId, scope: Scope) -> Actor {
    Actor::Operator(operator(swarm, scope))
}

fn twin() -> Agent {
    Agent {
        handle: TWIN.into(),
    }
}

fn refusal<T>(result: Result<T>) -> (Code, String) {
    match result {
        Ok(_) => panic!("it was not refused"),
        Err(refused) => (refused.code, refused.message),
    }
}

fn no_such(what: &str) -> (Code, String) {
    (Code::NotFound, format!("no such {what}"))
}

#[expect(
    clippy::disallowed_methods,
    reason = "bounds test coordination while the rules use a fixed clock"
)]
async fn promptly<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(3), future)
        .await
        .expect("it did not finish promptly")
}

impl TwoOrgs {
    async fn new() -> TwoOrgs {
        let db = crate::testing::database().unwrap();
        let clock = Arc::new(FixedClock::new(
            Time::from_parts(2026, 1, 1, 0, 0, 0).unwrap(),
        ));
        let product = start_for_product(
            NewServerRun {
                version: "test".into(),
                git_commit: "test".into(),
                settings: "test".into(),
                instructions_sha256: "test".into(),
            },
            Startup {
                db: db.clone(),
                swarm: SwarmId::main(),
                shutdown: kkt_shutdown::Shutdown::new(),
                clock: clock.clone(),
                entropy: Arc::new(SeqEntropy::new(1)),
                settings: Settings {
                    sends_per_minute: 1,
                    ..Settings::DEFAULT
                },
                wording: Arc::new(DefaultWording),
            },
            ChangeLogRetention {
                days: NonZeroU32::new(90).unwrap(),
            },
        )
        .await
        .unwrap();
        let rules = &product.rules;
        let server = || by(&SwarmId::main(), Scope::Server);
        rules
            .create_org(server(), via(), other_org())
            .await
            .unwrap();
        for (org, swarm) in [(OrgId::main(), second()), (other_org(), other())] {
            rules
                .create_user(Some(server()), via(), org, user_of(&swarm), Some(swarm))
                .await
                .unwrap();
        }
        let made = TwoOrgs { product, db, clock };
        for (swarm, handle) in [
            (SwarmId::main(), TWIN),
            (second(), "second-avatar"),
            (other(), TWIN),
        ] {
            made.rules(&swarm)
                .register_owned(user_of(&swarm), None, Some(handle.into()), None)
                .await
                .unwrap();
        }
        made
    }

    fn rules(&self, swarm: &SwarmId) -> Rules {
        self.product.rules.in_swarm(swarm.clone())
    }

    async fn apply(&self, by: Initiator, change: AtomicChange) -> Result<AtomicOutcome> {
        self.product
            .atomic
            .apply(by, via(), change, Box::new(|_, _| Ok(())))
            .await
    }

    async fn room(&self, swarm: &SwarmId) -> String {
        let new = NewChannel {
            name: "room".into(),
            open: true,
            purpose: None,
            members: Vec::new(),
        };
        let made = self.rules(swarm).create_channel(&twin(), new).await;
        made.unwrap().id
    }
}

/// A wait of `twin` in the swarm of `rules`, open by the time it is
/// returned.
async fn open_wait(
    rules: &Rules,
) -> std::pin::Pin<Box<dyn Future<Output = Result<WaitResult>> + Send>> {
    let waiting = rules.clone();
    let mut wait = Box::pin(async move {
        let query = WaitQuery {
            after_id: 0,
            channel_ids: None,
            timeout: None,
            limit: 10,
        };
        waiting.wait_for_messages(&twin(), query).await
    });
    promptly(async {
        let now = rules.inner.deps.clock.now();
        while !rules.inner.waiting.has_wait(&rules.swarm, TWIN, now) {
            assert!(poll!(&mut wait).is_pending());
            tokio::task::yield_now().await;
        }
    })
    .await;
    wait
}

#[tokio::test]
async fn an_orgs_announcement_history_is_its_own() {
    let w = TwoOrgs::new().await;
    for (swarm, text) in [(second(), "to the main org"), (other(), "to the other org")] {
        w.rules(&swarm)
            .save_org_announcement(by(&swarm, Scope::Org), text.into())
            .await
            .unwrap();
    }
    for (swarm, text) in [
        (SwarmId::main(), "to the main org"),
        (second(), "to the main org"),
        (other(), "to the other org"),
    ] {
        let history = w
            .rules(&swarm)
            .org_announcement_history(&operator(&swarm, Scope::Org))
            .await
            .unwrap();
        let texts: Vec<_> = history.iter().map(|a| a.text.as_str()).collect();
        assert_eq!(texts, [text], "{}", swarm.as_str());
    }
}

#[tokio::test]
async fn making_a_swarm_or_a_user_needs_a_reach_of_the_org() {
    let w = TwoOrgs::new().await;
    for (scope, allowed) in [(Scope::Swarm, false), (Scope::Org, true)] {
        let rules = w.rules(&other());
        let swarm = rules
            .create_swarm_in(
                by(&other(), scope),
                via(),
                other_org(),
                SwarmId::new("sw_new"),
            )
            .await;
        let user = rules
            .create_user(
                Some(by(&other(), scope)),
                via(),
                other_org(),
                UserId::new("user_new"),
                None,
            )
            .await;
        for made in [swarm, user] {
            if allowed {
                made.unwrap();
            } else {
                assert_eq!(refusal(made).0, Code::Unauthenticated);
            }
        }
    }
}

#[tokio::test]
async fn an_operator_who_reaches_the_server_acts_for_any_org_that_exists() {
    let w = TwoOrgs::new().await;
    let rules = w.rules(&SwarmId::main());
    let server = || by(&SwarmId::main(), Scope::Server);
    let none = || OrgId::new("org_none");
    let swarm = rules
        .create_swarm_in(server(), via(), none(), SwarmId::new("sw_new"))
        .await;
    assert_eq!(refusal(swarm), no_such("org"));
    for by in [Some(server()), None] {
        let user = rules
            .create_user(by, via(), none(), UserId::new("user_new"), None)
            .await;
        assert_eq!(refusal(user), no_such("org"));
    }

    // It need not be bound to a swarm of the user's org.
    let theirs = user_of(&other());
    let saved = rules
        .save_user_announcement(server(), via(), theirs.clone(), "hello".into())
        .await
        .unwrap();
    assert_eq!(saved.user, theirs);
}

#[tokio::test]
async fn an_avatar_of_another_swarm_of_the_org_gets_no_announcements_here() {
    let w = TwoOrgs::new().await;
    let user = user_of(&second());
    w.rules(&second())
        .save_user_announcement(
            by(&second(), Scope::Swarm),
            via(),
            user.clone(),
            "to the second user".into(),
        )
        .await
        .unwrap();
    let there = w.rules(&second());
    let shown = Api::reply_announcements(&there, Some("second-avatar"), &user)
        .await
        .unwrap();
    assert_eq!(shown.user.unwrap().text, "to the second user");
    let here = w.rules(&SwarmId::main());
    let asked = async |handle: &str| {
        let answer = Api::reply_announcements(&here, Some(handle), &UserId::main()).await;
        let (code, message) = refusal(answer);
        (code, message.replace(handle, "<handle>"))
    };
    let theirs = asked("second-avatar").await;
    assert_eq!(theirs.0, Code::NotFound);
    assert_eq!(theirs, asked("nobody-here").await);
}

#[tokio::test]
async fn an_atomic_change_acts_and_is_heard_in_its_own_swarm() {
    let w = TwoOrgs::new().await;
    let (here, there) = (w.rules(&SwarmId::main()), w.rules(&other()));
    let mut heard_here = here.subscribe();
    let mut heard_there = there.subscribe();
    // The initiator is `sw_other`'s twin, whose owner the main one's is not.
    let child = AtomicChange::CreateAvatar(NewAvatar {
        owner: user_of(&other()),
        proposed: Some("child".into()),
        parent: Some(TWIN.into()),
        lane: None,
        description: None,
    });
    let by_twin = Initiator::Avatar {
        swarm: other(),
        agent: twin(),
    };
    w.apply(by_twin, child).await.unwrap();
    let notice = promptly(heard_there.next()).await;
    assert!(
        matches!(&notice, Some(Notice::Agent(new)) if new.handle == "child"),
        "{notice:?}"
    );
    assert!(heard_here.next().now_or_never().is_none());

    let mut wait_here = open_wait(&here).await;
    let wait_there = open_wait(&there).await;
    let words = "Access has ended.".to_string();
    let handle = TWIN.to_string();
    w.apply(
        Initiator::Server { swarm: other() },
        AtomicChange::Deactivate { handle, words },
    )
    .await
    .unwrap();
    let ended = promptly(wait_there).await;
    assert_eq!(refusal(ended).0, Code::Unauthenticated);
    assert!(poll!(&mut wait_here).is_pending());
}

#[tokio::test]
async fn lanes_listed_with_no_org_named_are_the_swarms_own() {
    let w = TwoOrgs::new().await;
    for (swarm, name) in [(SwarmId::main(), "main-lane"), (other(), "other-lane")] {
        let lane = LaneSave {
            name: name.into(),
            description: "d".into(),
            text: "t".into(),
        };
        w.rules(&swarm)
            .save_lane(by(&swarm, Scope::Org), lane)
            .await
            .unwrap();
    }
    for (swarm, name) in [
        (SwarmId::main(), "main-lane"),
        (second(), "main-lane"),
        (other(), "other-lane"),
    ] {
        let page = w.rules(&swarm).takeable_lanes_page(10, None).await.unwrap();
        let direct = DirectAccess::new(w.db.clone(), swarm.clone(), w.clock.clone());
        let current = direct
            .current_lanes(&operator(&swarm, Scope::Org))
            .await
            .unwrap();
        for lanes in [page.items, current] {
            let names: Vec<_> = lanes.iter().map(|l| l.name.as_str()).collect();
            assert_eq!(names, [name], "{}", swarm.as_str());
        }
    }
}

#[tokio::test]
async fn one_swarms_sends_do_not_use_up_anothers() {
    let w = TwoOrgs::new().await;
    for swarm in [SwarmId::main(), other()] {
        let room = w.room(&swarm).await;
        let rules = w.rules(&swarm);
        let me = twin();
        let send = || rules.send(&me, room.clone(), "hello".into());
        // One a minute is allowed, to each twin.
        send().await.unwrap();
        assert_eq!(refusal(send().await).0, Code::RateLimited);
    }
}

#[tokio::test]
async fn only_a_wait_in_its_own_swarm_keeps_an_avatar_from_being_stale() {
    let db = crate::testing::database().unwrap();
    let clock = Arc::new(FixedClock::new(
        Time::from_parts(2026, 1, 1, 0, 0, 0).unwrap(),
    ));
    let root = start(
        NewServerRun {
            version: "test".into(),
            git_commit: "test".into(),
            settings: "test".into(),
            instructions_sha256: "test".into(),
        },
        Startup {
            db,
            swarm: SwarmId::main(),
            shutdown: kkt_shutdown::Shutdown::new(),
            clock: clock.clone(),
            entropy: Arc::new(SeqEntropy::new(1)),
            settings: Settings::DEFAULT,
            wording: Arc::new(DefaultWording),
        },
        ChangeLogRetention {
            days: NonZeroU32::new(90).unwrap(),
        },
    )
    .await
    .unwrap();
    let server = by(&SwarmId::main(), Scope::Server);
    root.create_org(server.clone(), via(), other_org())
        .await
        .unwrap();
    root.create_user(
        Some(server),
        via(),
        other_org(),
        user_of(&other()),
        Some(other()),
    )
    .await
    .unwrap();
    for swarm in [SwarmId::main(), other()] {
        root.in_swarm(swarm.clone())
            .register_owned(user_of(&swarm), None, Some(TWIN.into()), None)
            .await
            .unwrap();
    }
    clock.advance(Span::seconds(7200));
    let there = root.in_swarm(other());
    let _wait = open_wait(&there).await;
    let hour = Duration::from_secs(3600);
    for (swarm, waits) in [(SwarmId::main(), false), (other(), true)] {
        let rules = root.in_swarm(swarm.clone());
        let stale = rules
            .stale_agents(&operator(&swarm, Scope::Swarm), hour)
            .await
            .unwrap();
        assert_eq!(stale.is_empty(), waits, "{}", swarm.as_str());
        let outcome = rules
            .hide_stale_agents(by(&swarm, Scope::Swarm), hour, vec![TWIN.into()])
            .await
            .unwrap();
        assert_eq!(outcome.hidden.is_empty(), waits, "{}", swarm.as_str());
    }
}

#[tokio::test]
async fn product_rules_refuse_hiding_avatars_and_issuing_recovery_codes() {
    let w = TwoOrgs::new().await;
    w.clock.advance(Span::seconds(7200));
    let swarm = SwarmId::main();
    let rules = w.rules(&swarm);
    let hour = Duration::from_secs(3600);
    let full = Operator::new(
        Permissions::of(
            &[
                Permission::Read,
                Permission::Change,
                Permission::IssueRecoveryCodes,
            ],
            Scope::Server,
            user_of(&swarm),
            Some(swarm.clone()),
        ),
        Audit::WebPage,
    );
    let before = rules
        .changes(&full, Scope::Server, 50, None)
        .await
        .unwrap()
        .items;

    assert_eq!(
        refusal(
            rules
                .hide_agent(Actor::Operator(full.clone()), TWIN.into())
                .await
        )
        .0,
        Code::InvalidArgument
    );
    assert_eq!(
        refusal(
            rules
                .hide_stale_agents(Actor::Operator(full.clone()), hour, vec![TWIN.into()])
                .await
        )
        .0,
        Code::InvalidArgument
    );
    assert_eq!(
        refusal(rules.new_recovery_code(&full, TWIN.into()).await).0,
        Code::InvalidArgument
    );

    // Swarm-binding and permission checks still run first.
    let foreign = Operator::new(
        Permissions::of(
            &[Permission::Change, Permission::IssueRecoveryCodes],
            Scope::Server,
            user_of(&other()),
            Some(other()),
        ),
        Audit::WebPage,
    );
    assert_eq!(
        refusal(
            rules
                .hide_agent(Actor::Operator(foreign.clone()), TWIN.into())
                .await
        ),
        no_such("swarm")
    );
    assert_eq!(
        refusal(
            rules
                .hide_stale_agents(Actor::Operator(foreign.clone()), hour, vec![TWIN.into()])
                .await
        ),
        no_such("swarm")
    );
    assert_eq!(
        refusal(rules.new_recovery_code(&foreign, TWIN.into()).await),
        no_such("swarm")
    );

    let after = rules
        .changes(&full, Scope::Server, 50, None)
        .await
        .unwrap()
        .items;
    assert_eq!(after, before, "refused operations record no change");
    let stale = rules.stale_agents(&full, hour).await.unwrap();
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0].info.handle, TWIN);
}

#[tokio::test]
async fn a_swarm_that_does_not_exist_is_not_found() {
    let w = TwoOrgs::new().await;
    let rules = w.rules(&nowhere());
    let admin = operator(&nowhere(), Scope::Server);
    let history = rules.org_announcement_history(&admin).await;
    assert_eq!(refusal(history), no_such("swarm"));
    let saved = rules
        .save_org_announcement(Actor::Operator(admin.clone()), "hello".into())
        .await;
    assert_eq!(refusal(saved), no_such("swarm"));
    let log = rules.changes(&admin, Scope::Org, 10, None).await;
    assert_eq!(refusal(log), no_such("swarm"));
    let new = AtomicChange::CreateAvatar(NewAvatar {
        owner: UserId::main(),
        proposed: None,
        parent: None,
        lane: None,
        description: None,
    });
    let made = w.apply(Initiator::Server { swarm: nowhere() }, new).await;
    assert_eq!(refusal(made), no_such("swarm"));
}
