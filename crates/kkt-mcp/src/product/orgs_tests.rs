//! Both endpoints on a server with two orgs and three swarms, over HTTP and
//! the rules: `sw_main` and `sw_second` are in `org_main`, and `sw_other` is
//! in `org_other`. Each caller is told its own org's and owner's news and no
//! one else's, and an admin reaches the swarms of its own org by naming
//! them. A swarm or a thing it may not reach is answered as one that does
//! not exist.

use super::*;
use crate::mcp_transport::Transport;
use axum::body::Body;
use kkt_admission::{BearerToken, Principal};
use kkt_api_admin::{Orgs, Users, Via};
use kkt_api_agent::{Actor, Audit, OrgId, Permissions, UserId};
use kkt_api_operator::{ChangeLog, OrgAnnouncements};
use kkt_clock::Time;
use kkt_clock::testing::FixedClock;
use kkt_entropy::testing::SeqEntropy;
use kkt_hosts::AllowedHosts;
use kkt_identity::{Identify, Identifying, Tokens};
use kkt_log::testing::CapturedLog;
use kkt_rules::Rules;
use kkt_shutdown::Shutdown;
use serde_json::json;
use tower::ServiceExt;

const SWARMS: [&str; 3] = ["sw_main", "sw_second", "sw_other"];

/// The org `swarm` is in, if there is such a swarm.
fn org_of(swarm: &str) -> Option<&'static str> {
    match swarm {
        "sw_main" | "sw_second" => Some("org_main"),
        "sw_other" => Some("org_other"),
        _ => None,
    }
}

/// The user each swarm's agents register avatars for.
fn user_of(swarm: &str) -> &'static str {
    match swarm {
        "sw_main" => "user_main",
        "sw_second" => "user_second",
        _ => "user_other",
    }
}

fn operator_of(swarm: &str, scope: Scope) -> Operator {
    let permissions = Permissions::of(
        &[Permission::Read, Permission::Change],
        scope,
        UserId::new(user_of(swarm)),
        Some(SwarmId::new(swarm)),
    );
    Operator::new(permissions, Audit::AdminEndpoint { key_name: None })
}

/// Who a bearer is, read from its own words: `agents sw_main user_main`, or
/// `admin sw_main org`.
enum Caller {
    Agents { swarm: String, user: String },
    Admin { swarm: String, scope: Scope },
}

fn caller(principal: &Principal) -> kkt_api_agent::Result<Caller> {
    let unknown = || RuleError::new(Code::Unauthenticated, "no such credential");
    let Principal::Bearer(token) = principal else {
        return Err(unknown());
    };
    match token.expose().split(' ').collect::<Vec<_>>()[..] {
        ["agents", swarm, user] => Ok(Caller::Agents {
            swarm: swarm.into(),
            user: user.into(),
        }),
        ["admin", swarm, reach] => Ok(Caller::Admin {
            swarm: swarm.into(),
            scope: if reach == "org" {
                Scope::Org
            } else {
                Scope::Swarm
            },
        }),
        _ => Err(unknown()),
    }
}

fn agents(principal: &Principal) -> kkt_api_agent::Result<(String, String)> {
    match caller(principal)? {
        Caller::Agents { swarm, user } => Ok((swarm, user)),
        Caller::Admin { .. } => Err(RuleError::new(Code::Unauthenticated, "not agents")),
    }
}

/// The admin `principal` in `swarm`, or in its own.
fn admin(
    principal: &Principal,
    swarm: Option<&SwarmId>,
) -> kkt_api_agent::Result<Identified<Operator>> {
    let Caller::Admin { swarm: own, scope } = caller(principal)? else {
        return Err(RuleError::new(Code::Unauthenticated, "not an admin"));
    };
    let wanted = swarm.map_or(own.as_str(), SwarmId::as_str);
    let reached = match scope {
        Scope::Swarm => wanted == own,
        Scope::Org | Scope::Server => org_of(wanted).is_some() && org_of(wanted) == org_of(&own),
    };
    if !reached {
        return Err(RuleError::new(Code::NotFound, "no such swarm"));
    }
    let permissions = Permissions::of(
        &[Permission::Read, Permission::Change],
        scope,
        UserId::new(user_of(&own)),
        Some(SwarmId::new(wanted)),
    );
    Ok(Identified {
        swarm: SwarmId::new(wanted),
        actor: Operator::new(permissions, Audit::AdminEndpoint { key_name: None }),
    })
}

