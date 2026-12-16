use super::*;
use kkt_rules::Rules;

fn sentinel() -> AdminName {
    AdminName::new("sentinel", kkt_names::MAX_ADMIN_NAME_CHARS).expect("a name")
}

const ALL: [Permission; 3] = [
    Permission::Read,
    Permission::Change,
    Permission::IssueRecoveryCodes,
];

/// The permissions `operator` holds, in `ALL`'s order.
fn held(operator: &Operator) -> Vec<Permission> {
    ALL.into_iter()
        .filter(|p| operator.permissions.has(*p))
        .collect()
}

#[tokio::test]
async fn each_principal_is_the_operator_its_key_makes_in_the_one_swarm() {
    let named = KeyMode::new(Some(sentinel()));
    let unnamed = KeyMode::new(None);
    let cases: [(&KeyMode, Principal, Vec<Permission>, Audit); 5] = [
        (
            &named,
            Principal::KeyHolder(ServerKey::Admin),
            vec![Permission::Read, Permission::Change],
            Audit::AdminEndpoint {
                key_name: Some(sentinel().to_string()),
            },
        ),
        (
            &unnamed,
            Principal::KeyHolder(ServerKey::Admin),
            vec![Permission::Read],
            Audit::AdminEndpoint { key_name: None },
        ),
        (
            &named,
            Principal::KeyHolder(ServerKey::Web),
            ALL.to_vec(),
            Audit::WebPage,
        ),
        (
            &unnamed,
            Principal::KeyHolder(ServerKey::Web),
            ALL.to_vec(),
            Audit::WebPage,
        ),
        (&named, Principal::Anyone, ALL.to_vec(), Audit::WebPage),
    ];
    for (mode, principal, permissions, audit) in cases {
        let who = mode.operator(&principal).await.expect("an operator");
        assert_eq!(who.swarm, SwarmId::main(), "{principal:?}");
        assert_eq!(held(&who.actor), permissions, "{principal:?}");
        assert_eq!(who.actor.audit, audit, "{principal:?}");
    }
}

#[tokio::test]
async fn the_access_key_makes_no_operator() {
    for mode in [KeyMode::new(Some(sentinel())), KeyMode::new(None)] {
        let refused = mode
            .operator(&Principal::KeyHolder(ServerKey::Access))
            .await
            .expect_err("not an operator");
        assert_eq!(refused.code, Code::Unauthenticated);
    }
}

#[tokio::test]
async fn newcomers_are_made_in_the_one_swarm_for_the_one_user_whoever_asks() {
    let mode = KeyMode::new(None);
    for principal in [
        Principal::Anyone,
        Principal::KeyHolder(ServerKey::Access),
        Principal::KeyHolder(ServerKey::Web),
        Principal::KeyHolder(ServerKey::Admin),
    ] {
        assert_eq!(
            mode.newcomer(&principal).await.expect("allowed"),
            SwarmId::main()
        );
        assert_eq!(mode.org(&principal).await.expect("allowed"), OrgId::main());
        assert_eq!(
            mode.newcomer_owner(&principal).await.expect("allowed"),
            UserId::main()
        );
    }
}

#[test]
fn a_named_admin_key_is_named_as_the_author_and_an_unnamed_one_is_not() {
    assert_eq!(
        KeyMode::admin_operator(Some(sentinel()))
            .audit
            .author()
            .as_deref(),
        Some("admin-sentinel")
    );
    assert_eq!(KeyMode::admin_operator(None).audit.author(), None);
}

/// Rules over a new database, in `sw_main`.
async fn rules() -> Rules {
    use kkt_clock::Time;
    use kkt_clock::testing::FixedClock;
    use kkt_entropy::testing::SeqEntropy;
    use std::sync::Arc;

    struct Plain;
    impl kkt_rules::OperatorWording for Plain {
        fn operator(&self, _audit: &Audit) -> String {
            "The operator".into()
        }
    }

    kkt_rules::testing::memory(kkt_rules::testing::Memory {
        wording: Arc::new(Plain),
        ..kkt_rules::testing::Memory::new(
            Arc::new(FixedClock::new(
                Time::from_parts(2026, 11, 10, 0, 0, 0).unwrap(),
            )),
            Arc::new(SeqEntropy::new(1)),
        )
    })
    .await
    .expect("rules over a new database")
}

