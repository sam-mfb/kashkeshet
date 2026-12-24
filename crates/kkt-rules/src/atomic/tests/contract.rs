use super::{
    admin, avatar, deactivate, make_avatar, product, refused_callback, server, started_at, via,
};
use kkt_api_admin::{AtomicChange, AtomicOutcome, Initiator, NewAvatar, Orgs, Users};
use kkt_api_agent::{Actor, Code, OrgId, RuleError, Scope, SwarmId, UserId};
use kkt_api_operator::{ChangeLog, ChangeRecord, LaneSave};

#[tokio::test]
async fn an_avatar_owner_must_belong_to_the_swarm_org() {
    let product = product().await;
    let org = OrgId::new("org_other");
    let owner = UserId::new("user_other");
    product
        .rules
        .create_org(Actor::Operator(admin()), via("orgs"), org.clone())
        .await
        .unwrap();
    product
        .rules
        .create_user(None, via("sign_in"), org, owner.clone(), None)
        .await
        .unwrap();

    let result = product
        .atomic
        .apply(
            server(SwarmId::main()),
            via("grant"),
            avatar(owner, "wrong-org", None),
            refused_callback(),
        )
        .await;
    assert_eq!(result.err().unwrap().code, Code::NotFound);
}

#[tokio::test]
async fn a_hidden_avatar_is_missing_as_a_parent_and_as_an_initiator() {
    let product = product().await;
    let swarm = SwarmId::main();
    let owner = UserId::main();
    let hidden = make_avatar(&product, swarm.clone(), owner.clone(), "hidden-parent").await;
    let visible = make_avatar(&product, swarm.clone(), owner.clone(), "visible-parent").await;
    product
        .atomic
        .apply(
            Initiator::Operator(admin()),
            via("deactivate"),
            deactivate(&hidden.handle),
            Box::new(|_, _| Ok(())),
        )
        .await
        .unwrap();

    let missing_parent = product
        .atomic
        .apply(
            Initiator::Operator(admin()),
            via("grant"),
            avatar(owner.clone(), "missing-parent", Some(&hidden)),
            refused_callback(),
        )
        .await;
    assert_eq!(
        missing_parent.err().unwrap(),
        RuleError::agent_not_found(&hidden.handle)
    );

    let missing_initiator = product
        .atomic
        .apply(
            Initiator::Avatar {
                swarm,
                agent: hidden.clone(),
            },
            via("child"),
            // A live proposed parent separates the initiator lookup from the parent lookup.
            avatar(owner, "missing-initiator", Some(&visible)),
            refused_callback(),
        )
        .await;
    assert_eq!(
        missing_initiator.err().unwrap(),
        RuleError::agent_not_found(&hidden.handle)
    );
}

#[tokio::test]
async fn an_atomic_avatar_refuses_an_invalid_proposed_handle() {
    let product = product().await;
    let refused = product
        .atomic
        .apply(
            server(SwarmId::main()),
            via("grant"),
            avatar(UserId::main(), "two words", None),
            refused_callback(),
        )
        .await;
    assert_eq!(refused.err().unwrap().code, Code::InvalidArgument);
}

#[tokio::test]
async fn an_atomic_avatar_keeps_its_description() {
    let product = product().await;
    let outcome = product
        .atomic
        .apply(
            server(SwarmId::main()),
            via("grant"),
            AtomicChange::CreateAvatar(NewAvatar {
                owner: UserId::main(),
                parent: None,
                proposed: Some("has-description".into()),
                lane: None,
                description: Some("  Review the reports.  ".into()),
            }),
            Box::new(|_, _| Ok(())),
        )
        .await
        .unwrap();
    let AtomicOutcome::Avatar(agent) = outcome else {
        panic!("expected an avatar")
    };
    let view = product
        .rules
        .agent_view(&admin(), agent.handle)
        .await
        .unwrap();
    assert_eq!(
        view.agent.description.as_deref(),
        Some("Review the reports.")
    );
}

