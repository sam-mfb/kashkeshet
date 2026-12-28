use super::*;
use crate::store::NewChange;
use crate::{
    ChangeLogRetention, Db, DefaultWording, Deps, DirectAccess, LaneImport, NewServerRun, Revoked,
    Settings, Startup, StoreError,
};
use kkt_api_admin::{Orgs, Users, Via};
use kkt_api_agent::{Actor, Api, Audit, OrgId, Permissions, SwarmId, UserId};
use kkt_api_operator::{LaneSave, OrgAnnouncements};
use kkt_clock::{Time, testing::FixedClock};
use kkt_db::{
    Backend, BackendExt, Column, Condition, Count, Insert, Select, Set, Step, Table, col,
};
use kkt_entropy::testing::SeqEntropy;
use std::num::NonZeroU32;
use std::sync::{Arc, LazyLock};

mod coverage;

fn now() -> Time {
    Time::from_text("2026-12-16T12:00:00Z").unwrap()
}

fn retention() -> ChangeLogRetention {
    ChangeLogRetention {
        days: NonZeroU32::new(1).unwrap(),
    }
}

fn rules(db: Db, retention: Option<ChangeLogRetention>) -> Rules {
    let deps = Deps {
        db,
        swarm: SwarmId::main(),
        shutdown: kkt_shutdown::Shutdown::new(),
        clock: Arc::new(FixedClock::new(now())),
        entropy: Arc::new(SeqEntropy::new(1)),
        run_id: 3,
        settings: Settings::DEFAULT,
        wording: Arc::new(DefaultWording),
    };
    match retention {
        Some(retention) => Rules::build(deps, Some(retention), false),
        None => Rules::new(deps),
    }
}

fn operator(scope: Scope, permission: Permission) -> Operator {
    Operator::new(
        Permissions::of(&[permission], scope, UserId::main(), Some(SwarmId::main())),
        Audit::WebPage,
    )
}

async fn database() -> Arc<dyn Backend> {
    // These cases exercise the queries and writes without running a table
    // replacement. The full migration tests exercise the shipped schema.
    let table = |name, columns, key| Step::AddTable(Table::new(name, columns, key));
    let backend = kkt_db::testing::MemoryPlace::new()
        .open(&[Set {
            name: "log_fixture",
            migrations: vec![vec![
                table(
                    "orgs",
                    vec![
                        Column::text("id"),
                        Column::text("created_at"),
                        Column::int("run_id"),
                    ],
                    vec!["id"],
                ),
                table(
                    "users",
                    vec![
                        Column::text("id"),
                        Column::text("org").references("orgs", "id"),
                        Column::text("created_at"),
                        Column::int("run_id"),
                    ],
                    vec!["id"],
                ),
                table(
                    "user_announcements",
                    vec![
                        Column::text("user").references("users", "id"),
                        Column::int("version"),
                        Column::text("text"),
                        Column::text("saved_at"),
                        Column::int("run_id"),
                    ],
                    vec!["user", "version"],
                ),
                table(
                    "swarms",
                    vec![Column::text("id"), Column::text("org")],
                    vec!["id"],
                ),
                table(
                    "agents_v2",
                    vec![Column::key("id"), Column::text("name")],
                    vec!["id"],
                ),
                table(
                    "org_announcements",
                    vec![
                        Column::text("org"),
                        Column::int("version"),
                        Column::text("text"),
                        Column::text("saved_at"),
                        Column::int("run_id"),
                    ],
                    vec!["org", "version"],
                ),
                table(
                    "change_log",
                    vec![
                        Column::key("id"),
                        Column::text("at"),
                        Column::int("run_id"),
                        Column::text("user").nullable(),
                        Column::text("org").nullable(),
                        Column::text("swarm").nullable(),
                        Column::int("agent_id")
                            .nullable()
                            .references("agents_v2", "id"),
                        Column::text("surface"),
                        Column::text("kind"),
                        Column::text("subject"),
                    ],
                    vec!["id"],
                ),
            ]],
        }])
        .unwrap();
    BackendExt::write(&*backend, |c| {
        for (swarm, org) in [
            ("sw_main", "org_main"),
            ("sw_two", "org_main"),
            ("sw_outside", "org_outside"),
        ] {
            c.insert(&Insert::new("swarms").value("id", swarm).value("org", org))?;
        }
        c.insert(&Insert::new("agents_v2").value("name", "amber-falcon"))?;
        Ok::<_, kkt_db::DbError>(())
    })
    .await
    .unwrap();
    backend
}