#[tokio::test]
async fn key_mode_refuses_a_bearer_everything() {
    let rules = rules().await;
    let registered = rules.register().await.expect("register");
    let mode = KeyMode::new(Some(sentinel()));
    let bearer = Principal::Bearer(kkt_admission::BearerToken::new("made-up"));

    // The same token is good from a caller admitted by a key.
    let admitted = mode
        .avatar(
            &kkt_identity::ApiTokens(&rules),
            &Principal::Anyone,
            Some(&registered.token),
        )
        .await
        .expect("the avatar");
    assert_eq!(admitted.actor.handle, registered.handle);

    let refusals = [
        mode.avatar(
            &kkt_identity::ApiTokens(&rules),
            &bearer,
            Some(&registered.token),
        )
        .await
        .expect_err("no avatar")
        .code,
        mode.newcomer(&bearer).await.expect_err("no newcomer").code,
        mode.operator(&bearer).await.expect_err("no operator").code,
        mode.org(&bearer).await.expect_err("no org").code,
        mode.newcomer_owner(&bearer)
            .await
            .expect_err("no owner")
            .code,
        // Refused as a bearer even for a swarm that does not exist.
        mode.operator_in(&bearer, SwarmId::new("sw_none"))
            .await
            .expect_err("no operator in a swarm")
            .code,
        mode.operators_in(&bearer, &[SwarmId::new("sw_none")])
            .await
            .expect_err("no operators")
            .code,
        mode.operators_in(&bearer, &[])
            .await
            .expect_err("no operators of no swarm")
            .code,
        mode.credential(&bearer)
            .await
            .expect_err("no credential")
            .code,
    ];
    assert_eq!(refusals, [Code::Unauthenticated; 9]);
}

/// Every operator key mode makes reaches the whole server, as the one user,
/// bound to no swarm.
#[tokio::test]
async fn every_operator_reaches_the_server_as_the_one_user() {
    let mode = KeyMode::new(Some(sentinel()));
    let mut operators = vec![KeyMode::admin_operator(None)];
    for principal in [
        Principal::Anyone,
        Principal::KeyHolder(ServerKey::Web),
        Principal::KeyHolder(ServerKey::Admin),
    ] {
        operators.push(mode.operator(&principal).await.expect("an operator").actor);
    }
    for operator in operators {
        assert_eq!(operator.scope(), Scope::Server);
        assert_eq!(operator.user(), &UserId::main());
        assert_eq!(operator.swarm(), None);
    }
}

#[tokio::test]
async fn only_the_one_swarm_can_be_named() {
    let mode = KeyMode::new(Some(sentinel()));
    let admin = Principal::KeyHolder(ServerKey::Admin);
    let me = mode.operator(&admin).await.expect("an operator");
    let (main, none) = (SwarmId::main(), SwarmId::new("sw_none"));

    let there = mode.operator_in(&admin, main.clone()).await;
    assert_eq!(there.expect("sw_main"), me);
    let refused = mode.operator_in(&admin, none.clone()).await;
    assert_eq!(refused.expect_err("no swarm").code, Code::NotFound);

    let twice = [main.clone(), main.clone()];
    let there = mode.operators_in(&admin, &twice).await;
    assert_eq!(there.expect("sw_main"), [me.clone(), me]);
    let mixed = [main.clone(), none];
    let refused = mode.operators_in(&admin, &mixed).await;
    assert_eq!(refused.expect_err("no swarm").code, Code::NotFound);

    // The access key makes no operator, in the one swarm or out of it.
    let access = Principal::KeyHolder(ServerKey::Access);
    let refused = mode.operator_in(&access, main.clone()).await;
    assert_eq!(
        refused.expect_err("no operator").code,
        Code::Unauthenticated
    );
    let refused = mode.operators_in(&access, &[main]).await;
    assert_eq!(
        refused.expect_err("no operator").code,
        Code::Unauthenticated
    );
}

#[tokio::test]
async fn no_caller_has_a_credential_of_its_own() {
    for principal in [Principal::Anyone, Principal::KeyHolder(ServerKey::Admin)] {
        let credential = KeyMode::new(None).credential(&principal).await;
        assert_eq!(credential.expect("admitted"), None);
    }
}