#[tokio::test]
async fn an_atomic_avatar_takes_the_latest_version_of_its_lane() {
    let product = product().await;
    for text in ["First instructions", "Current instructions"] {
        product
            .rules
            .save_lane(
                Actor::Operator(admin()),
                LaneSave {
                    name: "reviewer".into(),
                    description: "Review work".into(),
                    text: text.into(),
                },
            )
            .await
            .unwrap();
    }

    let outcome = product
        .atomic
        .apply(
            server(SwarmId::main()),
            via("grant"),
            AtomicChange::CreateAvatar(NewAvatar {
                owner: UserId::main(),
                parent: None,
                proposed: Some("has-lane".into()),
                lane: Some("reviewer".into()),
                description: None,
            }),
            Box::new(|_, _| Ok(())),
        )
        .await
        .unwrap();
    let AtomicOutcome::Avatar(agent) = outcome else {
        panic!("expected an avatar")
    };
    let held = product
        .rules
        .held_lane(&agent)
        .await
        .unwrap()
        .expect("avatar holds its lane");
    assert_eq!(held.lane.name, "reviewer");
    assert_eq!(held.lane.version, 2);
    assert_eq!(held.lane.current_version, 2);
    assert_eq!(held.text, "Current instructions");
}

#[tokio::test]
async fn atomic_changes_record_the_initiator_and_swarm_in_the_change_log() {
    let product = product().await;
    let rules = &product.rules;
    let swarm = SwarmId::main();
    let org = OrgId::main();
    let owner = UserId::new("user_owner");
    let operator = admin();
    rules
        .create_user(None, via("sign_in"), org.clone(), owner.clone(), None)
        .await
        .unwrap();
    let parent = make_avatar(&product, swarm.clone(), owner.clone(), "audit-parent").await;
    product
        .atomic
        .apply(
            Initiator::Operator(operator.clone()),
            via("operator-create"),
            avatar(owner.clone(), "operator-child", Some(&parent)),
            Box::new(|_, _| Ok(())),
        )
        .await
        .unwrap();
    product
        .atomic
        .apply(
            Initiator::Avatar {
                swarm: swarm.clone(),
                agent: parent.clone(),
            },
            via("avatar-create"),
            avatar(owner.clone(), "avatar-child", Some(&parent)),
            Box::new(|_, _| Ok(())),
        )
        .await
        .unwrap();
    product
        .atomic
        .apply(
            Initiator::Operator(operator.clone()),
            via("operator-deactivate"),
            deactivate("operator-child"),
            Box::new(|_, _| Ok(())),
        )
        .await
        .unwrap();
    product
        .atomic
        .apply(
            server(swarm.clone()),
            via("server-deactivate"),
            deactivate("avatar-child"),
            Box::new(|_, _| Ok(())),
        )
        .await
        .unwrap();

    let expected = [
        (
            None,
            None,
            "server:server-deactivate",
            "deactivate_avatar",
            "avatar-child",
        ),
        (
            Some(operator.user()),
            None,
            "product:operator-deactivate",
            "deactivate_avatar",
            "operator-child",
        ),
        (
            Some(&owner),
            Some(parent.handle.as_str()),
            "product:avatar-create",
            "create_avatar",
            "avatar-child",
        ),
        (
            Some(operator.user()),
            None,
            "product:operator-create",
            "create_avatar",
            "operator-child",
        ),
        (
            None,
            None,
            "server:create",
            "create_avatar",
            parent.handle.as_str(),
        ),
    ]
    .map(|(user, avatar, surface, kind, subject)| ChangeRecord {
        at: started_at().to_text(),
        user: user.cloned(),
        avatar: avatar.map(str::to_owned),
        org: Some(org.clone()),
        swarm: Some(swarm.clone()),
        surface: surface.into(),
        kind: kind.into(),
        subject: subject.into(),
    });
    let actual = rules
        .changes(&operator, Scope::Swarm, 10, None)
        .await
        .unwrap();
    assert_eq!(actual.items, expected);
}
