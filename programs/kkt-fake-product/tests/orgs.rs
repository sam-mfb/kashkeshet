//! What an org holds and who may change it, through the rules as a
//! product's own pages call them: lanes, announcements, users, the change
//! log, message numbers and search, with two orgs and three swarms.
//!
//! Each test runs twice: over a new database, and over one that kkt 1.1.0
//! made and this version upgraded, so `org_main` starts with a history.

use futures::future::join_all;
use kkt_api_admin::{
    Admin, Atomic, AtomicChange, AtomicOutcome, Initiator, NewAvatar, Orgs, SwarmsRead, Users,
    UsersRead, Via,
};
use kkt_api_agent::{
    Actor, Agent, Agents, Api, Code, Lanes as AgentLanes, Messages, NewChannel, OrgId, Result,
    RuleError, Scope, SearchQuery, SwarmId, UserId, WaitQuery,
};
use kkt_api_operator::{ChangeLog, ChannelChange, LaneSave, OrgAnnouncements, Views};
use kkt_db_sqlite::{Options, SqlitePlace};
use kkt_fake_product::{
    Product, Settings, main, main_org, operator, org_of, other, other_org, second, user_of,
};
use kkt_rules::{Db, Rules};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A folder for one test's database, removed when it passes.
struct Folder(PathBuf);

