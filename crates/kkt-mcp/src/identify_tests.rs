//! Tests that every call to either endpoint acts in the swarm
//! [`Identify`] names, as a product with several swarms would need, and that
//! [`KeyMode`] acts in the one swarm.

use crate::mcp_transport::Transport;
use crate::result_format::Formatter;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use kkt_admission::{Principal, ServerKey};
use kkt_api_agent::{Agent, Audit, Operator, OrgId, SwarmId, UserId};
use kkt_api_agent::{Code, RuleError};
use kkt_clock::Time;
use kkt_clock::testing::FixedClock;
use kkt_entropy::testing::SeqEntropy;
use kkt_hosts::AllowedHosts;
use kkt_identity::{CredentialId, Identified, Identify, Identifying};
use kkt_identity_keymode::KeyMode;
use kkt_log::{Level, Log, testing::CapturedLog};
use kkt_rules::OperatorWording;
use kkt_rules::Rules;
use kkt_shutdown::Shutdown;
use serde_json::{Value, json};
use std::sync::Arc;
use tower::ServiceExt;

/// Sends every call to one swarm that is not the endpoint's own, as a
/// product with several swarms would. Newcomers go there too when
/// `newcomers`; otherwise they are refused. A caller with no avatar is in
/// `org`, and its new avatars are `owner`'s.
struct Elsewhere {
    swarm: SwarmId,
    newcomers: bool,
    org: OrgId,
    owner: UserId,
}

impl Elsewhere {
    /// In `swarm`, in the org and for the user the rules have.
    fn new(swarm: SwarmId, newcomers: bool) -> Elsewhere {
        Elsewhere {
            swarm,
            newcomers,
            org: OrgId::main(),
            owner: UserId::main(),
        }
    }
}

impl Identify for Elsewhere {
    fn avatar<'a>(
        &'a self,
        tokens: &'a dyn kkt_identity::Tokens,
        _principal: &'a Principal,
        token: Option<&'a str>,
    ) -> Identifying<'a, Identified<Agent>> {
        Box::pin(async move {
            let actor = tokens.authenticate(self.swarm.clone(), token).await?;
            Ok(Identified {
                swarm: self.swarm.clone(),
                actor,
            })
        })
    }

    fn newcomer<'a>(&'a self, _principal: &'a Principal) -> Identifying<'a, SwarmId> {
        Box::pin(async move {
            if self.newcomers {
                return Ok(self.swarm.clone());
            }
            Err(RuleError::new(
                Code::Unauthenticated,
                "avatars are made elsewhere here",
            ))
        })
    }

    fn org<'a>(&'a self, _principal: &'a Principal) -> Identifying<'a, OrgId> {
        Box::pin(async { Ok(self.org.clone()) })
    }

    fn newcomer_owner<'a>(&'a self, _principal: &'a Principal) -> Identifying<'a, UserId> {
        Box::pin(async { Ok(self.owner.clone()) })
    }

    fn operator<'a>(&'a self, _principal: &'a Principal) -> Identifying<'a, Identified<Operator>> {
        Box::pin(async move {
            Ok(Identified {
                swarm: self.swarm.clone(),
                actor: KeyMode::admin_operator(None),
            })
        })
    }

    fn operator_in<'a>(
        &'a self,
        principal: &'a Principal,
        swarm: SwarmId,
    ) -> Identifying<'a, Identified<Operator>> {
        Box::pin(async move {
            if swarm != self.swarm {
                return Err(RuleError::new(Code::NotFound, "no such swarm"));
            }
            self.operator(principal).await
        })
    }

    fn operators_in<'a>(
        &'a self,
        principal: &'a Principal,
        swarms: &'a [SwarmId],
    ) -> Identifying<'a, Vec<Identified<Operator>>> {
        Box::pin(async move {
            let mut all = Vec::new();
            for swarm in swarms {
                all.push(self.operator_in(principal, swarm.clone()).await?);
            }
            Ok(all)
        })
    }

    fn credential<'a>(
        &'a self,
        _principal: &'a Principal,
    ) -> Identifying<'a, Option<CredentialId>> {
        Box::pin(async { Ok(None) })
    }
}

struct Plain;

impl OperatorWording for Plain {
    fn operator(&self, _audit: &Audit) -> String {
        "The operator".into()
    }
}

/// Rules over a new database with two swarms, acting in `sw_main`.
async fn rules() -> Rules {
    let clock = Arc::new(FixedClock::new(
        Time::from_parts(2026, 11, 9, 0, 0, 0).unwrap(),
    ));
    let rules = kkt_rules::testing::memory(kkt_rules::testing::Memory {
        wording: Arc::new(Plain),
        ..kkt_rules::testing::Memory::new(clock, Arc::new(SeqEntropy::new(1)))
    })
    .await
    .expect("rules over a new database");
    kkt_api_admin::Swarms::create_swarm(&rules, SwarmId::new("sw_other"))
        .await
        .expect("a second swarm");
    rules
}