struct Bearers;

impl Identify for Bearers {
    fn avatar<'a>(
        &'a self,
        tokens: &'a dyn Tokens,
        principal: &'a Principal,
        token: Option<&'a str>,
    ) -> Identifying<'a, Identified<Agent>> {
        Box::pin(async move {
            let swarm = SwarmId::new(agents(principal)?.0);
            let actor = tokens.authenticate(swarm.clone(), token).await?;
            Ok(Identified { swarm, actor })
        })
    }

    fn newcomer<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, SwarmId> {
        Box::pin(async move { agents(principal).map(|(swarm, _)| SwarmId::new(swarm)) })
    }

    fn org<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, OrgId> {
        Box::pin(async move {
            let (swarm, _) = agents(principal)?;
            let org = org_of(&swarm).ok_or_else(|| RuleError::new(Code::NotFound, "no org"))?;
            Ok(OrgId::new(org))
        })
    }

    fn newcomer_owner<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, UserId> {
        Box::pin(async move { agents(principal).map(|(_, user)| UserId::new(user)) })
    }

    fn operator<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, Identified<Operator>> {
        Box::pin(async move { admin(principal, None) })
    }

    fn operator_in<'a>(
        &'a self,
        principal: &'a Principal,
        swarm: SwarmId,
    ) -> Identifying<'a, Identified<Operator>> {
        Box::pin(async move { admin(principal, Some(&swarm)) })
    }

    fn operators_in<'a>(
        &'a self,
        principal: &'a Principal,
        swarms: &'a [SwarmId],
    ) -> Identifying<'a, Vec<Identified<Operator>>> {
        Box::pin(async move { swarms.iter().map(|s| admin(principal, Some(s))).collect() })
    }

    fn credential<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, Option<CredentialId>> {
        Box::pin(async move { caller(principal).map(|_| None) })
    }
}

struct Server {
    rules: Rules,
    router: Router,
}

impl Server {
    async fn new() -> Server {
        let clock = Arc::new(FixedClock::new(
            Time::from_parts(2026, 12, 16, 0, 0, 0).expect("a time"),
        ));
        let rules = kkt_rules::testing::memory(kkt_rules::testing::Memory::new(
            clock.clone(),
            Arc::new(SeqEntropy::new(1)),
        ))
        .await
        .expect("rules over a new database");
        let by = Actor::Operator(operator_of("sw_main", Scope::Server));
        let via = || Via("a test".into());
        Orgs::create_org(&rules, by.clone(), via(), OrgId::new("org_other"))
            .await
            .expect("the second org");
        for swarm in ["sw_second", "sw_other"] {
            let org = OrgId::new(org_of(swarm).expect("an org"));
            let (user, swarm) = (UserId::new(user_of(swarm)), SwarmId::new(swarm));
            Users::create_user(&rules, Some(by.clone()), via(), org, user, Some(swarm))
                .await
                .expect("a swarm and its user");
        }
        let transport = Transport::new(
            Vec::new(),
            &AllowedHosts::any(),
            crate::Settings::DEFAULT,
            &Shutdown::new(),
        );
        let (fmt, log) = (
            Formatter::new(20_000, clock, "test"),
            Arc::new(CapturedLog::default()),
        );
        let mcp = crate::endpoint_for_product(
            Arc::new(rules.clone()),
            Arc::new(Bearers),
            log.clone(),
            fmt.clone(),
            "".into(),
            "test",
            &transport,
            "https://kkt.example/agents".into(),
            Vec::new(),
        )
        .expect("the agents' endpoint");
        let mcp_admin = crate::admin_endpoint_for_product(
            Arc::new(rules.clone()),
            Arc::new(Bearers),
            log,
            fmt,
            "test",
            &transport,
            "https://kkt.example/admin".into(),
            "The swarm.".into(),
            Vec::new(),
        )
        .expect("the admins' endpoint");
        Server {
            rules,
            router: mcp.merge(mcp_admin),
        }
    }

