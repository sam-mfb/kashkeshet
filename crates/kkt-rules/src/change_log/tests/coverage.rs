use super::{now, operator, product_rules_with_clock};
use crate::{DirectAccess, LaneImport, Settings};
use kkt_api_admin::{Orgs, Users, Via};
use kkt_api_agent::{
    Actor, Agent, Audit, LaneSource, NewChannel, Operator, OrgId, Permission, Permissions, Scope,
    SwarmId, UserId,
};
use kkt_api_operator::{ChangeLog, ChangeRecord, ChannelChange, LaneSave, OrgAnnouncements};
use kkt_clock::{Span, Time, testing::FixedClock};
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
async fn every_core_change_records_its_attribution_and_subject() {
    let at = now();
    let clock = Arc::new(FixedClock::new(at));
    let (db, root) = product_rules_with_clock(clock.clone()).await;
    let server = operator(Scope::Server, Permission::Change);
    let server_actor = Actor::Operator(server.clone());
    let main_user = UserId::main();
    let main_org = OrgId::main();
    let org = OrgId::new("org_review");
    let swarm = SwarmId::new("sw_review");
    let other = SwarmId::new("sw_team");
    let legacy = SwarmId::new("sw_legacy");
    let alice = UserId::new("user_alice");
    let bob = UserId::new("user_bob");

    root.create_org(server_actor.clone(), via("orgs"), org.clone())
        .await
        .unwrap();
    root.create_user(
        None,
        via("sign_in"),
        org.clone(),
        alice.clone(),
        Some(swarm.clone()),
    )
    .await
    .unwrap();
    root.create_swarm_in(
        server_actor.clone(),
        via("swarms"),
        org.clone(),
        other.clone(),
    )
    .await
    .unwrap();
    root.create_user(
        Some(server_actor),
        via("users"),
        org.clone(),
        bob.clone(),
        None,
    )
    .await
    .unwrap();
    root.create_swarm(legacy.clone()).await.unwrap();

    let rules = root.in_swarm(swarm.clone());
    let operator = |audit| {
        Operator::new(
            Permissions::of(
                &[
                    Permission::Read,
                    Permission::Change,
                    Permission::IssueRecoveryCodes,
                ],
                Scope::Server,
                bob.clone(),
                Some(swarm.clone()),
            ),
            audit,
        )
    };
    let page = Actor::Operator(operator(Audit::WebPage));
    let admin = operator(Audit::AdminEndpoint {
        key_name: Some("reviewer".into()),
    });
    let admin_actor = Actor::Operator(admin.clone());
    let cli = operator(Audit::CommandLine);

    let registration = rules
        .register_owned(alice.clone(), None, Some("alice-avatar".into()), None)
        .await
        .unwrap();
    let a = rules.authenticate(Some(&registration.token)).await.unwrap();
    let b = rules
        .register_owned(bob.clone(), None, Some("bob-avatar".into()), None)
        .await
        .unwrap();
    let b = Agent { handle: b.handle };
    let c = rules
        .register_owned(bob.clone(), None, Some("spare-avatar".into()), None)
        .await
        .unwrap();
    let c = c.handle;
    rules
        .reclaim(a.handle.clone(), registration.recovery_code)
        .await
        .unwrap();
    rules
        .set_description(&a, "My description".into())
        .await
        .unwrap();
    rules.new_recovery_code(&admin, c.clone()).await.unwrap();

    rules
        .create_lane(admin_actor.clone(), lane("reviewer", "First instructions"))
        .await
        .unwrap();
    rules
        .update_lane(page.clone(), lane("reviewer", "Revised instructions"))
        .await
        .unwrap();
    rules
        .save_lane(page.clone(), lane("writer", "Write instructions"))
        .await
        .unwrap();
    rules.take_lane(&a, Some("reviewer".into())).await.unwrap();
    rules
        .retire_lane(admin_actor.clone(), "reviewer".into())
        .await
        .unwrap();
    let direct = DirectAccess::new(db, swarm.clone(), clock.clone());
    direct
        .import_lanes(
            &cli,
            LaneImport {
                lanes: vec![lane("imported", "Imported instructions")],
                source: LaneSource {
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

    let owned = rules
        .create_channel(&a, channel("Avatar channel"))
        .await
        .unwrap()
        .id;
    rules.join_channel(&b, owned.clone()).await.unwrap();
    rules.join_channel(&b, owned.clone()).await.unwrap();
    rules.leave_channel(&b, owned.clone()).await.unwrap();
    rules
        .add_to_channel(&a, owned.clone(), vec![b.handle.clone()])
        .await
        .unwrap();
    rules
        .remove_from_channel(&a, owned.clone(), b.handle.clone())
        .await
        .unwrap();
    rules
        .change_channel(
            admin_actor.clone(),
            owned.clone(),
            ChannelChange::AddMember(b.handle.clone()),
        )
        .await
        .unwrap();
    rules
        .set_note(&a, owned.clone(), "A private note".into())
        .await
        .unwrap();
    rules
        .set_purpose(
            Actor::Avatar(a.clone()),
            owned.clone(),
            "Agent purpose".into(),
        )
        .await
        .unwrap();
    rules
        .set_purpose(page.clone(), owned.clone(), "Operator purpose".into())
        .await
        .unwrap();
    rules
        .send(&a, owned.clone(), "A message".into())
        .await
        .unwrap();
    rules
        .transfer_owner(&a, owned.clone(), b.handle.clone())
        .await
        .unwrap();
    rules.hide_channel(&b, owned.clone()).await.unwrap();

    let operated = rules
        .create_channel_as_operator(admin_actor.clone(), channel("Operator channel"))
        .await
        .unwrap()
        .id;
    for change in [
        ChannelChange::SetOpen(true),
        ChannelChange::SetOpen(false),
        ChannelChange::AddMember(b.handle.clone()),
        ChannelChange::SetOwner(Some(b.handle.clone())),
        ChannelChange::SetOwner(None),
        ChannelChange::RemoveMember(b.handle.clone()),
        ChannelChange::Hide,
    ] {
        rules
            .change_channel(admin_actor.clone(), operated.clone(), change)
            .await
            .unwrap();
    }

    rules
        .remember(&a, "secret-entry".into(), "Private text".into())
        .await
        .unwrap();
    rules.forget(&a, "secret-entry".into()).await.unwrap();
    rules
        .save_server_announcement(page.clone(), "Server text".into())
        .await
        .unwrap();
    rules
        .save_org_announcement(admin_actor.clone(), "Org text".into())
        .await
        .unwrap();
    rules
        .save_user_announcement(page, via("profile"), alice.clone(), "User text".into())
        .await
        .unwrap();
    rules.unregister(&a).await.unwrap();
    direct.revoke(&cli, c.clone()).await.unwrap();
    rules
        .hide_agent(admin_actor.clone(), c.clone())
        .await
        .unwrap();
    let later = at + Span::seconds(10);
    clock.advance(Span::seconds(10));
    let hidden = rules
        .hide_stale_agents(admin_actor, Duration::from_secs(1), vec![b.handle.clone()])
        .await
        .unwrap();
    assert_eq!(hidden.hidden, std::slice::from_ref(&b.handle));

    let server_area = (None, None);
    let org_area = (Some(&org), None);
    let swarm_area = (Some(&org), Some(&swarm));
    let system = |surface| (None, None, surface);
    let newcomer = |user| (Some(user), None, "mcp");
    let main_actor = |surface| (Some(&main_user), None, surface);
    let named = (Some(&bob), None, "mcp-admin:reviewer");
    let human = (Some(&bob), None, "page");
    let command = (Some(&bob), None, "command-line");
    let a_actor = (Some(&alice), Some(a.handle.as_str()), "mcp");
    let b_actor = (Some(&bob), Some(b.handle.as_str()), "mcp");
    let row = |actor, area, kind, subject| record(at, actor, area, kind, subject);
    let expected = [
        row(system("server:start"), server_area, "start", "server"),
        row(
            main_actor("product:orgs"),
            org_area,
            "create_org",
            org.as_str(),
        ),
        row(
            (Some(&alice), None, "product:sign_in"),
            org_area,
            "create_user",
            alice.as_str(),
        ),
        row(
            (Some(&alice), None, "product:sign_in"),
            swarm_area,
            "create_swarm",
            swarm.as_str(),
        ),
        row(
            main_actor("product:swarms"),
            (Some(&org), Some(&other)),
            "create_swarm",
            other.as_str(),
        ),
        row(
            main_actor("product:users"),
            org_area,
            "create_user",
            bob.as_str(),
        ),
        row(
            system("server:create_swarm"),
            (Some(&main_org), Some(&legacy)),
            "create_swarm",
            legacy.as_str(),
        ),
        row(newcomer(&alice), swarm_area, "register", &a.handle),
        row(newcomer(&bob), swarm_area, "register", &b.handle),
        row(newcomer(&bob), swarm_area, "register", &c),
        row(a_actor, swarm_area, "reclaim", &a.handle),
        row(a_actor, swarm_area, "set_description", &a.handle),
        row(named, swarm_area, "new_recovery_code", &c),
        row(named, org_area, "create_lane", "reviewer"),
        row(human, org_area, "update_lane", "reviewer"),
        row(human, org_area, "save_lane", "writer"),
        row(a_actor, swarm_area, "take_lane", &a.handle),
        row(named, org_area, "retire_lane", "reviewer"),
        row(command, org_area, "import_lane", "imported"),
        row(a_actor, swarm_area, "create_channel", &owned),
        row(b_actor, swarm_area, "join_channel", &owned),
        row(b_actor, swarm_area, "leave_channel", &owned),
        row(a_actor, swarm_area, "add_to_channel", &owned),
        row(a_actor, swarm_area, "remove_from_channel", &owned),
        row(named, swarm_area, "add_to_channel", &owned),
        row(a_actor, swarm_area, "set_note", &owned),
        row(a_actor, swarm_area, "set_purpose", &owned),
        row(human, swarm_area, "set_purpose", &owned),
        row(a_actor, swarm_area, "transfer_owner", &owned),
        row(b_actor, swarm_area, "hide_channel", &owned),
        row(named, swarm_area, "create_channel", &operated),
        row(named, swarm_area, "set_open", &operated),
        row(named, swarm_area, "add_to_channel", &operated),
        row(named, swarm_area, "set_owner", &operated),
        row(named, swarm_area, "clear_owner", &operated),
        row(named, swarm_area, "remove_from_channel", &operated),
        row(named, swarm_area, "hide_channel", &operated),
        row(a_actor, swarm_area, "remember", &a.handle),
        row(a_actor, swarm_area, "forget", &a.handle),
        row(human, server_area, "save_server_announcement", "server"),
        row(named, org_area, "save_org_announcement", org.as_str()),
        row(
            (Some(&bob), None, "product:profile"),
            org_area,
            "save_user_announcement",
            alice.as_str(),
        ),
        row(a_actor, swarm_area, "unregister", &a.handle),
        row(command, swarm_area, "revoke", &c),
        row(named, swarm_area, "hide_agent", &c),
        record(later, named, swarm_area, "hide_stale_agents", &b.handle),
    ];
    let actual = root
        .changes(&server, Scope::Server, 100, None)
        .await
        .unwrap();
    assert!(actual.next_cursor.is_none());
    assert_eq!(
        actual.items.len(),
        expected.len(),
        "one row per change and none for a no-op"
    );
    for (actual, expected) in actual.items.into_iter().rev().zip(expected) {
        assert_eq!(actual, expected);
    }
}

fn record(
    at: Time,
    (user, avatar, surface): (Option<&UserId>, Option<&str>, &str),
    (org, swarm): (Option<&OrgId>, Option<&SwarmId>),
    kind: &str,
    subject: &str,
) -> ChangeRecord {
    ChangeRecord {
        at: at.to_text(),
        user: user.cloned(),
        avatar: avatar.map(str::to_owned),
        org: org.cloned(),
        swarm: swarm.cloned(),
        surface: surface.into(),
        kind: kind.into(),
        subject: subject.into(),
    }
}

fn via(value: &str) -> Via {
    Via(value.into())
}

fn lane(name: &str, instructions: &str) -> LaneSave {
    LaneSave {
        name: name.into(),
        description: "A lane".into(),
        text: instructions.into(),
    }
}

fn channel(name: &str) -> NewChannel {
    NewChannel {
        name: name.into(),
        open: true,
        purpose: None,
        members: Vec::new(),
    }
}