fn change<'a>(
    at: Time,
    org: &'a OrgId,
    swarm: Option<&'a SwarmId>,
    subject: &'a str,
) -> NewChange<'a> {
    static OWNER: LazyLock<UserId> = LazyLock::new(UserId::main);
    NewChange {
        at,
        run_id: Some(3),
        user: Some(&OWNER),
        avatar_id: Some(1),
        org: Some(org),
        swarm,
        surface: "mcp",
        kind: "set_note",
        subject,
    }
}

#[tokio::test]
async fn pages_count_only_their_scope_and_keep_equal_times_in_order() {
    let db = Db::new(database().await);
    let rules = rules(db.clone(), Some(retention()));
    let org = OrgId::main();
    db.write(move |writer| {
        for (org, swarm, subject) in [
            (org.clone(), SwarmId::main(), "first"),
            (
                OrgId::new("org_outside"),
                SwarmId::new("sw_outside"),
                "outside",
            ),
            (org, SwarmId::new("sw_two"), "second"),
        ] {
            writer.record_change(change(now(), &org, Some(&swarm), subject), None)?;
        }
        Ok::<_, StoreError>(())
    })
    .await
    .unwrap();

    let admin = operator(Scope::Org, Permission::Change);
    let page = rules.changes(&admin, Scope::Org, 1, None).await.unwrap();
    assert_eq!(page.items[0].subject, "second");
    assert_eq!(page.items[0].avatar.as_deref(), Some("amber-falcon"));
    assert_eq!(page.next_cursor.as_deref(), Some("2026-12-16T12:00:00Z.2"));
    db.write(|writer| {
        writer.record_change(
            change(
                now(),
                &OrgId::new("org_outside"),
                Some(&SwarmId::new("sw_outside")),
                "another outside change",
            ),
            None,
        )
    })
    .await
    .unwrap();
    let next = rules
        .changes(&admin, Scope::Org, 1, page.next_cursor)
        .await
        .unwrap();
    assert_eq!(next.items[0].subject, "first");
    assert!(next.next_cursor.is_none());
    assert_eq!(
        rules
            .changes(&admin, Scope::Swarm, 10, None)
            .await
            .unwrap()
            .items
            .len(),
        1
    );
    assert_eq!(
        rules
            .changes(&admin, Scope::Server, 10, None)
            .await
            .unwrap_err()
            .code,
        Code::Unauthenticated
    );
    let server = operator(Scope::Server, Permission::Change);
    assert_eq!(
        rules
            .changes(&server, Scope::Server, 10, None)
            .await
            .unwrap()
            .items
            .len(),
        4
    );
    let reader = operator(Scope::Org, Permission::Read);
    assert_eq!(
        rules
            .changes(&reader, Scope::Org, 10, None)
            .await
            .unwrap_err()
            .code,
        Code::Unauthenticated
    );
}