    async fn post(&self, path: &str, bearer: &str, method: &str, params: Value) -> Reply {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let mut request = Request::post(path)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(Body::from(body.to_string()))
            .expect("a request");
        request
            .extensions_mut()
            .insert(Principal::Bearer(BearerToken::new(bearer)));
        let response = self.router.clone().oneshot(request).await;
        let response = response.expect("a response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await;
        Reply {
            status,
            body: String::from_utf8(bytes.expect("a body").to_vec()).expect("text"),
        }
    }

    /// Calls an agents' tool as an agent of `swarm`, for the user its
    /// agents have.
    async fn agent(&self, swarm: &str, tool: &str, arguments: Value) -> Reply {
        let bearer = format!("agents {swarm} {}", user_of(swarm));
        self.agent_as(&bearer, tool, arguments).await
    }

    async fn agent_as(&self, bearer: &str, tool: &str, arguments: Value) -> Reply {
        let params = json!({ "name": tool, "arguments": arguments });
        self.post("/mcp", bearer, "tools/call", params).await
    }

    /// Calls an admin tool as `sw_main`'s admin, who reaches `reach`.
    async fn admin(&self, reach: &str, tool: &str, arguments: Value) -> Reply {
        let params = json!({ "name": tool, "arguments": arguments });
        let bearer = format!("admin sw_main {reach}");
        self.post("/mcp-admin", &bearer, "tools/call", params).await
    }

    /// Saves news for the org of `swarm` and for its agents' user.
    async fn announce(&self, swarm: &str, org: &str, user: &str) {
        let rules = self.rules.in_swarm(SwarmId::new(swarm));
        let by = || Actor::Operator(operator_of(swarm, Scope::Org));
        OrgAnnouncements::save_org_announcement(&rules, by(), org.into())
            .await
            .expect("the org's news");
        let (via, whose) = (Via("a test".into()), UserId::new(user_of(swarm)));
        Users::save_user_announcement(&rules, by(), via, whose, user.into())
            .await
            .expect("the user's news");
    }

    /// How many changes the server has logged.
    async fn logged(&self) -> usize {
        let server = operator_of("sw_main", Scope::Server);
        let page = ChangeLog::changes(&self.rules, &server, Scope::Server, 100, None).await;
        page.expect("the log").items.len()
    }
}

struct Reply {
    status: StatusCode,
    body: String,
}

impl Reply {
    /// A tool's result: its text, and whether it is an error.
    fn result(&self) -> (String, bool) {
        assert_eq!(self.status, StatusCode::OK, "{}", self.body);
        let reply: Value = serde_json::from_str(&self.body).expect("JSON");
        let result = &reply["result"];
        let text = result["content"][0]["text"].as_str();
        let text = text.unwrap_or_else(|| panic!("no text in {reply}"));
        (text.into(), result["isError"] == true)
    }

    fn ok(&self) -> String {
        let (text, is_error) = self.result();
        assert!(!is_error, "{text}");
        text
    }

    /// The result of a call made with `format: "json"`.
    fn json(&self) -> Value {
        serde_json::from_str(&self.ok()).expect("a JSON result")
    }