/// Both endpoints over `rules`, identifying calls with `identify`, with
/// `principal` left on every request as admission would.
fn endpoints(rules: &Rules, identify: Arc<dyn Identify>, principal: Option<Principal>) -> Router {
    endpoints_with_log(rules, identify, principal, Arc::new(CapturedLog::default()))
}

fn endpoints_with_log(
    rules: &Rules,
    identify: Arc<dyn Identify>,
    principal: Option<Principal>,
    log: Arc<dyn Log>,
) -> Router {
    let fmt = Formatter::new(100_000, Arc::new(FixedClock::new(Time::UNIX_EPOCH)), "test");
    let transport = Transport::new(
        Vec::new(),
        &AllowedHosts::any(),
        crate::Settings::DEFAULT,
        &Shutdown::new(),
    );
    let router = crate::endpoint(
        Arc::new(rules.clone()),
        identify.clone(),
        log.clone(),
        fmt.clone(),
        "".into(),
        "test",
        &transport,
    )
    .merge(crate::mcp_admin::endpoint(
        Arc::new(rules.clone()),
        identify,
        log,
        fmt,
        "test",
        &transport,
    ));
    match principal {
        Some(principal) => router.layer(axum::Extension(principal)),
        None => router,
    }
}

/// Calls `tool` at `path` with `arguments` in JSON format and returns
/// what it answered, as JSON, or an error's text.
async fn call(router: &Router, path: &str, tool: &str, arguments: Value) -> Value {
    let mut arguments = arguments;
    arguments["format"] = json!("json");
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": arguments },
    });
    let request = Request::post(path)
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(Body::from(body.to_string()))
        .expect("a request");
    let response = router.clone().oneshot(request).await.expect("a response");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("a body");
    let text = String::from_utf8(bytes.to_vec()).expect("text");
    let data = text
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(str::trim)
        .find(|data| !data.is_empty())
        .unwrap_or_else(|| panic!("no data in {text}"));
    let reply: Value = serde_json::from_str(data).expect("JSON-RPC");
    let said = reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text in {reply}"));
    serde_json::from_str(said).unwrap_or_else(|_| json!(said))
}

#[tokio::test]
async fn key_mode_acts_in_the_one_swarm() {
    let rules = rules().await;
    let router = endpoints(
        &rules,
        Arc::new(KeyMode::new(None)),
        Some(Principal::Anyone),
    );
    let made = call(&router, "/mcp", "register", json!({})).await;
    let token = made["token"].as_str().expect("a token");
    assert!(rules.authenticate(Some(token)).await.is_ok());
    let me = call(&router, "/mcp", "whoami", json!({ "token": token })).await;
    assert_eq!(me["handle"], made["handle"]);
}

#[tokio::test]
async fn key_mode_lets_the_admin_key_act_at_the_admin_endpoint_and_not_the_access_key() {
    let rules = rules().await;
    let as_admin = endpoints(
        &rules,
        Arc::new(KeyMode::new(None)),
        Some(Principal::KeyHolder(ServerKey::Admin)),
    );
    let listed = call(&as_admin, "/mcp-admin", "list_channels", json!({})).await;
    assert!(listed["channels"].is_array(), "{listed}");

    let as_agent = endpoints(
        &rules,
        Arc::new(KeyMode::new(None)),
        Some(Principal::KeyHolder(ServerKey::Access)),
    );
    let refused = call(&as_agent, "/mcp-admin", "list_channels", json!({})).await;
    assert_eq!(refused["error"]["code"], "unauthenticated", "{refused}");
}

#[tokio::test]
async fn every_call_acts_in_the_swarm_identify_names() {
    let rules = rules().await;
    let other = SwarmId::new("sw_other");
    let theirs = rules.in_swarm(other.clone());
    let reg = theirs.register().await.expect("register");
    let me = theirs.authenticate(Some(&reg.token)).await.expect("auth");
    let router = endpoints(
        &rules,
        Arc::new(Elsewhere::new(other, false)),
        Some(Principal::Anyone),
    );

    // The agent's token is found in the other swarm, and what it makes
    // is made there.
    let created = call(
        &router,
        "/mcp",
        "create_channel",
        json!({ "token": reg.token, "name": "away", "open": true }),
    )
    .await;
    let id = created["id"].as_str().expect("a channel ID").to_string();
    let channels = theirs
        .list_channels(
            &me,
            kkt_api_agent::ChannelQuery {
                query: None,
                member_only: false,
                with_agent: None,
                after_id: None,
                limit: 10,
                cursor: None,
            },
        )
        .await
        .expect("list");
    assert_eq!(channels.items.len(), 1);
    assert_eq!(channels.items[0].id, id);

    // The endpoint's own swarm has none of it.
    let home = rules.register().await.expect("register");
    let home = rules.authenticate(Some(&home.token)).await.expect("auth");
    assert_eq!(
        rules
            .join_channel(&home, id.clone())
            .await
            .expect_err("not there")
            .code,
        Code::NotFound
    );

    // `register` and `reclaim` say what `identify` says.
    let refused = call(&router, "/mcp", "register", json!({})).await;
    assert_eq!(
        refused,
        json!({ "error": { "code": "unauthenticated", "message": "avatars are made elsewhere here" } })
    );

    // The admin endpoint lists the other swarm's channel, not home's.
    rules
        .create_channel(
            &home,
            kkt_api_agent::NewChannel {
                name: "home".into(),
                open: true,
                purpose: None,
                members: Vec::new(),
            },
        )
        .await
        .expect("create");
    let listed = call(&router, "/mcp-admin", "list_channels", json!({})).await;
    let names: Vec<_> = listed["channels"]
        .as_array()
        .unwrap_or_else(|| panic!("no channels in {listed}"))
        .iter()
        .map(|c| c["name"].as_str().expect("a name"))
        .collect();
    assert_eq!(names, ["away"]);
}