async fn count(backend: &dyn Backend) -> i64 {
    BackendExt::read(backend, |c| {
        c.count(&Count {
            table: "change_log",
            filter: Condition::True,
        })
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn retention_hides_expired_rows_and_removes_only_one_batch_per_change() {
    let backend = database().await;
    let db = Db::new(backend.clone());
    let rules = rules(db.clone(), Some(retention()));
    let old = Time::from_text("2026-12-15T11:59:59Z").unwrap();
    let kept = Time::from_text("2026-12-15T12:00:01Z").unwrap();
    db.write(move |writer| {
        for _ in 0..250 {
            writer.record_change(
                change(old, &OrgId::main(), Some(&SwarmId::main()), "expired"),
                None,
            )?;
        }
        writer.record_change(
            change(kept, &OrgId::main(), Some(&SwarmId::main()), "kept"),
            None,
        )
    })
    .await
    .unwrap();
    assert_eq!(count(&*backend).await, 251);
    let admin = operator(Scope::Swarm, Permission::Change);
    let page = rules.changes(&admin, Scope::Swarm, 10, None).await.unwrap();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].subject, "kept");

    let broken = db
        .write(|writer| {
            writer.record_change(
                change(now(), &OrgId::main(), Some(&SwarmId::main()), "rolled back"),
                Some(retention()),
            )?;
            Err::<(), _>(StoreError::Database("rollback for test".into()))
        })
        .await;
    assert!(broken.is_err());
    assert_eq!(count(&*backend).await, 251);
    for left in [152, 53, 4] {
        db.write(|writer| {
            writer.record_change(
                change(now(), &OrgId::main(), Some(&SwarmId::main()), "added"),
                Some(retention()),
            )
        })
        .await
        .unwrap();
        assert_eq!(count(&*backend).await, left);
    }
    let page = rules.changes(&admin, Scope::Swarm, 10, None).await.unwrap();
    assert_eq!(page.items.last().unwrap().subject, "kept");
}

#[tokio::test]
async fn rules_without_retention_write_the_log_without_pruning_or_reading_it() {
    let backend = database().await;
    let db = Db::new(backend.clone());
    db.write(|writer| {
        let old = Time::from_text("2025-12-16T12:00:00Z").unwrap();
        writer.record_change(change(old, &OrgId::main(), None, "older row"), None)
    })
    .await
    .unwrap();
    let rules = rules(db, None);
    let admin = operator(Scope::Org, Permission::Change);
    rules
        .save_org_announcement(Actor::Operator(admin.clone()), "news".into())
        .await
        .unwrap();
    assert_eq!(count(&*backend).await, 2);
    assert_eq!(
        rules
            .changes(&admin, Scope::Org, 10, None)
            .await
            .unwrap_err()
            .code,
        Code::Internal
    );
}

#[tokio::test]
async fn an_org_announcement_commits_with_its_log_row_and_can_be_cleared() {
    let rules = rules(Db::new(database().await), Some(retention()));
    let admin = Operator::new(
        Permissions::of(
            &[Permission::Change, Permission::Read],
            Scope::Org,
            UserId::main(),
            Some(SwarmId::main()),
        ),
        Audit::AdminEndpoint {
            key_name: Some("admin".into()),
        },
    );
    let too_long = "a".repeat(rules.settings().max_server_announcement_chars + 1);
    let err = rules
        .save_org_announcement(Actor::Operator(admin.clone()), too_long)
        .await
        .unwrap_err();
    assert_eq!(err.code, Code::InvalidArgument);
    assert!(err.message.contains("org announcement"));

    for (version, text) in [(1, "news"), (2, "")] {
        let saved = rules
            .save_org_announcement(Actor::Operator(admin.clone()), text.into())
            .await
            .unwrap();
        assert_eq!(saved.version, version);
        assert_eq!(saved.text, text);
    }
    let history = rules.org_announcement_history(&admin).await.unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].text, "");
    assert_eq!(
        rules
            .unbound_db()
            .read(|s| s.current_org_announcement(&OrgId::main()))
            .await
            .unwrap(),
        Some(history[0].clone()),
    );
    let page = rules.changes(&admin, Scope::Org, 10, None).await.unwrap();
    assert_eq!(page.items.len(), 2);
    for row in page.items {
        assert_eq!(row.user, Some(UserId::main()));
        assert_eq!(row.org, Some(OrgId::main()));
        assert!(row.swarm.is_none());
        assert_eq!(row.surface, "mcp-admin:admin");
        assert_eq!(row.kind, "save_org_announcement");
        assert_eq!(row.subject, "org_main");
    }
}