impl Folder {
    /// Under the workspace's build directory, as CI closes the system's
    /// temporary folder to tests.
    fn new(test: &str) -> Folder {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/tmp")
            .join(format!("kkt-fake-product-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&path).expect("a folder");
        Folder(path)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            std::fs::remove_dir_all(&self.0).expect("clean up");
        }
    }
}

/// The product over a new database, and over an upgraded one.
async fn products(test: &str) -> (Folder, [Product; 2]) {
    let folder = Folder::new(test);
    let path = folder.0.join("upgraded.sqlite");
    let made_by_1_1_0 =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/migrations/v1_1_0.sqlite");
    std::fs::copy(made_by_1_1_0, &path).expect("a copy");
    let place = SqlitePlace::new(&path, Options::DEFAULT);
    let plans = [kkt_rules::plan()];
    let upgrades = place.migrate_plans(&plans).expect("an upgrade");
    assert!(!upgrades.is_empty(), "it was at 1.1.0's version");
    let upgraded = place.open_plans(&plans).expect("the upgraded database");
    let new = kkt_rules::testing::database().expect("an in-memory database");
    (folder, [start(new).await, start(Db::new(upgraded)).await])
}

async fn start(db: Db) -> Product {
    let settings = Settings {
        rules: kkt_rules::Settings {
            registrations_per_minute: 1_000_000,
            sends_per_minute: 1_000_000,
            ..kkt_rules::Settings::DEFAULT
        },
        ..Settings::DEFAULT
    };
    Product::start(
        db,
        Arc::new(kkt_clock_system::SystemClock),
        Arc::new(kkt_entropy_os::OsEntropy),
        settings,
    )
    .await
}

fn via() -> Via {
    Via("test".into())
}

/// The rules in `swarm`.
fn rules(product: &Product, swarm: &SwarmId) -> Rules {
    product.rules.rules.in_swarm(swarm.clone())
}

fn by(swarm: &SwarmId, scope: Scope) -> Actor {
    Actor::Operator(operator(swarm, scope))
}

/// Registers `handle` in `swarm`, owned by the swarm's user.
async fn avatar(product: &Product, swarm: &SwarmId, handle: &str) -> Agent {
    let made = Agents::register_owned(
        &rules(product, swarm),
        user_of(swarm),
        None,
        Some(handle.into()),
        None,
    )
    .await
    .expect("an avatar");
    Agent {
        handle: made.handle,
    }
}

/// Makes a channel of `agent`'s in `swarm`, and returns its ID.
async fn channel(product: &Product, swarm: &SwarmId, agent: &Agent) -> String {
    let new = NewChannel {
        name: "room".into(),
        open: true,
        purpose: None,
        members: Vec::new(),
    };
    rules(product, swarm)
        .create_channel(agent, new)
        .await
        .expect("a channel")
        .id
}

fn lane(text: &str) -> LaneSave {
    LaneSave {
        name: "shared-name".into(),
        description: "what it is for".into(),
        text: text.into(),
    }
}

/// The refusal, which must be one.
fn refusal<T>(result: Result<T>) -> RuleError {
    match result {
        Ok(_) => panic!("it was not refused"),
        Err(refusal) => refusal,
    }
}

/// Fails unless naming another org's `theirs` was refused as `code`, in the
/// same words as naming `nobodys`, which no one has.
fn refused_alike<T>(code: Code, theirs: (&str, Result<T>), nobodys: (&str, Result<T>)) {
    let (named, theirs) = (theirs.0, refusal(theirs.1));
    let (absent, nobodys) = (nobodys.0, refusal(nobodys.1));
    assert_eq!(theirs.code, code, "{named}: {}", theirs.message);
    assert_eq!(nobodys.code, code, "{absent}: {}", nobodys.message);
    assert_eq!(
        theirs.message.replace(named, "<name>"),
        nobodys.message.replace(absent, "<name>")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_user_lookup_can_confirm_a_retried_first_sign_in() {
    let (_folder, products) = products("user-org").await;
    for product in &products {
        let main_rules = rules(product, &main());
        let users: &dyn UsersRead = &main_rules;
        assert_eq!(
            users.user_org(UserId::main()).await.expect("main user"),
            Some(main_org())
        );
        assert_eq!(
            users.user_org(user_of(&other())).await.expect("other user"),
            Some(other_org())
        );

        let user = UserId::new("user_retry");
        assert_eq!(
            users.user_org(user.clone()).await.expect("absent user"),
            None
        );
        users
            .create_user(None, via(), other_org(), user.clone(), None)
            .await
            .expect("first sign-in");
        let duplicate = refusal(
            users
                .create_user(None, via(), other_org(), user.clone(), None)
                .await,
        );
        assert_eq!(duplicate.code, Code::InvalidArgument);
        assert_eq!(duplicate.message, "the user already exists");
        assert_eq!(
            users.user_org(user).await.expect("created user"),
            Some(other_org())
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_swarm_lookup_names_its_org_or_none() {
    let (_folder, products) = products("swarm-org").await;
    for product in &products {
        let main_rules = rules(product, &main());
        let swarms: &dyn SwarmsRead = &main_rules;
        // A swarm in the caller's org, and one in another org.
        assert_eq!(
            swarms.swarm_org(second()).await.expect("same org"),
            Some(main_org())
        );
        assert_eq!(
            swarms.swarm_org(other()).await.expect("other org"),
            Some(other_org())
        );
        // A swarm no one made.
        assert_eq!(
            swarms
                .swarm_org(SwarmId::new("sw_none"))
                .await
                .expect("unknown swarm"),
            None
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_swarm_lookup_can_confirm_a_retried_swarm() {
    let (_folder, products) = products("swarm-org-retry").await;
    for product in &products {
        // The lookup is server-wide: made in another org, the swarm is
        // still named from `sw_main`.
        let main_rules = rules(product, &main());
        let swarms: &dyn SwarmsRead = &main_rules;
        let other_rules = rules(product, &other());
        let swarm = SwarmId::new("sw_retry");
        let admin = || by(&other(), Scope::Org);
        assert_eq!(swarms.swarm_org(swarm.clone()).await.expect("absent"), None);
        Orgs::create_swarm_in(&other_rules, admin(), via(), other_org(), swarm.clone())
            .await
            .expect("first try");
        let duplicate = refusal(
            Orgs::create_swarm_in(&other_rules, admin(), via(), other_org(), swarm.clone()).await,
        );
        assert_eq!(duplicate.code, Code::InvalidArgument);
        assert_eq!(duplicate.message, "the swarm already exists");
        assert_eq!(
            swarms.swarm_org(swarm).await.expect("made swarm"),
            Some(other_org())
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lane_belongs_to_its_org() {
    let (_folder, products) = products("lanes").await;
    for product in &products {
        let first = rules(product, &main());
        let beside = rules(product, &second());
        let far = rules(product, &other());
        first
            .create_lane(by(&main(), Scope::Org), lane("first org's"))
            .await
            .expect("a lane");
        // The same name is free in the other org.
        far.create_lane(by(&other(), Scope::Org), lane("other org's"))
            .await
            .expect("a lane");

        let mut held = Vec::new();
        for (swarm, text) in [
            (main(), "first org's"),
            (second(), "first org's"),
            (other(), "other org's"),
        ] {
            let agent = avatar(product, &swarm, &format!("{}-taker", swarm.as_str())).await;
            let rules = rules(product, &swarm);
            rules
                .take_lane(&agent, Some("shared-name".into()))
                .await
                .expect("the lane");
            let lane = rules.held_lane(&agent).await.expect("a read");
            assert_eq!(lane.expect("a lane").text, text, "{}", swarm.as_str());
            held.push(agent);
        }

        // A change made from one swarm is seen from the org's other at once,
        // and not from the other org.
        first
            .update_lane(by(&main(), Scope::Org), lane("changed"))
            .await
            .expect("a new version");
        let text = async |rules: &Rules, swarm: SwarmId| {
            rules
                .lane(&operator(&swarm, Scope::Org), "shared-name".into())
                .await
                .expect("the lane")
                .current
                .text
        };
        assert_eq!(text(&beside, second()).await, "changed");
        assert_eq!(text(&far, other()).await, "other org's");
        let versions = |history: kkt_api_operator::LaneHistory| history.versions.len();
        let (near, away) = (
            beside
                .lane_history(&operator(&second(), Scope::Org), "shared-name".into())
                .await,
            far.lane_history(&operator(&other(), Scope::Org), "shared-name".into())
                .await,
        );
        assert_eq!(versions(near.expect("a history")), 2);
        assert_eq!(versions(away.expect("a history")), 1);

        // Retired in one org, it can still be taken in the other.
        first
            .retire_lane(by(&main(), Scope::Org), "shared-name".into())
            .await
            .expect("retired");
        for (agent, swarm, takeable) in [(&held[1], second(), false), (&held[2], other(), true)] {
            let rules = rules(product, &swarm);
            rules.take_lane(agent, None).await.expect("dropped");
            let taken = rules.take_lane(agent, Some("shared-name".into())).await;
            assert_eq!(taken.is_ok(), takeable, "{}", swarm.as_str());
            let listed = AgentLanes::takeable_lanes_in(&rules, org_of(&swarm), 100, None)
                .await
                .expect("the lanes");
            let named = listed.items.iter().any(|lane| lane.name == "shared-name");
            assert_eq!(named, takeable, "{}", swarm.as_str());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn announcements_reach_their_own_org_and_user_only() {
    let (_folder, products) = products("announcements").await;
    for product in &products {
        for (swarm, text) in [(main(), "to the first org"), (other(), "to the other org")] {
            OrgAnnouncements::save_org_announcement(
                &rules(product, &swarm),
                by(&swarm, Scope::Org),
                text.into(),
            )
            .await
            .expect("an org announcement");
        }
        for swarm in [main(), second(), other()] {
            let user = user_of(&swarm);
            let text = format!("to {}", user.as_str());
            Users::save_user_announcement(
                &rules(product, &swarm),
                by(&swarm, Scope::Swarm),
                via(),
                user,
                text,
            )
            .await
            .expect("a user's own announcement");
        }
        for (swarm, org) in [
            (main(), "to the first org"),
            (second(), "to the first org"),
            (other(), "to the other org"),
        ] {
            let agent = avatar(product, &swarm, &format!("{}-reader", swarm.as_str())).await;
            let (rules, user) = (rules(product, &swarm), user_of(&swarm));
            // As register gives them, and as reclaim and whoami do.
            for handle in [None, Some(agent.handle.as_str())] {
                let shown = Api::reply_announcements(&rules, handle, &user)
                    .await
                    .expect("announcements");
                assert_eq!(shown.org.expect("the org's").text, org);
                assert_eq!(
                    shown.user.expect("the user's").text,
                    format!("to {}", user.as_str())
                );
            }
        }
        // Another org's user is no one here.
        refused_alike(
            Code::NotFound,
            (
                "user_other",
                Api::reply_announcements(&rules(product, &main()), None, &user_of(&other())).await,
            ),
            (
                "user_none",
                Api::reply_announcements(&rules(product, &main()), None, &UserId::new("user_none"))
                    .await,
            ),
        );
        // Nor is another org's avatar.
        refused_alike(
            Code::NotFound,
            (
                "sw_other-reader",
                Api::reply_announcements(
                    &rules(product, &main()),
                    Some("sw_other-reader"),
                    &UserId::main(),
                )
                .await,
            ),
            (
                "nobody-here",
                Api::reply_announcements(
                    &rules(product, &main()),
                    Some("nobody-here"),
                    &UserId::main(),
                )
                .await,
            ),
        );
    }
}

/// Which of the changes to a swarm, its org and the server `scope` allows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_admin_reaches_its_swarm_its_org_or_the_server() {
    let (_folder, products) = products("scopes").await;
    for product in &products {
        let agent = avatar(product, &second(), "second-owner").await;
        let room = channel(product, &second(), &agent).await;
        let rules = rules(product, &second());
        let mut open = false;
        for scope in [Scope::Swarm, Scope::Org, Scope::Server] {
            let (actor, admin) = (by(&second(), scope), operator(&second(), scope));
            // Every admin changes its own swarm.
            rules
                .change_channel(actor.clone(), room.clone(), ChannelChange::SetOpen(open))
                .await
                .expect("its swarm's channel");
            open = !open;

            let text = format!("saved by {scope:?}");
            let org_level = [
                rules
                    .save_lane(actor.clone(), lane(&text))
                    .await
                    .map(|_| ()),
                rules.lanes(&admin).await.map(|_| ()),
                OrgAnnouncements::save_org_announcement(&rules, actor.clone(), text.clone())
                    .await
                    .map(|_| ()),
                OrgAnnouncements::org_announcement_history(&rules, &admin)
                    .await
                    .map(|_| ()),
                ChangeLog::changes(&rules, &admin, Scope::Org, 10, None)
                    .await
                    .map(|_| ()),
            ];
            let server_level = [
                rules
                    .save_server_announcement(actor.clone(), text.clone())
                    .await
                    .map(|_| ()),
                rules.server_announcement_history(&admin).await.map(|_| ()),
                rules.server_runs(&admin).await.map(|_| ()),
                ChangeLog::changes(&rules, &admin, Scope::Server, 10, None)
                    .await
                    .map(|_| ()),
                Orgs::create_org(&rules, actor.clone(), via(), OrgId::new("org_new")).await,
            ];
            for (level, results) in [(Scope::Org, org_level), (Scope::Server, server_level)] {
                for (i, result) in results.into_iter().enumerate() {
                    if scope >= level {
                        result.unwrap_or_else(|e| panic!("{scope:?}, {level:?} {i}: {e:?}"));
                    } else {
                        assert_eq!(
                            refusal(result).code,
                            Code::Unauthenticated,
                            "{scope:?}, {level:?} {i}"
                        );
                    }
                }
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_operator_acts_only_in_the_swarm_it_was_identified_for() {
    let (_folder, products) = products("bound").await;
    for product in &products {
        let agent = avatar(product, &second(), "second-member").await;
        let room = channel(product, &second(), &agent).await;
        // An org admin who names the org's other swarm is identified for it,
        // and acts there.
        rules(product, &second())
            .change_channel(
                by(&second(), Scope::Org),
                room.clone(),
                ChannelChange::SetOpen(false),
            )
            .await
            .expect("a change in the swarm it was identified for");

        // One identified for another swarm does not, however far it reaches.
        for from in [main(), other()] {
            let (actor, admin) = (by(&from, Scope::Server), operator(&from, Scope::Server));
            let there = rules(product, &second());
            let results = [
                there
                    .change_channel(actor.clone(), room.clone(), ChannelChange::Hide)
                    .await,
                there.hide_agent(actor.clone(), agent.handle.clone()).await,
                there.save_lane(actor.clone(), lane("x")).await.map(|_| ()),
                OrgAnnouncements::save_org_announcement(&there, actor.clone(), "x".into())
                    .await
                    .map(|_| ()),
                Admin::admin_agent(&there, &admin, agent.handle.clone())
                    .await
                    .map(|_| ()),
                Views::subscribe(&there, &admin).await.map(|_| ()),
                ChangeLog::changes(&there, &admin, Scope::Server, 10, None)
                    .await
                    .map(|_| ()),
            ];
            for result in results {
                assert_eq!(refusal(result).code, Code::NotFound);
            }
        }
        let view = Admin::admin_agent(
            &rules(product, &second()),
            &operator(&second(), Scope::Swarm),
            agent.handle.clone(),
        )
        .await;
        assert!(view.is_ok(), "the avatar is as it was");
    }
}

/// What only a product does, aimed at another org by one of `org_main`'s
/// admins, is refused as if the org, user or avatar were not there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_products_changes_cannot_name_another_org() {
    let (_folder, products) = products("product").await;
    for product in &products {
        avatar(product, &other(), "other-avatar").await;
        avatar(product, &second(), "second-avatar").await;
        let here = rules(product, &main());
        let admin = || by(&main(), Scope::Org);
        let newest = async || {
            let server = operator(&main(), Scope::Server);
            ChangeLog::changes(&here, &server, Scope::Server, 5, None)
                .await
                .expect("the log")
                .items
        };
        let before = newest().await;

        let swarm = async |org: OrgId| {
            Orgs::create_swarm_in(&here, admin(), via(), org, SwarmId::new("sw_new")).await
        };
        refused_alike(
            Code::NotFound,
            ("org_other", swarm(other_org()).await),
            ("org_none", swarm(OrgId::new("org_none")).await),
        );
        let user = async |org: OrgId| {
            Users::create_user(
                &here,
                Some(admin()),
                via(),
                org,
                UserId::new("user_new"),
                None,
            )
            .await
        };
        refused_alike(
            Code::NotFound,
            ("org_other", user(other_org()).await),
            ("org_none", user(OrgId::new("org_none")).await),
        );
        let announce = async |user: UserId| {
            Users::save_user_announcement(&here, admin(), via(), user, "hello".into()).await
        };
        refused_alike(
            Code::NotFound,
            ("user_other", announce(user_of(&other())).await),
            ("user_none", announce(UserId::new("user_none")).await),
        );
        let register = async |owner: UserId| {
            Agents::register_owned(&here, owner, None, Some("new-avatar".into()), None).await
        };
        refused_alike(
            Code::NotFound,
            ("user_other", register(user_of(&other())).await),
            ("user_none", register(UserId::new("user_none")).await),
        );

        let apply = async |change: AtomicChange| {
            Atomic::apply(
                product.rules.atomic.as_ref(),
                Initiator::Operator(operator(&main(), Scope::Org)),
                via(),
                change,
                Box::new(|_, _| panic!("a refused change runs no product write")),
            )
            .await
        };
        let create = |owner: UserId, parent: Option<&str>| {
            AtomicChange::CreateAvatar(NewAvatar {
                owner,
                parent: parent.map(str::to_string),
                proposed: Some("new-avatar".into()),
                lane: None,
                description: None,
            })
        };
        let deactivate = |handle: &str| AtomicChange::Deactivate {
            handle: handle.into(),
            words: "Access has ended.".into(),
        };
        refused_alike(
            Code::NotFound,
            ("user_other", apply(create(user_of(&other()), None)).await),
            (
                "user_none",
                apply(create(UserId::new("user_none"), None)).await,
            ),
        );
        for foreign in ["other-avatar", "second-avatar"] {
            refused_alike(
                Code::NotFound,
                (foreign, apply(create(UserId::main(), Some(foreign))).await),
                (
                    "nobody-here",
                    apply(create(UserId::main(), Some("nobody-here"))).await,
                ),
            );
            refused_alike(
                Code::NotFound,
                (foreign, apply(deactivate(foreign)).await),
                ("nobody-here", apply(deactivate("nobody-here")).await),
            );
        }
        assert_eq!(newest().await, before, "a refused change left something");

        // The product itself makes an avatar in the other org with no word
        // of it here: the handle stays free.
        let made = Atomic::apply(
            product.rules.atomic.as_ref(),
            Initiator::Server { swarm: other() },
            via(),
            create(user_of(&other()), None),
            Box::new(|_, _| Ok(())),
        )
        .await;
        assert!(matches!(made, Ok(AtomicOutcome::Avatar(_))));
        avatar(product, &main(), "new-avatar").await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_change_log_shows_a_swarm_an_org_or_the_server() {
    let (_folder, products) = products("log").await;
    for product in &products {
        for swarm in [main(), second(), other()] {
            avatar(product, &swarm, &format!("{}-logged", swarm.as_str())).await;
            rules(product, &swarm)
                .save_lane(by(&swarm, Scope::Org), lane(swarm.as_str()))
                .await
                .expect("a lane");
        }
        for swarm in [main(), second(), other()] {
            let rules = rules(product, &swarm);
            let mut seen = Vec::new();
            for level in [Scope::Swarm, Scope::Org, Scope::Server] {
                // One row a page, so each cursor is used, while the other
                // org adds rows.
                let mut rows = Vec::new();
                let mut cursor = None;
                loop {
                    let by = operator(&swarm, level);
                    let page = ChangeLog::changes(&rules, &by, level, 1, cursor)
                        .await
                        .expect("a page");
                    rows.extend(page.items);
                    cursor = page.next_cursor;
                    if cursor.is_none() {
                        break;
                    }
                    if level != Scope::Server && org_of(&swarm) == main_org() && rows.len() < 4 {
                        let n = seen.len() * 10 + rows.len();
                        let name = format!("late-{}-{n}", swarm.as_str());
                        avatar(product, &other(), &name).await;
                    }
                }
                let whole = ChangeLog::changes(&rules, &operator(&swarm, level), level, 100, None)
                    .await
                    .expect("the log")
                    .items;
                assert_eq!(rows, whole, "{} {level:?}", swarm.as_str());
                seen.push(rows);
            }
            assert!(
                seen[0].iter().all(|r| r.swarm.as_ref() == Some(&swarm)),
                "{:?}",
                seen[0]
            );
            let org = org_of(&swarm);
            assert!(seen[1].iter().all(|r| r.org.as_ref() == Some(&org)));
            let subjects = |rows: &[kkt_api_operator::ChangeRecord]| -> BTreeSet<String> {
                rows.iter().map(|r| r.subject.clone()).collect()
            };
            let (near, whole, all) = (subjects(&seen[0]), subjects(&seen[1]), subjects(&seen[2]));
            assert!(near.contains(&format!("{}-logged", swarm.as_str())));
            assert!(whole.contains("shared-name"), "the org's lane");
            for s in [main(), second(), other()] {
                let logged = format!("{}-logged", s.as_str());
                assert_eq!(whole.contains(&logged), org_of(&s) == org, "{logged}");
                assert_eq!(near.contains(&logged), s == swarm, "{logged}");
                assert!(all.contains(&logged), "{logged}");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_swarm_numbers_its_messages_while_the_others_send() {
    const EACH: usize = 40;
    let (_folder, products) = products("numbers").await;
    for product in &products {
        let mut rooms = Vec::new();
        for swarm in [main(), second(), other()] {
            let agent = avatar(product, &swarm, &format!("{}-sender", swarm.as_str())).await;
            let room = channel(product, &swarm, &agent).await;
            rooms.push((swarm, agent, room));
        }
        // All three at once.
        let sends = rooms.iter().flat_map(|(swarm, agent, room)| {
            let rules = rules(product, swarm);
            (0..EACH).map(move |i| {
                let (rules, body) = (rules.clone(), format!("{} {i}", swarm.as_str()));
                async move {
                    let sent = rules.send(agent, room.clone(), body.clone()).await;
                    (swarm, sent.expect("a message").id, body)
                }
            })
        });
        let sent = join_all(sends).await;
        for (swarm, agent, room) in &rooms {
            let rules = rules(product, swarm);
            let mut own: Vec<(i64, &String)> = sent
                .iter()
                .filter(|(s, _, _)| *s == swarm)
                .map(|(_, id, body)| (*id, body))
                .collect();
            own.sort_unstable();
            let first = own[0].0;
            if *swarm != main() {
                assert_eq!(first, 1, "{}", swarm.as_str());
            }
            for (i, (id, body)) in own.iter().enumerate() {
                assert_eq!(*id, first + i as i64, "no gap in {}", swarm.as_str());
                let message = Messages::get_message(&rules, agent, *id)
                    .await
                    .expect("its own message");
                assert_eq!((&message.body, &message.channel_id), (*body, room));
            }
            let last = own[EACH - 1].0;
            refused_alike(
                Code::NotFound,
                (
                    &(last + 1).to_string(),
                    Messages::get_message(&rules, agent, last + 1).await,
                ),
                (
                    "1000000",
                    Messages::get_message(&rules, agent, 1_000_000).await,
                ),
            );

            // Unread counts and waits go by the swarm's own numbers.
            let unread = Messages::activity(&rules, agent, last - 3)
                .await
                .expect("activity");
            assert_eq!(unread.iter().map(|row| row.new_messages).sum::<i64>(), 3);
            let waited = rules
                .wait_for_messages(
                    agent,
                    WaitQuery {
                        after_id: last - 3,
                        channel_ids: None,
                        timeout: Some(std::time::Duration::ZERO),
                        limit: 2,
                    },
                )
                .await
                .expect("messages");
            let ids: Vec<i64> = waited.messages.iter().map(|m| m.id).collect();
            assert_eq!((ids, waited.more_waiting), (vec![last - 2, last - 1], 1));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_same_handles_register_in_two_orgs_at_once() {
    const EACH: usize = 20;
    let (_folder, products) = products("registrations").await;
    for product in &products {
        let made = join_all((0..EACH).flat_map(|i| {
            [main(), other()]
                .map(|swarm| async move { avatar(product, &swarm, &format!("twin-{i}")).await })
        }))
        .await;
        assert_eq!(made.len(), 2 * EACH);
        for swarm in [main(), other()] {
            let agents = Admin::admin_list_agents(
                &rules(product, &swarm),
                &operator(&swarm, Scope::Swarm),
                Some("twin-".into()),
                None,
                100,
                None,
            )
            .await
            .expect("the avatars");
            assert_eq!(agents.items.len(), EACH, "{}", swarm.as_str());
        }
        // Of two in one org, only one gets a handle.
        let racing = join_all([main(), second()].map(|swarm| async move {
            Agents::register_owned(
                &rules(product, &swarm),
                user_of(&swarm),
                None,
                Some("only-one".into()),
                None,
            )
            .await
        }))
        .await;
        let (won, lost): (Vec<_>, Vec<_>) = racing.into_iter().partition(Result::is_ok);
        assert_eq!((won.len(), lost.len()), (1, 1));
        for result in lost {
            assert_eq!(refusal(result).code, Code::HandleTaken);
        }
    }
}

/// A search finds the same, in the same order and on the same pages, however
/// many of another org's messages hold its words.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_search_finds_the_same_beside_ten_thousand_messages_of_another_org() {
    const CROWD: usize = 10_000;
    let (_folder, products) = products("search").await;
    for product in &products {
        let agent = avatar(product, &main(), "searcher").await;
        let room = channel(product, &main(), &agent).await;
        let here = rules(product, &main());
        for i in 0..25 {
            here.send(&agent, room.clone(), format!("needle {i} haystack"))
                .await
                .expect("a message");
        }
        let searches = async || {
            let mut found = Vec::new();
            for (query, before_id) in [
                (Some("needle"), None),
                (Some("needle haystack"), None),
                (Some("needle"), Some(20)),
                (Some("crowd"), None),
            ] {
                let query = SearchQuery {
                    query: query.map(Into::into),
                    phrase: None,
                    channel_id: None,
                    from_agent: None,
                    after_id: None,
                    before_id,
                    since: None,
                    until: None,
                    limit: 10,
                };
                let hits = Messages::search(&here, &agent, query).await.expect("hits");
                found.push(serde_json::to_string(&hits).expect("JSON"));
            }
            found
        };
        let alone = searches().await;
        assert!(alone[0].contains("needle"), "{}", alone[0]);
        assert_eq!(alone[3], "[]");

        let crowd = avatar(product, &other(), "crowd-sender").await;
        let far_room = channel(product, &other(), &crowd).await;
        let far = rules(product, &other());
        for i in 0..CROWD {
            far.send(
                &crowd,
                far_room.clone(),
                format!("needle crowd {i} haystack"),
            )
            .await
            .expect("a message");
        }
        assert_eq!(searches().await, alone);
    }
}
