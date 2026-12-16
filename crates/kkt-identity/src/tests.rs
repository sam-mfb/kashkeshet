use super::testing::FixedIdentify;
use super::*;
use kkt_records::{Audit, Code, Permission, Permissions, Scope};

fn reader() -> Operator {
    Operator::new(
        Permissions::of(&[Permission::Read], Scope::Server, UserId::main(), None),
        Audit::WebPage,
    )
}

#[tokio::test]
async fn a_fixed_identity_gives_the_swarm_and_operator_it_was_given() {
    let fixed = FixedIdentify {
        swarm: SwarmId::new("sw_test"),
        avatar: None,
        operator: Some(reader()),
    };
    assert_eq!(
        fixed.newcomer(&Principal::Anyone).await.ok(),
        Some(SwarmId::new("sw_test"))
    );
    assert_eq!(
        fixed.org(&Principal::Anyone).await.ok(),
        Some(OrgId::main())
    );
    assert_eq!(
        fixed.newcomer_owner(&Principal::Anyone).await.ok(),
        Some(UserId::main())
    );
    let who = fixed
        .operator(&Principal::Anyone)
        .await
        .expect("the operator given");
    assert_eq!(who.swarm, SwarmId::new("sw_test"));
    assert_eq!(who.actor, reader());

    let own = [SwarmId::new("sw_test")];
    let named = fixed.operator_in(&Principal::Anyone, own[0].clone()).await;
    assert_eq!(named.expect("its own swarm"), who);
    let listed = fixed.operators_in(&Principal::Anyone, &own).await;
    assert_eq!(listed.expect("its own swarm"), [who]);
    let refused = fixed.operator_in(&Principal::Anyone, SwarmId::main()).await;
    assert_eq!(refused.expect_err("another swarm").code, Code::NotFound);
    let credential = fixed.credential(&Principal::Anyone).await;
    assert_eq!(credential.expect("none"), None);
}

#[tokio::test]
async fn a_fixed_identity_with_no_operator_refuses_one() {
    let fixed = FixedIdentify {
        swarm: SwarmId::main(),
        avatar: None,
        operator: None,
    };
    let refused = fixed
        .operator(&Principal::Anyone)
        .await
        .expect_err("no operator was given");
    assert_eq!(refused.code, Code::Unauthenticated);
}