#[tokio::test]
async fn creating_an_org_requires_server_scope_and_records_its_actor() {
    let db = Db::new(database().await);
    let rules = rules(db.clone(), Some(retention()));
    let org = OrgId::new("org_new");
    let limited = operator(Scope::Org, Permission::Change);
    assert_eq!(
        rules
            .create_org(
                Actor::Operator(limited),
                Via("create_org".into()),
                org.clone()
            )
            .await
            .unwrap_err()
            .code,
        Code::Unauthenticated,
    );
    let server = operator(Scope::Server, Permission::Change);
    rules
        .create_org(
            Actor::Operator(server.clone()),
            Via("create_org".into()),
            org.clone(),
        )
        .await
        .unwrap();
    let page = rules
        .changes(&server, Scope::Server, 10, None)
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
    let row = &page.items[0];
    assert_eq!(row.org, Some(org.clone()));
    assert_eq!(row.user, Some(UserId::main()));
    assert_eq!(row.surface, "product:create_org");
    assert!(row.swarm.is_none());
    assert!(db.read(move |s| s.org_exists(&org)).await.unwrap());
}

#[tokio::test]
async fn user_announcement_can_be_saved_by_self_or_an_admin_in_scope() {
    let db = Db::new(database().await);
    let rules = rules(db.clone(), Some(retention()));
    let own = UserId::main();
    let peer = UserId::new("peer");
    let outside = UserId::new("outside");
    let users = [
        (OrgId::main(), own.clone()),
        (OrgId::main(), peer.clone()),
        (OrgId::new("org_outside"), outside.clone()),
    ];
    db.write(move |w| {
        let at = now().to_text();
        for (org, user) in users {
            w.insert_org(&org, &at, 3)?;
            assert!(w.insert_user(&org, &user, &at, 3)?);
        }
        Ok::<_, StoreError>(())
    })
    .await
    .unwrap();

    let swarm = operator(Scope::Swarm, Permission::Change);
    let saved = rules
        .save_user_announcement(
            Actor::Operator(swarm.clone()),
            Via("user_page".into()),
            own.clone(),
            "my own".into(),
        )
        .await
        .unwrap();
    assert_eq!(saved.version, 1);
    assert_eq!(
        rules
            .save_user_announcement(
                Actor::Operator(swarm),
                Via("user_page".into()),
                peer.clone(),
                "peer".into()
            )
            .await
            .unwrap_err()
            .code,
        Code::Unauthenticated
    );

    let org = operator(Scope::Org, Permission::Change);
    let saved = rules
        .save_user_announcement(
            Actor::Operator(org.clone()),
            Via("admin_tool".into()),
            peer.clone(),
            "accepted".into(),
        )
        .await
        .unwrap();
    assert_eq!(saved.user, peer);
    assert_eq!(
        rules
            .save_user_announcement(
                Actor::Operator(org.clone()),
                Via("admin_tool".into()),
                outside,
                "refused".into()
            )
            .await
            .unwrap_err()
            .code,
        Code::NotFound
    );
    let page = rules.changes(&org, Scope::Org, 10, None).await.unwrap();
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.items[0].user, Some(own));
    assert_eq!(page.items[0].subject, peer.as_str());
    assert_eq!(page.items[0].surface, "product:admin_tool");
    assert_eq!(
        db.read(move |s| s.current_user_announcement(&peer))
            .await
            .unwrap(),
        Some(saved)
    );
}