#[tokio::test]
async fn a_call_admission_did_not_let_in_is_refused() {
    let rules = rules().await;
    let router = endpoints(&rules, Arc::new(KeyMode::new(None)), None);
    let refused = call(&router, "/mcp", "register", json!({})).await;
    assert_eq!(refused["error"]["code"], "internal");
    let refused = call(&router, "/mcp-admin", "list_channels", json!({})).await;
    assert_eq!(refused["error"]["code"], "internal");
}

#[tokio::test]
async fn register_and_reclaim_act_in_the_swarm_identify_names() {
    let rules = rules().await;
    let other = SwarmId::new("sw_other");
    let router = endpoints(
        &rules,
        Arc::new(Elsewhere::new(other.clone(), true)),
        Some(Principal::Anyone),
    );
    let theirs = rules.in_swarm(other);

    let made = call(&router, "/mcp", "register", json!({})).await;
    let token = made["token"].as_str().expect("a token");
    assert!(theirs.authenticate(Some(token)).await.is_ok());
    assert_eq!(
        rules
            .authenticate(Some(token))
            .await
            .expect_err("not home")
            .code,
        Code::Unauthenticated
    );

    let back = call(
        &router,
        "/mcp",
        "reclaim",
        json!({ "handle": made["handle"], "recovery_code": made["recovery_code"] }),
    )
    .await;
    let token = back["token"]
        .as_str()
        .unwrap_or_else(|| panic!("no token in {back}"));
    assert!(theirs.authenticate(Some(token)).await.is_ok());
    assert_eq!(
        rules
            .authenticate(Some(token))
            .await
            .expect_err("not home")
            .code,
        Code::Unauthenticated
    );
}

#[tokio::test]
async fn a_missing_principal_is_reported_to_the_injected_log() {
    let rules = rules().await;
    let log = Arc::new(CapturedLog::default());
    let router = endpoints_with_log(&rules, Arc::new(KeyMode::new(None)), None, log.clone());
    let reply = call(&router, "/mcp", "register", json!({})).await;
    assert!(
        reply
            .to_string()
            .contains("the server could not tell who is calling"),
        "{reply}"
    );
    let entries = log.entries();
    let entry = entries
        .iter()
        .find(|entry| entry.message == "a call reached the endpoint without admission's principal")
        .expect("admission failure logged");
    assert_eq!(entry.level, Level::Error);
    assert_eq!(entry.target, "kkt_mcp");
    assert!(entry.fields.is_empty());
    let failed = entries
        .iter()
        .find(|entry| entry.message == "tool call failed")
        .expect("tool failure logged");
    assert_eq!(failed.fields[0].0, "error");
    assert!(
        failed.fields[0]
            .1
            .contains("the server could not tell who is calling")
    );
}

#[tokio::test]
async fn register_and_list_lanes_ask_for_the_user_and_org_identify_names() {
    let rules = rules().await;
    let router = endpoints(
        &rules,
        Arc::new(Elsewhere {
            org: OrgId::new("org_none"),
            owner: UserId::new("user_none"),
            ..Elsewhere::new(SwarmId::main(), true)
        }),
        Some(Principal::Anyone),
    );
    let refused = call(&router, "/mcp", "register", json!({})).await;
    assert_eq!(refused["error"]["code"], "not_found", "{refused}");
    let refused = call(&router, "/mcp", "list_lanes", json!({})).await;
    assert_eq!(refused["error"]["code"], "not_found", "{refused}");

    let key_mode = endpoints(
        &rules,
        Arc::new(KeyMode::new(None)),
        Some(Principal::KeyHolder(ServerKey::Access)),
    );
    let listed = call(&key_mode, "/mcp", "list_lanes", json!({})).await;
    assert_eq!(listed["lanes"], json!([]), "{listed}");
}