    fn refused(&self, code: &str) -> String {
        let (text, is_error) = self.result();
        assert!(is_error && text.contains(code), "not {code}: {text}");
        text
    }
}

/// An avatar of `swarm`, with a channel of its own and a message in it.
struct Seeded {
    handle: String,
    token: String,
    recovery_code: String,
    channel: String,
    message: i64,
}

async fn seed(server: &Server, swarm: &str) -> Seeded {
    let word = |value: &Value| value.as_str().expect("text").to_string();
    let made = server
        .agent(swarm, "register", json!({ "format": "json" }))
        .await
        .json();
    let token = word(&made["token"]);
    let new = json!({
        "token": token, "name": format!("room-of-{swarm}"), "open": true, "format": "json"
    });
    let channel = server.agent(swarm, "create_channel", new).await.json();
    let channel = word(&channel["id"]);
    let mut message = 0;
    // Each swarm counts its own, so each gets a number the others lack.
    let many = SWARMS.iter().position(|s| *s == swarm).expect("a swarm") + 1;
    for _ in 0..many {
        let body = format!("words of {swarm}");
        let send = json!({ "token": token, "channel_id": channel, "body": body, "format": "json" });
        let sent = server.agent(swarm, "send", send).await.json();
        message = sent["message_id"].as_i64().expect("a number");
    }
    Seeded {
        handle: word(&made["handle"]),
        token,
        recovery_code: word(&made["recovery_code"]),
        channel,
        message,
    }
}

// ---- Announcements in the replies ----

/// The replies that carry announcements, in `format`, for `avatar` of
/// `swarm` and for a new one there.
async fn greetings(server: &Server, swarm: &str, avatar: &mut Seeded, format: &str) -> Vec<String> {
    let new = server
        .agent(swarm, "register", json!({ "format": format }))
        .await
        .ok();
    let whoami = json!({ "token": avatar.token, "format": format });
    let whoami = server.agent(swarm, "whoami", whoami).await.ok();
    let reclaim = json!({
        "handle": avatar.handle, "recovery_code": avatar.recovery_code, "format": format
    });
    let reclaimed = server.agent(swarm, "reclaim", reclaim).await.ok();
    avatar.token = token_in(&reclaimed);
    vec![new, whoami, reclaimed]
}

/// The token in a reply to `register` or `reclaim`, in either format.
fn token_in(reply: &str) -> String {
    match serde_json::from_str::<Value>(reply) {
        Ok(reply) => reply["token"].as_str().expect("a token").into(),
        Err(_) => {
            let token = reply.lines().find_map(|line| line.strip_prefix("token: "));
            token.expect("a token").into()
        }
    }
}

#[tokio::test]
async fn each_caller_is_told_its_own_orgs_and_owners_news_only() {
    let server = Server::new().await;
    let mut avatars = Vec::new();
    for swarm in SWARMS {
        avatars.push(seed(&server, swarm).await);
    }
    let said = |swarm: &str| {
        let org = if org_of(swarm) == Some("org_main") {
            "news-of-org-main"
        } else {
            "news-of-org-other"
        };
        [org.to_string(), format!("news-for-{}", user_of(swarm))]
    };
    // Before there is any, no reply says there could be.
    for (swarm, avatar) in SWARMS.iter().zip(&mut avatars) {
        for format in ["text", "json"] {
            for reply in greetings(&server, swarm, avatar, format).await {
                let reply = reply.to_lowercase();
                assert!(!reply.contains("org announcement"), "{swarm}: {reply}");
                assert!(!reply.contains("org_announcement"), "{swarm}: {reply}");
                assert!(!reply.contains("owner (version"), "{swarm}: {reply}");
                assert!(!reply.contains("user_announcement"), "{swarm}: {reply}");
            }
        }
    }

    // One org's news changes nothing for the other's agents.
    let whoami = async |avatars: &[Seeded]| {
        let token = json!({ "token": avatars[2].token });
        server.agent("sw_other", "whoami", token).await.ok()
    };
    let before = whoami(&avatars).await;
    for swarm in ["sw_main", "sw_second"] {
        let [org, user] = said(swarm);
        server.announce(swarm, &org, &user).await;
    }
    assert_eq!(whoami(&avatars).await, before);

    let [org, user] = said("sw_other");
    server.announce("sw_other", &org, &user).await;
    let all: Vec<String> = SWARMS.iter().flat_map(|swarm| said(swarm)).collect();
    for (swarm, avatar) in SWARMS.iter().zip(&mut avatars) {
        let own = said(swarm);
        for format in ["text", "json"] {
            for reply in greetings(&server, swarm, avatar, format).await {
                for news in &all {
                    assert_eq!(
                        reply.contains(news),
                        own.contains(news),
                        "{swarm}, {format}, {news}: {reply}"
                    );
                }
            }
        }
        // The org's versions are its own: org_main's news was saved twice,
        // once from each of its swarms.
        let whoami = json!({ "token": avatar.token, "format": "json" });
        let whoami = server.agent(swarm, "whoami", whoami).await.json();
        let versions = if *swarm == "sw_other" { 1 } else { 2 };
        assert_eq!(whoami["org_announcement"]["version"], versions, "{swarm}");
        assert_eq!(whoami["user_announcement"]["version"], 1, "{swarm}");
    }
}

/// An avatar's owner is who it was registered for, whoever holds it now.
#[tokio::test]
async fn an_avatar_is_told_its_owners_news_not_its_callers() {
    let server = Server::new().await;
    let avatar = seed(&server, "sw_main").await;
    server.announce("sw_main", "org", "for-the-owner").await;
    server.announce("sw_second", "org", "for-the-caller").await;

    // The second user's agents, let into the same swarm.
    let caller = "agents sw_main user_second";
    let reclaim = json!({ "handle": avatar.handle, "recovery_code": avatar.recovery_code });
    let reclaimed = server.agent_as(caller, "reclaim", reclaim).await.ok();
    let whoami = json!({ "token": token_in(&reclaimed) });
    let whoami = server.agent_as(caller, "whoami", whoami).await.ok();
    for reply in [reclaimed, whoami] {
        assert!(reply.contains("for-the-owner"), "{reply}");
        assert!(!reply.contains("for-the-caller"), "{reply}");
    }
    let new = server.agent_as(caller, "register", json!({})).await.ok();
    assert!(new.contains("for-the-caller"), "{new}");
    assert!(!new.contains("for-the-owner"), "{new}");
}

// ---- Naming a swarm ----

/// The admin tools that act in the swarm a call names, as the server lists
/// them.
async fn swarm_tools(server: &Server) -> Vec<String> {
    let reply = server
        .post("/mcp-admin", "admin sw_main org", "tools/list", json!({}))
        .await;
    let reply: Value = serde_json::from_str(&reply.body).expect("JSON");
    let tools = reply["result"]["tools"].as_array().expect("tools");
    let names = tools
        .iter()
        .filter(|tool| tool["inputSchema"]["properties"]["swarm"].is_object())
        .map(|tool| tool["name"].as_str().expect("a name").to_string());
    let names: Vec<_> = names.collect();
    assert!(names.len() > 20, "{names:?}");
    names
}

/// Arguments for any admin tool: in `swarm`, naming these things.
fn naming(swarm: &str, channel: &str, message: i64, handle: &str) -> Value {
    json!({
        "swarm": swarm, "channel_id": channel, "channel_ids": [channel],
        "message_id": message, "after_id": 0, "handle": handle, "handles": [handle],
        "agent": handle, "agents": [handle], "name": "a-name", "open": true,
        "purpose": "", "lane": "a-lane", "description": "A lane.",
        "text": "Words.", "idle_hours": 1, "format": "json",
    })
}

#[tokio::test]
async fn an_admin_naming_a_swarm_it_may_not_reach_learns_and_changes_nothing() {
    let server = Server::new().await;
    let other = seed(&server, "sw_other").await;
    let second = seed(&server, "sw_second").await;
    let logged = server.logged().await;
    for tool in swarm_tools(&server).await {
        for (reach, swarm, there) in [
            ("org", "sw_other", &other),
            ("swarm", "sw_other", &other),
            ("swarm", "sw_second", &second),
        ] {
            let call = |swarm| naming(swarm, &there.channel, there.message, &there.handle);
            let real = server.admin(reach, &tool, call(swarm)).await;
            let none = server.admin(reach, &tool, call("sw_none")).await;
            real.refused("not_found");
            assert_eq!(real.result(), none.result(), "{tool} in {swarm}");
        }
    }
    assert_eq!(server.logged().await, logged, "a refused call was logged");
}

/// In its own swarm, the things of another swarm, its own org's included,
/// are no more there than things that never were.
#[tokio::test]
async fn an_admin_naming_anothers_things_in_its_own_swarm_is_told_nothing() {
    let server = Server::new().await;
    seed(&server, "sw_main").await;
    let second = seed(&server, "sw_second").await;
    let other = seed(&server, "sw_other").await;
    for tool in swarm_tools(&server).await {
        // These name nothing but the swarm or the lane, or make something.
        if ["create_channel", "set_lane", "retire_lane"].contains(&tool.as_str()) {
            continue;
        }
        for there in [&second, &other] {
            let real = naming("sw_main", &there.channel, there.message, &there.handle);
            let none = naming("sw_main", "ch_none", 999, "no-one");
            let real = server.admin("org", &tool, real).await.result();
            let none = server.admin("org", &tool, none).await.result();
            let named = |text: &str| {
                text.replace(&there.channel, "ch_none")
                    .replace(&there.handle, "no-one")
                    .replace(&format!("message {}", there.message), "message 999")
            };
            assert_eq!((named(&real.0), real.1), none, "{tool}");
        }
    }
}

#[tokio::test]
async fn an_orgs_admin_acts_in_each_swarm_of_its_org_by_naming_it() {
    let server = Server::new().await;
    let mut seeded = Vec::new();
    for swarm in SWARMS {
        seeded.push(seed(&server, swarm).await);
    }
    for swarm in ["sw_main", "sw_second"] {
        let news = json!({ "swarm": swarm, "after_id": 0 });
        let news = server.admin("org", "new_messages", news).await.ok();
        for from in SWARMS {
            let words = news.contains(&format!("words of {from}"));
            assert_eq!(words, from == swarm, "{swarm}: {news}");
        }
    }

    // A change is made in the swarm named and in no other.
    let new = json!({ "swarm": "sw_second", "name": "by-the-admin", "open": true });
    server.admin("org", "create_channel", new).await.ok();
    for (swarm, there) in SWARMS.iter().zip(&seeded) {
        let list = json!({ "token": there.token });
        let list = server.agent(swarm, "list_channels", list).await.ok();
        assert_eq!(
            list.contains("by-the-admin"),
            *swarm == "sw_second",
            "{list}"
        );
    }

    // A lane is the org's, whichever of its swarms is named.
    let lane = json!({
        "swarm": "sw_second", "lane": "review", "description": "Reviews.", "text": "Review it."
    });
    server.admin("org", "set_lane", lane.clone()).await.ok();
    for swarm in SWARMS {
        let lanes = server.agent(swarm, "list_lanes", json!({})).await.ok();
        assert_eq!(lanes.contains("review"), swarm != "sw_other", "{lanes}");
    }

    // A swarm's admin reaches neither the lanes nor, with the org's, what
    // the whole server has.
    let mut own = lane;
    own["swarm"] = json!("sw_main");
    server
        .admin("swarm", "set_lane", own)
        .await
        .refused("unauthenticated");
    let words = json!({ "text": "Words." });
    server
        .admin("org", "set_server_announcement", words)
        .await
        .refused("unauthenticated");
}

// ---- A refusal that is not of the credential ----

/// A wrong avatar token, or a wrong recovery code, is a mistake in the
/// call's arguments. The credential is good, so the caller is not told to
/// sign in again; and another swarm's avatar is as unknown as none.
#[tokio::test]
async fn a_wrong_avatar_token_is_a_tool_error_under_a_good_credential() {
    let server = Server::new().await;
    let other = seed(&server, "sw_other").await;
    let mut refusals = Vec::new();
    for token in [json!(null), json!("act_none"), json!(other.token)] {
        let whoami = server
            .agent("sw_main", "whoami", json!({ "token": token }))
            .await;
        refusals.push(whoami.refused("unauthenticated"));
    }
    assert!(refusals.iter().all(|r| *r == refusals[0]), "{refusals:?}");
    let reclaim = |handle: &str, code: &str| json!({ "handle": handle, "recovery_code": code });
    let theirs = reclaim(&other.handle, &other.recovery_code);
    let theirs = server.agent("sw_main", "reclaim", theirs).await;
    let none = reclaim("no-one", "no-code");
    let none = server.agent("sw_main", "reclaim", none).await;
    assert_eq!(
        theirs.refused("unauthenticated"),
        none.refused("unauthenticated")
    );
}