#[tokio::test]
async fn duplicate_product_chosen_ids_are_refused_server_wide_without_naming_an_org() {
    let (db, rules) = product_rules().await;
    let main = OrgId::main();
    let other_org = OrgId::new("org_other");
    let other_swarm = SwarmId::new("sw_other");
    let other_user = UserId::new("user_other");
    let server = operator(Scope::Server, Permission::Change);
    rules
        .create_org(
            Actor::Operator(server.clone()),
            Via("orgs".into()),
            other_org.clone(),
        )
        .await
        .unwrap();
    rules
        .create_user(
            Some(Actor::Operator(server.clone())),
            Via("users".into()),
            other_org,
            other_user.clone(),
            Some(other_swarm.clone()),
        )
        .await
        .unwrap();

    let before = rules
        .changes(&server, Scope::Server, 20, None)
        .await
        .unwrap()
        .items;
    let admin = Actor::Operator(operator(Scope::Org, Permission::Change));
    let user = UserId::new("user_new");
    for swarm in [SwarmId::main(), other_swarm] {
        let direct = rules
            .create_swarm_in(
                admin.clone(),
                Via("swarms".into()),
                main.clone(),
                swarm.clone(),
            )
            .await
            .unwrap_err();
        let personal = rules
            .create_user(
                Some(admin.clone()),
                Via("users".into()),
                main.clone(),
                user.clone(),
                Some(swarm),
            )
            .await
            .unwrap_err();
        assert_eq!(direct, RuleError::invalid("the swarm already exists"));
        assert_eq!(personal, direct);
    }
    for taken in [UserId::main(), other_user] {
        let duplicate = rules
            .create_user(
                Some(admin.clone()),
                Via("users".into()),
                main.clone(),
                taken,
                Some(SwarmId::new("sw_unused")),
            )
            .await
            .unwrap_err();
        assert_eq!(duplicate, RuleError::invalid("the user already exists"));
    }
    let after = rules
        .changes(&server, Scope::Server, 20, None)
        .await
        .unwrap()
        .items;
    assert_eq!(after, before);
    assert!(
        db.read(move |store| store.user_org(&user))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        db.read(|store| store.org_in(&SwarmId::new("sw_unused")))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn first_sign_in_creates_a_user_and_personal_swarm_together() {
    let (_, rules) = product_rules().await;
    let org = OrgId::new("org_new");
    let user = UserId::new("user_new");
    let personal = SwarmId::new("sw_personal");
    let server = operator(Scope::Server, Permission::Change);
    let actor = Actor::Operator(server.clone());
    rules
        .create_org(actor, Via("orgs".into()), org.clone())
        .await
        .unwrap();

    let existing = rules
        .create_user(
            None,
            Via("sign_in".into()),
            org.clone(),
            user.clone(),
            Some(SwarmId::main()),
        )
        .await;
    assert!(existing.is_err(), "the swarm already exists");
    let page = rules
        .changes(&server, Scope::Server, 20, None)
        .await
        .unwrap();
    assert!(
        page.items
            .iter()
            .all(|row| row.user.as_ref() != Some(&user))
    );

    rules
        .create_user(
            None,
            Via("sign_in".into()),
            org.clone(),
            user.clone(),
            Some(personal.clone()),
        )
        .await
        .unwrap();
    let page = rules
        .changes(&server, Scope::Server, 20, None)
        .await
        .unwrap();
    let made = &page.items[..2];
    assert_eq!(made[0].kind, "create_swarm");
    assert_eq!(made[0].swarm.as_ref(), Some(&personal));
    assert_eq!(made[1].kind, "create_user");
    assert_eq!(made[1].swarm, None);
    for row in made {
        assert_eq!(row.user.as_ref(), Some(&user));
        assert_eq!(row.org.as_ref(), Some(&org));
        assert_eq!(row.surface, "product:sign_in");
    }

    let org_admin = Actor::Operator(operator(Scope::Org, Permission::Change));
    let refused = rules
        .create_swarm_in(
            org_admin,
            Via("orgs".into()),
            org.clone(),
            SwarmId::new("sw_forbidden"),
        )
        .await;
    assert_eq!(refused.unwrap_err().code, Code::NotFound);

    let personal_rules = rules.in_swarm(personal);
    assert_eq!(
        personal_rules.register().await.unwrap_err().code,
        Code::InvalidArgument
    );
    assert_eq!(
        personal_rules
            .register_owned(UserId::main(), None, None, None)
            .await
            .unwrap_err()
            .code,
        Code::NotFound
    );
    personal_rules
        .register_owned(user, None, None, None)
        .await
        .unwrap();

    let unbound = Operator::new(
        Permissions::of(&[Permission::Read], Scope::Server, UserId::main(), None),
        Audit::WebPage,
    );
    assert_eq!(
        rules
            .server_announcement_history(&unbound)
            .await
            .unwrap_err()
            .code,
        Code::NotFound
    );
}

#[tokio::test]
async fn an_avatar_uses_its_stored_owner_and_its_org_for_announcements() {
    let (_, rules) = product_rules().await;
    let org = OrgId::new("org_other");
    let user = UserId::new("user_other");
    let swarm = SwarmId::new("sw_other");
    let server = Actor::Operator(operator(Scope::Server, Permission::Change));
    rules
        .create_org(server, Via("orgs".into()), org.clone())
        .await
        .unwrap();
    rules
        .create_user(
            None,
            Via("sign_in".into()),
            org.clone(),
            user.clone(),
            Some(swarm.clone()),
        )
        .await
        .unwrap();
    let other = rules.in_swarm(swarm.clone());
    let admin = Operator::new(
        Permissions::of(&[Permission::Change], Scope::Org, user.clone(), Some(swarm)),
        Audit::WebPage,
    );
    other
        .save_org_announcement(Actor::Operator(admin.clone()), "org news".into())
        .await
        .unwrap();
    other
        .save_user_announcement(
            Actor::Operator(admin.clone()),
            Via("settings".into()),
            user.clone(),
            "person news".into(),
        )
        .await
        .unwrap();
    let newcomer = Api::reply_announcements(&other, None, &user).await.unwrap();
    assert_eq!(newcomer.org.as_ref().unwrap().text, "org news");
    assert_eq!(newcomer.user.as_ref().unwrap().text, "person news");

    let made = other
        .register_owned(user.clone(), None, Some("amber-falcon".into()), None)
        .await
        .unwrap();
    other
        .reclaim(made.handle.clone(), made.recovery_code)
        .await
        .unwrap();
    let reclaimed = Api::reply_announcements(&other, Some(&made.handle), &UserId::main())
        .await
        .unwrap();
    assert_eq!(reclaimed, newcomer);
    assert_eq!(
        Api::reply_announcements(&rules, None, &UserId::main())
            .await
            .unwrap(),
        Default::default()
    );

    other
        .save_user_announcement(
            Actor::Operator(admin),
            Via("settings".into()),
            user,
            String::new(),
        )
        .await
        .unwrap();
    let cleared = Api::reply_announcements(&other, Some(&made.handle), &UserId::main())
        .await
        .unwrap();
    assert_eq!(cleared.org, newcomer.org);
    assert_eq!(cleared.user, None);
}

#[tokio::test]
async fn operator_lanes_and_agent_attribution_use_their_own_org() {
    let (_, rules) = product_rules().await;
    let org = OrgId::new("org_other");
    let user = UserId::new("user_other");
    let swarm = SwarmId::new("sw_other");
    let server = operator(Scope::Server, Permission::Change);
    rules
        .create_org(
            Actor::Operator(server.clone()),
            Via("orgs".into()),
            org.clone(),
        )
        .await
        .unwrap();
    rules
        .create_user(
            None,
            Via("sign_in".into()),
            org.clone(),
            user.clone(),
            Some(swarm.clone()),
        )
        .await
        .unwrap();
    let other = rules.in_swarm(swarm.clone());
    let admin = Operator::new(
        Permissions::of(
            &[Permission::Change],
            Scope::Org,
            user.clone(),
            Some(swarm.clone()),
        ),
        Audit::AdminEndpoint {
            key_name: Some("review".into()),
        },
    );
    let save = |name: &str| LaneSave {
        name: name.into(),
        description: "Review".into(),
        text: "Review closely.".into(),
    };
    other
        .save_lane(Actor::Operator(admin), save("reviewer"))
        .await
        .unwrap();
    rules
        .save_lane(Actor::Operator(server.clone()), save("writer"))
        .await
        .unwrap();
    let lanes = rules
        .takeable_lanes_in(org.clone(), 10, None)
        .await
        .unwrap();
    assert_eq!(
        lanes
            .items
            .iter()
            .map(|lane| lane.name.as_str())
            .collect::<Vec<_>>(),
        ["reviewer"]
    );

    let made = other
        .register_owned(user.clone(), None, None, Some("reviewer".into()))
        .await
        .unwrap();
    let agent = other.authenticate(Some(&made.token)).await.unwrap();
    other
        .remember(&agent, "private-name".into(), "Private text".into())
        .await
        .unwrap();
    let rows = rules
        .changes(&server, Scope::Server, 20, None)
        .await
        .unwrap()
        .items;
    let memory = rows.iter().find(|row| row.kind == "remember").unwrap();
    assert_eq!(
        (memory.subject.as_str(), memory.avatar.as_deref()),
        (agent.handle.as_str(), Some(agent.handle.as_str()))
    );
    assert_eq!(
        (
            memory.org.as_ref(),
            memory.swarm.as_ref(),
            memory.user.as_ref()
        ),
        (Some(&org), Some(&swarm), Some(&user))
    );
    assert_eq!(memory.surface, "mcp");
    let lane = rows.iter().find(|row| row.subject == "reviewer").unwrap();
    assert_eq!(lane.surface, "mcp-admin:review");
    assert_eq!(
        (lane.org.as_ref(), lane.swarm.as_ref(), lane.user.as_ref()),
        (Some(&org), None, Some(&user))
    );
}

#[tokio::test]
async fn direct_changes_have_no_run_and_a_revoke_needs_no_prior_run() {
    let (db, rules) = product_rules().await;
    let made = rules
        .register_owned(UserId::main(), None, None, None)
        .await
        .unwrap();
    let operator = Operator::new(
        Permissions::of(&[Permission::Change], Scope::Server, UserId::main(), None),
        Audit::CommandLine,
    );
    let clock = Arc::new(FixedClock::new(now()));
    let direct = DirectAccess::new(db.clone(), SwarmId::main(), clock.clone());
    direct.revoke(&operator, made.handle).await.unwrap();
    direct
        .import_lanes(
            &operator,
            LaneImport {
                lanes: vec![LaneSave {
                    name: "reviewer".into(),
                    description: "Review".into(),
                    text: "Review closely.".into(),
                }],
                source: kkt_api_agent::LaneSource {
                    folder: "lanes".into(),
                    commit: None,
                },
                retire_missing: false,
                skipped_files: Vec::new(),
                max_lane_chars: Settings::DEFAULT.max_lane_chars,
            },
        )
        .await
        .unwrap();
    assert_direct_changes(&db, &["import_lane", "revoke"]).await;

    let no_run = crate::testing::database().unwrap();
    no_run
        .write(move |w| {
            w.0.insert(
                &Insert::new("agents_v2")
                    .value("id", 1_i64)
                    .value("org", OrgId::main().as_str())
                    .value("swarm", SwarmId::main().as_str())
                    .value("owner", UserId::main().as_str())
                    .value("name", "old-avatar")
                    .value("token_hash", vec![17_u8; 32])
                    .value("created_at", now().to_text()),
            )?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    let without_run = DirectAccess::new(no_run.clone(), SwarmId::main(), clock);
    assert!(matches!(
        without_run
            .revoke(&operator, "old-avatar".into())
            .await
            .unwrap(),
        Revoked::Now { .. }
    ));
    assert_direct_changes(&no_run, &["revoke"]).await;
}

async fn assert_direct_changes(db: &Db, kinds: &[&str]) {
    let changes = db
        .read(|r| {
            let changes = r.0.select(
                &Select::columns("change_log", &["kind", "run_id"])
                    .filter(Condition::Eq(col("surface"), "command-line".into()))
                    .order(kkt_db::Sort::asc(col("kind"))),
            )?;
            changes
                .iter()
                .map(|row| Ok((row.get::<String>(0)?, row.get::<Option<i64>>(1)?)))
                .collect::<Result<Vec<_>, StoreError>>()
        })
        .await
        .unwrap();
    assert_eq!(
        changes,
        kinds
            .iter()
            .map(|kind| (kind.to_string(), None))
            .collect::<Vec<_>>()
    );
}

async fn product_rules() -> (Db, Rules) {
    started_rules_with_clock(Arc::new(FixedClock::new(now())), true).await
}

async fn core_rules_with_clock(clock: Arc<FixedClock>) -> (Db, Rules) {
    started_rules_with_clock(clock, false).await
}

async fn started_rules_with_clock(clock: Arc<FixedClock>, product: bool) -> (Db, Rules) {
    let db = crate::testing::database().unwrap();
    let rules = crate::startup::start_rules(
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
            clock,
            entropy: Arc::new(SeqEntropy::new(1)),
            settings: Settings::DEFAULT,
            wording: Arc::new(DefaultWording),
        },
        retention(),
        product,
    )
    .await
    .unwrap();
    (db, rules)
}
