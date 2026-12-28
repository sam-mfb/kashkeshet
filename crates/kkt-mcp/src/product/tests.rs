//! Both endpoints as a product serves them, over HTTP, with the rules over a
//! database in memory and [`Access`], a made-up product's say on who may do
//! what, which a test changes while a call is under way.

use super::*;
use crate::mcp_transport::Transport;
use axum::body::Body;
use kkt_admission::{BearerToken, Principal};
use kkt_api_admin::{Orgs, Swarms, Users, Via};
use kkt_api_agent::{
    Actor, Audit, Channels, Messages, NewChannel, OrgId, Permissions, Refusal, UserId,
};
use kkt_api_operator::OrgAnnouncements;
use kkt_clock::Time;
use kkt_clock::testing::FixedClock;
use kkt_entropy::testing::SeqEntropy;
use kkt_hosts::AllowedHosts;
use kkt_identity::{Identify, Identifying, Tokens};
use kkt_log::testing::CapturedLog;
use kkt_rules::Rules;
use kkt_shutdown::Shutdown;
use serde_json::json;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use tower::ServiceExt;

const AGENT_METADATA: &str = "https://kkt.example/.well-known/agents";
const ADMIN_METADATA: &str = "https://kkt.example/.well-known/admin";
const SWARM_TEXT: &str = "The swarm, by the product's own name for it.";

fn main() -> SwarmId {
    SwarmId::main()
}

fn other() -> SwarmId {
    SwarmId::new("sw_other")
}

/// Who the one credential is good for now.
#[derive(Clone)]
struct Grant {
    /// Whether the credential is known at all.
    good: bool,
    /// The swarm its agent is in.
    agent_in: SwarmId,
    /// The avatar its agent is, by its token, whatever token a call gives.
    agent_is: Option<String>,
    /// The only token a call may give, refused without a lookup if another.
    only_token: Option<String>,
    /// Whether the questions that decide on a credential can be answered.
    known: bool,
    org: OrgId,
    /// Whether it may register or reclaim an avatar.
    newcomers: bool,
    /// Whether its user has a role as an operator.
    role: bool,
    /// A swarm every operator is said to act in, whichever was asked for.
    answers_in: Option<SwarmId>,
    /// A swarm its operator may do nothing in.
    powerless_in: Option<SwarmId>,
    user: UserId,
    /// The swarms its operator may act in, the first for a call that names
    /// none.
    operates: Vec<SwarmId>,
    permissions: Vec<Permission>,
    scope: Scope,
    /// Where its operator says it asks from.
    audit: Audit,
}

type Change = Box<dyn FnOnce(&mut Grant) + Send>;

/// A credential that is good only for an agent.
const AN_AGENTS: &str = "an-agents";
/// A credential that is good only for an operator.
const A_PERSONS: &str = "a-persons";

/// The product's access: what a credential is good for. `good` is good for
/// agents and operators alike.
struct Access {
    grant: Mutex<Grant>,
    /// Made right after so many more questions are answered.
    after: Mutex<Option<(usize, Change)>>,
    asked: Mutex<Vec<&'static str>>,
}

impl Access {
    fn new() -> Arc<Access> {
        Arc::new(Access {
            grant: Mutex::new(Grant {
                good: true,
                agent_in: main(),
                agent_is: None,
                only_token: None,
                known: true,
                org: OrgId::main(),
                newcomers: true,
                role: true,
                answers_in: None,
                powerless_in: None,
                user: UserId::main(),
                operates: vec![main(), other()],
                permissions: vec![Permission::Read, Permission::Change],
                scope: Scope::Server,
                audit: Audit::AdminEndpoint { key_name: None },
            }),
            after: Mutex::new(None),
            asked: Mutex::new(Vec::new()),
        })
    }

    fn change(&self, change: impl FnOnce(&mut Grant)) {
        change(&mut self.grant.lock().unwrap());
    }

    /// Makes `change` once `count` more questions are answered.
    fn change_after(&self, count: usize, change: impl FnOnce(&mut Grant) + Send + 'static) {
        *self.after.lock().unwrap() = Some((count, Box::new(change)));
    }

    /// Makes `change` between identifying the next tool call's caller and
    /// checking its result: the first question lets the request in, and the
    /// second says who calls.
    fn change_in_call(&self, change: impl FnOnce(&mut Grant) + Send + 'static) {
        self.change_after(2, change);
    }

    fn asked(&self) -> Vec<&'static str> {
        std::mem::take(&mut self.asked.lock().unwrap())
    }

    /// Waits until a call by an avatar has had its caller identified.
    async fn identified(&self) {
        while !self.asked.lock().unwrap().contains(&"avatar") {
            tokio::task::yield_now().await;
        }
    }

    /// The grant now, for the question `what`, if `principal` has it.
    fn ask(&self, what: &'static str, principal: &Principal) -> kkt_api_agent::Result<Grant> {
        self.asked.lock().unwrap().push(what);
        let grant = self.grant.lock().unwrap().clone();
        // Taken first: the change may itself ask for another.
        let after = self.after.lock().unwrap().take();
        match after {
            Some((1, change)) => self.change(change),
            Some((count, change)) => *self.after.lock().unwrap() = Some((count - 1, change)),
            None => {}
        }
        let for_operators = what.starts_with("operator");
        let good_for = |bearer: &str| match bearer {
            "good" => true,
            AN_AGENTS => !for_operators,
            A_PERSONS => for_operators,
            _ => false,
        };
        match principal {
            Principal::Bearer(token) if good_for(token.expose()) && grant.good => {}
            _ => return Err(RuleError::new(Code::Unauthenticated, "no such credential")),
        }
        if !grant.known && ["org", "operator"].contains(&what) {
            return Err(RuleError::new(Code::Internal, "the database is away"));
        }
        if for_operators && !grant.role {
            return Err(RuleError {
                refusal: Some(Refusal::LacksPermission(Permission::Read)),
                ..RuleError::new(Code::Unauthenticated, "you are no admin here")
            });
        }
        Ok(grant)
    }
}

impl Grant {
    fn operator_in(&self, swarm: &SwarmId) -> kkt_api_agent::Result<Identified<Operator>> {
        if !self.operates.contains(swarm) {
            return Err(RuleError::new(Code::NotFound, "no such swarm"));
        }
        let swarm = self.answers_in.as_ref().unwrap_or(swarm);
        let powerless = self.powerless_in.as_ref() == Some(swarm);
        let permissions = Permissions::of(
            if powerless { &[] } else { &self.permissions },
            self.scope,
            self.user.clone(),
            Some(swarm.clone()),
        );
        Ok(Identified {
            swarm: swarm.clone(),
            actor: Operator::new(permissions, self.audit.clone()),
        })
    }
}

impl Identify for Access {
    fn avatar<'a>(
        &'a self,
        tokens: &'a dyn Tokens,
        principal: &'a Principal,
        token: Option<&'a str>,
    ) -> Identifying<'a, Identified<Agent>> {
        Box::pin(async move {
            let grant = self.ask("avatar", principal)?;
            let swarm = grant.agent_in;
            if grant.only_token.is_some() && grant.only_token.as_deref() != token {
                return Err(RuleError::new(
                    Code::Unauthenticated,
                    "this token is not your avatar's",
                ));
            }
            let token = grant.agent_is.as_deref().or(token);
            let actor = tokens.authenticate(swarm.clone(), token).await?;
            Ok(Identified { swarm, actor })
        })
    }

    fn newcomer<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, SwarmId> {
        Box::pin(async move {
            let grant = self.ask("newcomer", principal)?;
            if grant.newcomers {
                Ok(grant.agent_in)
            } else {
                Err(RuleError::new(Code::Unauthenticated, "ask your admin"))
            }
        })
    }

    fn org<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, OrgId> {
        Box::pin(async move { Ok(self.ask("org", principal)?.org) })
    }

    fn newcomer_owner<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, UserId> {
        Box::pin(async move { Ok(self.ask("newcomer_owner", principal)?.user) })
    }

    fn operator<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, Identified<Operator>> {
        Box::pin(async move {
            let grant = self.ask("operator", principal)?;
            let home = grant.operates.first().cloned().unwrap_or_else(main);
            grant.operator_in(&home)
        })
    }

    fn operator_in<'a>(
        &'a self,
        principal: &'a Principal,
        swarm: SwarmId,
    ) -> Identifying<'a, Identified<Operator>> {
        Box::pin(async move { self.ask("operator_in", principal)?.operator_in(&swarm) })
    }

    fn operators_in<'a>(
        &'a self,
        principal: &'a Principal,
        swarms: &'a [SwarmId],
    ) -> Identifying<'a, Vec<Identified<Operator>>> {
        Box::pin(async move {
            let grant = self.ask("operators_in", principal)?;
            swarms
                .iter()
                .map(|swarm| grant.operator_in(swarm))
                .collect()
        })
    }

    fn credential<'a>(
        &'a self,
        _principal: &'a Principal,
    ) -> Identifying<'a, Option<CredentialId>> {
        Box::pin(async { Ok(Some(CredentialId("cred-1".into()))) })
    }
}

/// A handler made of a closure.
struct Does<F>(F);

impl<F> ToolHandler for Does<F>
where
    F: Fn(ToolCall<'_>) -> kkt_api_agent::Result<ToolOutput> + Send + Sync,
{
    fn call<'a>(&'a self, call: ToolCall<'a>) -> Answer<'a, ToolOutput> {
        Box::pin(async move { (self.0)(call) })
    }
}

fn tool<F>(name: &str, needs: Capability, does: F) -> ProductTool
where
    F: Fn(ToolCall<'_>) -> kkt_api_agent::Result<ToolOutput> + Send + Sync + 'static,
{
    let Value::Object(parameters) = json!({
        "colour": { "type": "string", "description": "A colour." },
    }) else {
        unreachable!("an object")
    };
    ProductTool {
        name: name.into(),
        description: format!("What {name} does."),
        parameters,
        required: Vec::new(),
        handler: Arc::new(Does(does)),
        needs,
    }
}

const READS_A_SWARM: Capability = Capability {
    permission: Permission::Read,
    level: Scope::Swarm,
    names_swarm: true,
};

const READS: Capability = Capability {
    names_swarm: false,
    ..READS_A_SWARM
};

fn says(text: &str) -> ToolOutput {
    ToolOutput {
        text: text.into(),
        json: json!({ "said": text }),
        swarms: Vec::new(),
    }
}

/// Says who called, with which arguments and credential.
fn echo(call: ToolCall<'_>) -> kkt_api_agent::Result<ToolOutput> {
    let who = match &call.caller {
        ToolCaller::Avatar(me) => format!("{} in {}", me.actor.handle, me.swarm.as_str()),
        ToolCaller::Operator(me) => {
            format!("{} in {}", me.actor.user().as_str(), me.swarm.as_str())
        }
    };
    let arguments = Value::Object(call.arguments.clone());
    let credential = call.credential.map_or("none".into(), |c| c.0);
    Ok(says(&format!("{who}, {arguments}, {credential}")))
}

struct Product {
    db: kkt_rules::Db,
    rules: Rules,
    access: Arc<Access>,
    log: Arc<CapturedLog>,
    router: Router,
}

impl Product {
    async fn new() -> Product {
        Product::with(Vec::new(), |_| Vec::new()).await
    }

    /// The org's logged changes, newest first, as an operator of the whole
    /// server reads them (reading the log takes `Change`).
    async fn change_log(&self) -> Vec<kkt_api_operator::ChangeRecord> {
        let reader = Operator::new(
            Permissions::of(
                &[Permission::Read, Permission::Change],
                Scope::Server,
                UserId::new("user_reader"),
                Some(main()),
            ),
            Audit::WebPage,
        );
        kkt_api_operator::ChangeLog::changes(&self.rules, &reader, Scope::Org, 100, None)
            .await
            .expect("the log")
            .items
    }

    /// The product with `agents`' tools on `/mcp`, and on `/mcp-admin`
    /// those made over its access.
    async fn with(
        agents: Vec<ProductTool>,
        admin: impl FnOnce(&Arc<Access>) -> Vec<ProductTool>,
    ) -> Product {
        let clock = Arc::new(FixedClock::new(
            Time::from_parts(2026, 12, 16, 0, 0, 0).unwrap(),
        ));
        let db = kkt_rules::testing::database().expect("a new database");
        let memory = kkt_rules::testing::Memory::new(clock, Arc::new(SeqEntropy::new(1)));
        let rules = kkt_rules::testing::rules_on(db.clone(), memory)
            .await
            .expect("rules over a new database");
        Swarms::create_swarm(&rules, other())
            .await
            .expect("a second swarm");
        let access = Access::new();
        let log = Arc::new(CapturedLog::default());
        let router = router(&rules, &access, &log, agents, admin(&access)).expect("the tools");
        Product {
            db,
            rules,
            access,
            log,
            router,
        }
    }

    /// A new avatar in `swarm`, with an open channel of its own whose
    /// message says `body`: its token and the channel's ID.
    async fn seeded(&self, swarm: SwarmId, body: &str) -> (String, String) {
        let rules = self.rules.in_swarm(swarm);
        let token = rules.register().await.expect("an avatar").token;
        let me = rules.authenticate(Some(&token)).await.expect("itself");
        let new = NewChannel {
            name: format!("about {body}"),
            open: true,
            purpose: None,
            members: Vec::new(),
        };
        let channel = Channels::create_channel(&rules, &me, new)
            .await
            .expect("a channel");
        Messages::send(&rules, &me, channel.id.clone(), body.into())
            .await
            .expect("a message");
        (token, channel.id)
    }

    async fn post(&self, path: &str, bearer: &str, method: &str, params: Value) -> Reply {
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        self.send("POST", path, Some(bearer), body.to_string())
            .await
    }

    /// One HTTP request, as admission passes it on for `bearer`.
    async fn send(
        &self,
        verb: &str,
        path: &str,
        bearer: Option<&str>,
        request_body: String,
    ) -> Reply {
        let mut request = Request::builder()
            .method(verb)
            .uri(path)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(Body::from(request_body.clone()))
            .expect("a request");
        // What a request with metadata of its own is sent with.
        if serde_json::from_str::<Value>(&request_body)
            .is_ok_and(|body| body["params"]["_meta"].is_object())
        {
            let headers = request.headers_mut();
            headers.insert("mcp-protocol-version", HeaderValue::from_static(NEWEST));
            headers.insert("mcp-method", HeaderValue::from_static("server/discover"));
        }
        if let Some(bearer) = bearer {
            request
                .extensions_mut()
                .insert(Principal::Bearer(BearerToken::new(bearer)));
        }
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("a response");
        let status = response.status();
        let challenge = response
            .headers()
            .get(WWW_AUTHENTICATE)
            .map(|value| value.to_str().expect("text").to_string());
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("a body");
        Reply {
            status,
            challenge,
            body: String::from_utf8(bytes.to_vec()).expect("text"),
        }
    }

    async fn call(&self, path: &str, tool: &str, arguments: Value) -> Reply {
        let params = json!({ "name": tool, "arguments": arguments });
        self.post(path, "good", "tools/call", params).await
    }

    async fn agent(&self, tool: &str, arguments: Value) -> Reply {
        self.call("/mcp", tool, arguments).await
    }

    async fn admin(&self, tool: &str, arguments: Value) -> Reply {
        self.call("/mcp-admin", tool, arguments).await
    }

    async fn tools(&self, path: &str) -> Vec<Value> {
        let reply = self.post(path, "good", "tools/list", json!({})).await;
        let tools = reply.json()["result"]["tools"].clone();
        tools.as_array().expect("a list of tools").clone()
    }
}

fn router(
    rules: &Rules,
    access: &Arc<Access>,
    log: &Arc<CapturedLog>,
    agents: Vec<ProductTool>,
    admin: Vec<ProductTool>,
) -> Result<Router, ToolRefused> {
    let fmt = Formatter::new(4_000, Arc::new(FixedClock::new(Time::UNIX_EPOCH)), "test");
    let transport = Transport::new(
        Vec::new(),
        &AllowedHosts::any(),
        crate::Settings::DEFAULT,
        &Shutdown::new(),
    );
    let mcp = crate::endpoint_for_product(
        Arc::new(rules.clone()),
        access.clone(),
        log.clone(),
        fmt.clone(),
        "The product's own words.".into(),
        "test",
        &transport,
        AGENT_METADATA.into(),
        agents,
    )?;
    let mcp_admin = crate::admin_endpoint_for_product(
        Arc::new(rules.clone()),
        access.clone(),
        log.clone(),
        fmt,
        "test",
        &transport,
        ADMIN_METADATA.into(),
        SWARM_TEXT.into(),
        admin,
    )?;
    Ok(mcp.merge(mcp_admin))
}

struct Reply {
    status: StatusCode,
    challenge: Option<String>,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        assert_eq!(self.status, StatusCode::OK, "{}", self.body);
        serde_json::from_str(&self.body).expect("one JSON body")
    }

    /// The text of a tool's result.
    fn text(&self) -> String {
        let reply = self.json();
        let text = reply["result"]["content"][0]["text"].as_str();
        text.unwrap_or_else(|| panic!("no text in {reply}")).into()
    }

    /// The tool error this is, checked to be one.
    fn refused(&self, code: &str) -> String {
        let text = self.text();
        assert!(text.starts_with(&format!("error: {code}: ")), "{text}");
        assert_eq!(self.json()["result"]["isError"], true);
        text
    }

    /// Checks that this is the 401 that names `metadata` and says nothing
    /// else.
    fn challenged(&self, metadata: &str) {
        assert_eq!(self.status, StatusCode::UNAUTHORIZED, "{}", self.body);
        assert_eq!(self.challenge, Some(bearer_challenge(metadata)));
        assert_eq!(self.body, "this credential is not valid; sign in again");
    }
}

fn names(tools: &[Value]) -> Vec<&str> {
    tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect()
}

fn named<'a>(tools: &'a [Value], name: &str) -> &'a Value {
    let found = tools.iter().find(|tool| tool["name"] == name);
    found.unwrap_or_else(|| panic!("no {name}"))
}

// ---- What is offered ----

#[tokio::test]
async fn the_agents_endpoint_lists_kkts_tools_then_the_products() {
    let product = Product::with(
        vec![tool("zebra", READS, echo), tool("aardvark", READS, echo)],
        |_| Vec::new(),
    )
    .await;
    let tools = product.tools("/mcp").await;
    let mut expected: Vec<String> = crate::tools(&product.rules.limits())
        .list_all()
        .into_iter()
        .map(|tool| tool.name.to_string())
        .filter(|name| name != "unregister")
        .collect();
    expected.extend(["zebra".to_string(), "aardvark".to_string()]);
    assert_eq!(names(&tools), expected);

    let schema = &named(&tools, "zebra")["inputSchema"];
    let properties = schema["properties"].as_object().expect("properties");
    let mut given: Vec<_> = properties.keys().map(String::as_str).collect();
    given.sort_unstable();
    assert_eq!(given, ["colour", "format", "token"]);
    assert_eq!(schema["required"].as_array().map(Vec::len).unwrap_or(0), 0);
    let whoami = &named(&tools, "whoami")["inputSchema"]["properties"];
    assert_eq!(properties["token"], whoami["token"]);
}

#[tokio::test]
async fn each_admin_tool_that_acts_in_a_swarm_requires_it_in_the_products_words() {
    let product = Product::with(Vec::new(), |_| {
        vec![
            tool("paint", READS_A_SWARM, echo),
            tool("my_swarms", READS, echo),
        ]
    })
    .await;
    let tools = product.tools("/mcp-admin").await;
    assert_eq!(
        names(&tools)[names(&tools).len() - 2..],
        ["paint", "my_swarms"]
    );
    let callers = [
        "get_server_announcement",
        "set_server_announcement",
        "my_swarms",
    ];
    for tool in &tools {
        let schema = &tool["inputSchema"];
        let name = tool["name"].as_str().expect("a name");
        let required = schema["required"].as_array().cloned().unwrap_or_default();
        if callers.contains(&name) {
            assert_eq!(schema["properties"]["swarm"], Value::Null, "{name}");
            assert!(!required.contains(&json!("swarm")), "{name}");
        } else {
            assert_eq!(schema["properties"]["swarm"]["description"], SWARM_TEXT);
            assert!(required.contains(&json!("swarm")), "{name}");
        }
    }
}

#[tokio::test]
async fn what_a_product_does_itself_is_not_offered_and_not_done() {
    let product = Product::new().await;
    let (token, _) = product.seeded(main(), "hello").await;
    let handle = product
        .rules
        .authenticate(Some(&token))
        .await
        .expect("it")
        .handle;

    let reply = product.agent("unregister", json!({ "token": token })).await;
    assert!(reply.body.contains("tool not found"), "{}", reply.body);
    for (tool, arguments) in [
        (
            "hide_agent",
            json!({ "swarm": "sw_main", "handle": handle }),
        ),
        (
            "hide_stale_agents",
            json!({ "swarm": "sw_main", "handles": [handle], "idle_hours": 1 }),
        ),
    ] {
        let reply = product.admin(tool, arguments).await;
        assert!(reply.body.contains("tool not found"), "{}", reply.body);
    }
    assert!(product.rules.authenticate(Some(&token)).await.is_ok());

    let kkts = crate::mcp_admin::tools(&product.rules.limits()).list_all();
    let left_out: Vec<_> = kkts
        .iter()
        .map(|tool| tool.name.as_ref())
        .filter(|name| !admin::testing::offered(name))
        .collect();
    assert_eq!(left_out, ["hide_agent", "hide_stale_agents"]);
}

#[tokio::test]
async fn a_clash_of_names_or_parameters_is_refused_when_the_endpoint_is_built() {
    let product = Product::new().await;
    let build = |agents, admin| {
        router(&product.rules, &product.access, &product.log, agents, admin).map(drop)
    };
    let duplicate = |name: &str| Err(ToolRefused::Duplicate(name.into()));
    let one = |name| vec![tool(name, READS, echo)];
    assert_eq!(build(one("send"), Vec::new()), duplicate("send"));
    // Even a tool of kkt's that is not offered here keeps its name.
    assert_eq!(
        build(one("unregister"), Vec::new()),
        duplicate("unregister")
    );
    assert_eq!(
        build(Vec::new(), one("hide_agent")),
        duplicate("hide_agent")
    );
    let twice = vec![tool("paint", READS, echo), tool("paint", READS, echo)];
    assert_eq!(build(twice, Vec::new()), duplicate("paint"));

    let declares = |parameter: &str| {
        let mut tool = tool("paint", READS, echo);
        tool.parameters.insert(parameter.into(), json!({}));
        vec![tool]
    };
    let reserved = |parameter: &str| {
        Err(ToolRefused::Reserved {
            tool: "paint".into(),
            parameter: parameter.into(),
        })
    };
    for parameter in ["token", "format"] {
        assert_eq!(build(declares(parameter), Vec::new()), reserved(parameter));
        assert_eq!(build(Vec::new(), declares(parameter)), reserved(parameter));
    }
    assert_eq!(build(Vec::new(), declares("swarm")), reserved("swarm"));
    assert_eq!(build(declares("swarm"), Vec::new()), Ok(()));

    let requires = |parameter: &str| {
        let mut tool = tool("paint", READS, echo);
        tool.required.push(parameter.into());
        vec![tool]
    };
    // One the endpoint adds is not the tool's to require.
    for parameter in ["shade", "token"] {
        let undeclared = Err(ToolRefused::Undeclared {
            tool: "paint".into(),
            parameter: parameter.into(),
        });
        assert_eq!(build(requires(parameter), Vec::new()), undeclared);
        assert_eq!(build(Vec::new(), requires(parameter)), undeclared);
    }
}

#[tokio::test]
async fn a_required_parameter_is_listed_and_a_call_without_it_does_not_reach_the_tool() {
    let ran = Arc::new(AtomicUsize::new(0));
    let paint = || {
        let ran = ran.clone();
        let mut tool = tool("paint", READS_A_SWARM, move |_| {
            ran.fetch_add(1, Ordering::Relaxed);
            Ok(says("painted"))
        });
        for name in ["colour", "shade"] {
            tool.parameters
                .insert(name.into(), json!({ "type": "string" }));
        }
        tool.required = vec!["colour".into(), "colour".into()];
        tool
    };
    let product = Product::with(vec![paint()], |_| vec![paint()]).await;
    let (token, _) = product.seeded(main(), "apples").await;
    for (path, required) in [
        ("/mcp", json!(["colour"])),
        ("/mcp-admin", json!(["swarm", "colour"])),
    ] {
        let tools = product.tools(path).await;
        let listed = tools.iter().find(|tool| tool["name"] == "paint");
        let schema = &listed.expect("listed")["inputSchema"];
        assert_eq!(schema["required"], required, "{path}");

        let mut arguments = match path {
            "/mcp" => json!({ "token": token, "shade": "dark" }),
            _ => json!({ "swarm": "sw_main", "shade": "dark" }),
        };
        let before = ran.load(Ordering::Relaxed);
        let reply = product.call(path, "paint", arguments.clone()).await;
        assert!(reply.refused("invalid_argument").contains("`colour`"));
        assert_eq!(ran.load(Ordering::Relaxed), before, "{path}: it ran");

        arguments["colour"] = json!("red");
        let reply = product.call(path, "paint", arguments).await;
        assert_eq!(reply.text(), "painted");
    }
}

// ---- Wording ----

#[tokio::test]
async fn connecting_gives_the_several_swarm_words_then_the_products() {
    let product = Product::new().await;
    let hello = json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": { "name": "test", "version": "1" },
    });
    let agent = product
        .post("/mcp", "good", "initialize", hello.clone())
        .await;
    let said = agent.json()["result"]["instructions"]
        .as_str()
        .expect("text")
        .to_string();
    assert!(
        said.contains("Message IDs count up within your swarm"),
        "{said}"
    );
    assert!(said.ends_with("\n\nThe product's own words."), "{said}");
    let admin = product
        .post("/mcp-admin", "good", "initialize", hello)
        .await;
    let said = admin.json()["result"]["instructions"]
        .as_str()
        .expect("text")
        .to_string();
    assert!(
        said.contains("Message IDs count up within one swarm"),
        "{said}"
    );
}

#[tokio::test]
async fn nothing_a_product_is_told_names_a_tool_it_does_not_have_or_one_server_wide_id() {
    let product = Product::new().await;
    for (path, instructions) in [
        ("/mcp", include_str!("../../agent-instructions-product.md")),
        (
            "/mcp-admin",
            include_str!("../../admin-instructions-product.md"),
        ),
    ] {
        let listed = json!(product.tools(path).await).to_string();
        for text in [instructions, listed.as_str()] {
            for gone in [
                "`unregister`",
                "`hide_agent`",
                "`hide_stale_agents`",
                "--admin",
                "unique across the server",
                "on the server: open",
            ] {
                assert!(!text.contains(gone), "{path} says {gone}");
            }
        }
    }
}

#[test]
fn every_text_given_instead_is_for_a_tool_and_parameters_there_are() {
    for (instead, texts) in [
        (tool_texts::AGENT_PRODUCT, tool_texts::AGENT),
        (tool_texts::ADMIN_PRODUCT, tool_texts::ADMIN),
    ] {
        for tool in instead {
            let own = tool_texts::find(texts, tool.name);
            let own = own.unwrap_or_else(|| panic!("no tool {}", tool.name));
            for (parameter, _) in tool.parameters {
                assert!(
                    own.parameter(parameter).is_some(),
                    "{} {parameter}",
                    tool.name
                );
            }
        }
    }
}

use crate::tool_text as tool_texts;

#[test]
fn a_challenge_is_always_a_header_and_never_ends_its_quotes_early() {
    assert_eq!(
        bearer_challenge("https://kkt.example/x?y=1"),
        "Bearer resource_metadata=\"https://kkt.example/x?y=1\""
    );
    let odd = bearer_challenge("https://kkt.example/\"a b\\\n\u{e9}");
    assert_eq!(
        odd,
        "Bearer resource_metadata=\"https://kkt.example/%22a%20b%5C%0A%C3%A9\""
    );
    assert!(HeaderValue::from_str(&odd).is_ok());
}

#[tokio::test]
async fn replies_carry_the_orgs_and_the_owners_announcements() {
    let product = Product::new().await;
    let me = Actor::Operator(
        product
            .access
            .grant
            .lock()
            .unwrap()
            .operator_in(&main())
            .expect("an operator")
            .actor,
    );
    let none = product
        .agent("register", json!({ "format": "json" }))
        .await
        .text();
    assert!(!none.contains("org_announcement") && !none.contains("user_announcement"));

    OrgAnnouncements::save_org_announcement(&product.rules, me.clone(), "Org news.".into())
        .await
        .expect("saved");
    let via = Via("a test".into());
    Users::save_user_announcement(&product.rules, me, via, UserId::main(), "Your news.".into())
        .await
        .expect("saved");
    let made = product
        .agent("register", json!({ "format": "json" }))
        .await
        .text();
    let made: Value = serde_json::from_str(&made).expect("JSON");
    assert_eq!(made["org_announcement"]["text"], "Org news.");
    assert_eq!(made["user_announcement"]["text"], "Your news.");

    let reclaim = json!({ "handle": made["handle"], "recovery_code": made["recovery_code"] });
    let reclaimed = product.agent("reclaim", reclaim).await.text();
    let token = reclaimed
        .lines()
        .find_map(|line| line.strip_prefix("token: "))
        .expect("a token");
    let whoami = product
        .agent("whoami", json!({ "token": token }))
        .await
        .text();
    for said in [&reclaimed, &whoami] {
        assert!(
            said.contains("Org announcement (version 1):\nOrg news."),
            "{said}"
        );
        assert!(said.contains("owner (version 1):\nYour news."), "{said}");
    }
}

// ---- Product tools ----

#[tokio::test]
async fn a_products_tool_gets_the_avatar_its_own_arguments_and_the_credential() {
    let product = Product::with(vec![tool("paint", READS, echo)], |_| Vec::new()).await;
    let (token, _) = product.seeded(main(), "hello").await;
    let handle = product
        .rules
        .authenticate(Some(&token))
        .await
        .expect("it")
        .handle;
    let expected = format!("{handle} in sw_main, {{\"colour\":\"red\"}}, cred-1");
    let arguments = json!({ "token": token, "colour": "red" });
    assert_eq!(
        product.agent("paint", arguments.clone()).await.text(),
        expected
    );
    let mut as_json = arguments;
    as_json["format"] = json!("json");
    let said = product.agent("paint", as_json.clone()).await.text();
    assert_eq!(said, json!({ "said": expected }).to_string());
    as_json["format"] = json!("xml");
    product
        .agent("paint", as_json)
        .await
        .refused("invalid_argument");
}

#[tokio::test]
async fn a_products_admin_tool_acts_in_the_swarm_named_or_as_the_caller() {
    let product = Product::with(Vec::new(), |_| {
        vec![tool("paint", READS_A_SWARM, echo), tool("me", READS, echo)]
    })
    .await;
    let there = product.admin("paint", json!({ "swarm": "sw_other" })).await;
    assert_eq!(there.text(), "user_main in sw_other, {}, cred-1");
    assert_eq!(
        product.admin("me", json!({})).await.text(),
        "user_main in sw_main, {}, cred-1"
    );
    for (tool, arguments) in [
        ("paint", json!({})),
        ("paint", json!({ "swarm": 7 })),
        ("me", json!({ "swarm": "sw_main" })),
    ] {
        product
            .admin(tool, arguments)
            .await
            .refused("invalid_argument");
    }
    product
        .admin("paint", json!({ "swarm": "sw_none" }))
        .await
        .refused("not_found");
}

#[tokio::test]
async fn a_products_admin_tool_does_not_run_for_an_operator_without_what_it_needs() {
    let needs = Capability {
        permission: Permission::Change,
        level: Scope::Org,
        names_swarm: true,
    };
    let ran = Arc::new(AtomicBool::new(false));
    let mark = ran.clone();
    let product = Product::with(Vec::new(), |_| {
        vec![tool("repaint", needs, move |_| {
            mark.store(true, Ordering::SeqCst);
            Ok(says("done"))
        })]
    })
    .await;
    let here = json!({ "swarm": "sw_main" });
    product.access.change(|grant| grant.scope = Scope::Swarm);
    product
        .admin("repaint", here.clone())
        .await
        .refused("unauthenticated");
    product.access.change(|grant| {
        grant.scope = Scope::Org;
        grant.permissions = vec![Permission::Read];
    });
    product
        .admin("repaint", here.clone())
        .await
        .refused("unauthenticated");
    assert!(!ran.load(Ordering::SeqCst));
    product
        .access
        .change(|grant| grant.permissions.push(Permission::Change));
    assert_eq!(product.admin("repaint", here).await.text(), "done");
}

#[tokio::test]
async fn a_result_too_large_is_refused_whole_and_logged() {
    let long = |call: ToolCall<'_>| {
        let just = says(&"x".repeat(4_000));
        let over = says(&"x".repeat(4_001));
        assert!(call.limit.fits(&just) != call.arguments.contains_key("json"));
        assert!(!call.limit.fits(&over));
        Ok(if call.arguments.contains_key("over") {
            over
        } else {
            just
        })
    };
    let product = Product::with(Vec::new(), |_| vec![tool("long", READS, long)]).await;
    assert_eq!(product.admin("long", json!({})).await.text().len(), 4_000);
    assert!(product.log.entries().is_empty());
    product
        .admin("long", json!({ "over": 1 }))
        .await
        .refused("internal");
    // As JSON the same result is longer than its text.
    let as_json = json!({ "json": 1, "format": "json" });
    let reply = product.admin("long", as_json).await;
    assert!(reply.text().contains("\"internal\""), "{}", reply.body);
    assert_eq!(product.log.entries().len(), 2);
}

#[tokio::test]
async fn an_agents_tool_may_list_only_the_avatars_own_swarm() {
    let lists = |call: ToolCall<'_>| {
        let mut out = says("listed");
        out.swarms = vec![main()];
        if call.arguments.contains_key("more") {
            out.swarms.push(other());
        }
        Ok(out)
    };
    let product = Product::with(vec![tool("lists", READS, lists)], |_| Vec::new()).await;
    let (token, _) = product.seeded(main(), "hello").await;
    let own = product.agent("lists", json!({ "token": token })).await;
    assert_eq!(own.text(), "listed");
    let more = json!({ "token": token, "more": 1 });
    product.agent("lists", more).await.refused("internal");
}

// ---- kkt's tools in the swarm named ----

#[tokio::test]
async fn kkts_admin_tools_act_only_in_the_swarm_named() {
    let product = Product::new().await;
    product.seeded(main(), "apples").await;
    product.seeded(other(), "pears").await;
    for (swarm, shown, hidden) in [
        ("sw_main", "apples", "pears"),
        ("sw_other", "pears", "apples"),
    ] {
        for tool in ["list_channels", "new_messages"] {
            let said = product
                .admin(tool, json!({ "swarm": swarm, "after_id": 0 }))
                .await
                .text();
            assert!(said.contains(shown) && !said.contains(hidden), "{said}");
        }
    }
    let nowhere = product.admin("list_channels", json!({})).await;
    nowhere.refused("invalid_argument");
    let none = json!({ "swarm": "sw_none" });
    product
        .admin("list_channels", none)
        .await
        .refused("not_found");
    let anywhere = json!({ "swarm": "sw_main" });
    let reply = product.admin("get_server_announcement", anywhere).await;
    reply.refused("invalid_argument");
}

/// Each of kkt's admin tools works for an operator with just what the
/// endpoint checks for, so the check asks no less than the rules do.
#[tokio::test]
async fn each_admin_tool_needs_what_its_rule_asks_for() {
    let product = Product::new().await;
    let tools = product.tools("/mcp-admin").await;
    for tool in names(&tools) {
        let changes = !(tool.starts_with("list_") || tool.starts_with("get_"))
            && !["read", "activity", "new_messages", "recall"].contains(&tool);
        let scope = match tool {
            "list_lanes" | "get_lane" | "set_lane" | "retire_lane" => Scope::Org,
            "set_server_announcement" => Scope::Server,
            _ => Scope::Swarm,
        };
        let mut arguments = json!({
            "channel_id": "ch_none", "message_id": 1, "after_id": 0, "handle": "no-one",
            "name": "a-name", "open": true, "purpose": "", "lane": "a-lane",
            "description": "A lane.", "text": "Words.", "idle_hours": 1,
        });
        if !tool.ends_with("_server_announcement") {
            arguments["swarm"] = json!("sw_main");
        }
        // A change is read back for its reply, so it takes both.
        let just = if changes {
            vec![Permission::Read, Permission::Change]
        } else {
            vec![Permission::Read]
        };
        product.access.change(|grant| {
            grant.permissions.clone_from(&just);
            grant.scope = scope;
        });
        let reply = product.admin(tool, arguments.clone()).await.text();
        assert!(!reply.contains("this operator may not"), "{tool}: {reply}");

        product
            .access
            .change(|grant| grant.permissions = Vec::new());
        let reply = product.admin(tool, arguments.clone()).await;
        reply.refused("unauthenticated");
        let lower = match scope {
            Scope::Server => Scope::Org,
            Scope::Org => Scope::Swarm,
            Scope::Swarm => continue,
        };
        product.access.change(|grant| {
            grant.permissions = just;
            grant.scope = lower;
        });
        let reply = product.admin(tool, arguments).await;
        reply.refused("unauthenticated");
    }
}

// ---- A refused credential ----

/// The protocol version `server/discover` came with.
const NEWEST: &str = "2026-07-28";

fn hello() -> Value {
    json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": { "name": "test", "version": "1" },
    })
}

const BOTH: [(&str, &str, &str); 2] = [
    ("/mcp", AGENT_METADATA, "org"),
    ("/mcp-admin", ADMIN_METADATA, "operator"),
];

/// Whatever is sent with it, even what is no request at all, and after the
/// one question.
#[tokio::test]
async fn a_credential_not_known_is_challenged_whatever_it_sends() {
    let product = Product::with(vec![tool("paint", READS, echo)], |_| {
        vec![tool("paint", READS_A_SWARM, echo), tool("me", READS, echo)]
    })
    .await;
    let call = |tool: &str, arguments: Value| {
        (
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        )
    };
    let mut sent: Vec<(&str, Value)> = vec![
        ("initialize", hello()),
        ("no/such/method", json!({})),
        ("completion/complete", json!({})),
        ("prompts/get", json!({ "name": "x" })),
        ("resources/read", json!({ "uri": "x:y" })),
        ("logging/setLevel", json!({ "level": "info" })),
        call("list_channels", json!({ "swarm": "sw_main" })),
        call("list_channels", json!({})),
        call("list_channels", json!({ "swarm": 7 })),
        call("get_server_announcement", json!({ "swarm": "sw_main" })),
        call("paint", json!({})),
        call("me", json!({ "swarm": "sw_main" })),
        call("hide_agent", json!({})),
        call("no_such_tool", json!({})),
        call("list_lanes", json!({})),
        call("register", json!({})),
        call("reclaim", json!({})),
        call("whoami", json!({ "token": 7 })),
    ];
    for method in [
        "server/discover",
        "tools/list",
        "ping",
        "prompts/list",
        "resources/list",
        "resources/templates/list",
    ] {
        sent.push((method, json!({})));
    }
    for (path, metadata, question) in BOTH {
        for (method, params) in &sent {
            let reply = product.post(path, "unknown", method, params.clone()).await;
            reply.challenged(metadata);
            assert_eq!(product.access.asked(), [question], "{path} {method}");
        }
        let notice = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        for (verb, body) in [
            ("POST", notice.to_string()),
            ("POST", "not JSON".into()),
            ("GET", String::new()),
            ("DELETE", String::new()),
        ] {
            let reply = product.send(verb, path, Some("unknown"), body).await;
            reply.challenged(metadata);
            assert_eq!(product.access.asked(), [question], "{path} {verb}");
        }
    }
}

#[tokio::test]
async fn each_endpoint_challenges_a_credential_that_is_good_only_at_the_other() {
    let product = Product::new().await;
    let lanes = json!({ "name": "list_lanes", "arguments": { "swarm": "sw_main" } });
    for (path, metadata, theirs, others) in [
        ("/mcp", AGENT_METADATA, AN_AGENTS, A_PERSONS),
        ("/mcp-admin", ADMIN_METADATA, A_PERSONS, AN_AGENTS),
    ] {
        for (method, params) in [
            ("initialize", hello()),
            ("ping", json!({})),
            ("tools/list", json!({})),
            ("tools/call", lanes.clone()),
        ] {
            let reply = product.post(path, theirs, method, params.clone()).await;
            assert!(reply.json()["result"].is_object(), "{path} {method}");
            let reply = product.post(path, others, method, params).await;
            reply.challenged(metadata);
        }
    }
}

#[tokio::test]
async fn a_live_user_with_no_role_gets_a_tool_error_and_no_challenge() {
    let product = Product::new().await;
    product.seeded(main(), "apples").await;
    product.access.change(|grant| grant.role = false);
    for (tool, arguments) in [
        ("list_channels", json!({ "swarm": "sw_main" })),
        ("get_server_announcement", json!({})),
    ] {
        let reply = product.admin(tool, arguments).await;
        assert!(reply.refused("unauthenticated").contains("no admin here"));
    }
    let complete = json!({
        "ref": { "type": "ref/prompt", "name": "none" },
        "argument": { "name": "x", "value": "y" },
    });
    for (method, params) in [
        ("tools/list", json!({})),
        ("ping", json!({})),
        ("prompts/list", json!({})),
        ("resources/list", json!({})),
        ("resources/templates/list", json!({})),
        ("completion/complete", complete),
    ] {
        let reply = product.post("/mcp-admin", "good", method, params).await;
        assert_eq!(reply.challenge, None, "{method}");
        assert_eq!(
            reply.json()["error"]["message"],
            "you are no admin here",
            "{method}"
        );
    }

    // And when the role is lost during a call.
    product.access.change(|grant| grant.role = true);
    product.access.change_in_call(|grant| grant.role = false);
    let reply = product
        .admin("list_channels", json!({ "swarm": "sw_main" }))
        .await;
    assert!(!reply.refused("unauthenticated").contains("apples"));
    assert!(product.log.entries().is_empty());
}

/// `initialize` carries the server announcement, and the others the tools.
#[tokio::test]
async fn a_credential_revoked_while_a_reply_is_made_does_not_get_it() {
    let product = Product::new().await;
    let discover = json!({ "_meta": {
        "io.modelcontextprotocol/protocolVersion": NEWEST,
        "io.modelcontextprotocol/clientCapabilities": {},
    } });
    let complete = json!({
        "ref": { "type": "ref/prompt", "name": "none" },
        "argument": { "name": "x", "value": "y" },
    });
    for (path, metadata, question) in BOTH {
        for (method, params) in [
            ("initialize", hello()),
            ("server/discover", discover.clone()),
            ("tools/list", json!({})),
            ("ping", json!({})),
            ("prompts/list", json!({})),
            ("resources/list", json!({})),
            ("resources/templates/list", json!({})),
            ("completion/complete", complete.clone()),
        ] {
            let reply = product.post(path, "good", method, params.clone()).await;
            assert!(reply.json()["result"].is_object(), "{path} {method}");
            assert_eq!(product.access.asked(), [question, question]);

            product.access.change_after(1, |grant| grant.good = false);
            let reply = product.post(path, "good", method, params.clone()).await;
            reply.challenged(metadata);
            product.access.change(|grant| grant.good = true);

            product.access.change_after(1, |grant| grant.known = false);
            let reply = product.post(path, "good", method, params).await;
            assert_eq!(reply.json()["error"]["message"], UNCHECKED);
            product.access.change(|grant| grant.known = true);
            product.access.asked();
        }
    }
}

#[tokio::test]
async fn a_request_whose_credential_cannot_be_checked_fails_and_is_logged() {
    let product = Product::new().await;
    product.access.change(|grant| grant.known = false);
    for (path, _, _) in BOTH {
        let reply = product.post(path, "good", "ping", json!({})).await;
        assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!((reply.challenge, reply.body.as_str()), (None, UNCHECKED));
    }
    let logged = format!("{:?}", product.log.entries());
    assert_eq!(logged.matches("the database is away").count(), 2);

    // Nor is one that admission did not pass on, which is asked of no one.
    product.access.asked();
    let reply = product.send("POST", "/mcp", None, String::new()).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(product.access.asked().is_empty());
    assert_eq!(product.log.entries().len(), 3);
}

#[tokio::test]
async fn a_path_that_is_neither_endpoint_asks_nothing() {
    let product = Product::new().await;
    let reply = product
        .send("GET", "/elsewhere", Some("unknown"), String::new())
        .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert!(product.access.asked().is_empty());
}

/// A good credential may still not let its holder register or reclaim.
#[tokio::test]
async fn a_newcomer_refused_under_a_good_credential_gets_a_tool_error() {
    let product = Product::new().await;
    let reclaim = json!({ "handle": "no-one", "recovery_code": "no-code" });
    for (tool, arguments) in [("register", json!({})), ("reclaim", reclaim)] {
        product.access.change(|grant| grant.newcomers = false);
        let reply = product.agent(tool, arguments.clone()).await;
        assert!(reply.refused("unauthenticated").contains("ask your admin"));
        assert_eq!(reply.challenge, None);

        // The credential ends right after it is refused.
        product.access.change_in_call(|grant| grant.good = false);
        let reply = product.agent(tool, arguments).await;
        reply.challenged(AGENT_METADATA);
        product.access.change(|grant| grant.good = true);
    }
}

// ---- The check before a result is sent ----

#[tokio::test]
async fn a_credential_ended_during_a_call_is_challenged_and_the_result_dropped() {
    let product = Product::new().await;
    let (token, channel) = product.seeded(main(), "apples").await;
    let read = json!({ "token": token, "channel_id": channel, "swarm": "sw_main" });
    assert!(
        product
            .agent("read", read.clone())
            .await
            .text()
            .contains("apples")
    );
    for (path, metadata) in [("/mcp", AGENT_METADATA), ("/mcp-admin", ADMIN_METADATA)] {
        product.access.change(|grant| grant.good = true);
        product.access.change_in_call(|grant| grant.good = false);
        product
            .call(path, "read", read.clone())
            .await
            .challenged(metadata);
    }
    // So it is for the calls that come with no avatar, and for a refusal.
    for (tool, arguments) in [
        ("register", json!({})),
        ("list_lanes", json!({})),
        ("get_message", json!({ "token": token, "message_id": 99 })),
    ] {
        product.access.change(|grant| grant.good = true);
        product.access.change_in_call(|grant| grant.good = false);
        product
            .agent(tool, arguments)
            .await
            .challenged(AGENT_METADATA);
    }
}

#[tokio::test]
async fn a_message_sent_after_access_ended_is_not_given_to_a_wait() {
    let product = Product::new().await;
    let (token, channel) = product.seeded(main(), "apples").await;
    let wait = json!({ "token": token, "after_id": 1, "timeout_s": 5 });
    let rules = product.rules.clone();
    let late = async {
        product.access.identified().await;
        product.access.change(|grant| grant.good = false);
        let sender = rules.register().await.expect("another avatar").token;
        let sender = rules.authenticate(Some(&sender)).await.expect("itself");
        Channels::join_channel(&rules, &sender, channel.clone())
            .await
            .expect("joined");
        Messages::send(&rules, &sender, channel, "secret".into())
            .await
            .expect("sent");
    };
    let (reply, ()) = tokio::join!(product.agent("wait_for_messages", wait), late);
    reply.challenged(AGENT_METADATA);
}

/// Gives the avatar `was` a new token, so that its old one is no good.
async fn reclaimed(product: &Product, was: &kkt_api_agent::Registration) {
    let (handle, code) = (was.handle.clone(), was.recovery_code.clone());
    product
        .rules
        .reclaim(handle, code)
        .await
        .expect("reclaimed");
}

/// As a product does whose credential names the avatar itself.
#[tokio::test]
async fn a_token_refused_without_a_lookup_is_a_tool_error_too() {
    let product = Product::new().await;
    let (token, channel) = product.seeded(main(), "apples").await;
    let read = json!({ "channel_id": channel, "token": token });
    let mine_is = |only: &str| {
        let only = Some(only.to_string());
        product.access.change(|grant| grant.only_token = only);
    };
    mine_is("act_mine");
    let reply = product.agent("read", read.clone()).await;
    assert_eq!(reply.challenge, None);
    reply.refused("unauthenticated");

    // And at the check before the result is sent.
    mine_is(&token);
    product
        .access
        .change_in_call(|grant| grant.only_token = Some("act_mine".into()));
    let reply = product.agent("read", read).await;
    assert_eq!(reply.challenge, None);
    assert!(!reply.refused("unauthenticated").contains("apples"));
}

/// By then there is a refusal to give, so the caller gets that.
#[tokio::test]
async fn a_refusal_stands_if_the_credential_cannot_be_checked_after_it() {
    let product = Product::new().await;
    product.access.change_in_call(|grant| grant.known = false);
    let wrong = json!({ "token": "act_none" });
    let reply = product.agent("whoami", wrong).await;
    assert_eq!(reply.challenge, None);
    assert!(
        reply
            .refused("unauthenticated")
            .contains("missing or unknown token")
    );
    let logged = format!("{:?}", product.log.entries());
    assert!(logged.contains("could not check a caller"), "{logged}");
    assert!(logged.contains("the database is away"), "{logged}");
}

#[tokio::test]
async fn a_token_that_is_no_text_is_an_invalid_argument() {
    let product = Product::with(vec![tool("paint", READS, echo)], |_| Vec::new()).await;
    for tool in ["paint", "whoami"] {
        for token in [json!(7), json!(["act_x"]), json!(true)] {
            let reply = product.agent(tool, json!({ "token": token })).await;
            assert!(reply.refused("invalid_argument").contains("`token`"));
        }
        let none = product.agent(tool, json!({ "token": null })).await;
        none.refused("unauthenticated");
    }
}

#[tokio::test]
async fn kkts_tools_act_for_the_caller_the_result_is_checked_against() {
    let product = Product::new().await;
    let (token, _) = product.seeded(main(), "apples").await;
    product.agent("whoami", json!({ "token": token })).await;
    assert_eq!(product.access.asked(), ["org", "avatar", "avatar"]);
    product
        .admin("list_channels", json!({ "swarm": "sw_main" }))
        .await;
    assert_eq!(
        product.access.asked(),
        ["operator", "operator_in", "operator_in"]
    );
}

/// The avatar it comes to act for has the same handle, in another org.
#[tokio::test]
async fn a_credential_that_moves_to_a_namesake_in_another_org_gets_nothing() {
    let product = Product::new().await;
    let (org, user) = (OrgId::new("org_far"), UserId::new("user_far"));
    let far = SwarmId::new("sw_far");
    let via = || Via("a test".into());
    let server = Operator::new(
        Permissions::of(&[Permission::Change], Scope::Server, UserId::main(), None),
        Audit::WebPage,
    );
    Orgs::create_org(&product.rules, Actor::Operator(server), via(), org.clone())
        .await
        .expect("an org");
    Users::create_user(
        &product.rules,
        None,
        via(),
        org,
        user.clone(),
        Some(far.clone()),
    )
    .await
    .expect("its user and swarm");
    let mut tokens = Vec::new();
    for (swarm, owner) in [(main(), UserId::main()), (far.clone(), user)] {
        let made = product
            .rules
            .in_swarm(swarm)
            .register_owned(owner, None, Some("namesake".into()), None)
            .await;
        tokens.push(made.expect("an avatar").token);
    }
    let theirs = tokens.pop();
    let mine = json!({ "token": tokens.pop() });
    product.access.change_in_call(move |grant| {
        grant.agent_in = far;
        grant.agent_is = theirs;
    });
    let reply = product.agent("whoami", mine).await;
    assert!(!reply.refused("not_found").contains("namesake"));
}

#[tokio::test]
async fn what_comes_with_no_avatar_is_dropped_if_the_caller_changed() {
    let product = Product::new().await;
    // After both questions `register` starts from.
    product
        .access
        .change_after(3, |grant| grant.user = UserId::new("user_else"));
    let reply = product.agent("register", json!({})).await;
    let said = reply.refused("unauthenticated");
    assert!(said.contains("no longer acts") && !said.contains("token: "));
    product.access.change(|grant| grant.user = UserId::main());

    let made = product.rules.register().await.expect("an avatar");
    product
        .access
        .change_in_call(|grant| grant.agent_in = other());
    let reclaim = json!({ "handle": made.handle, "recovery_code": made.recovery_code });
    let reply = product.agent("reclaim", reclaim).await;
    assert!(!reply.refused("not_found").contains("token: "));

    product
        .access
        .change_in_call(|grant| grant.org = OrgId::new("org_far"));
    let reply = product.agent("list_lanes", json!({})).await;
    assert!(reply.refused("unauthenticated").contains("no longer acts"));
}

/// The old token is gone by then, so the new one must not be lost.
#[tokio::test]
async fn a_reclaim_gives_its_token_though_the_announcements_cannot_be_read() {
    let product = Product::new().await;
    let made = product.rules.register().await.expect("an avatar");
    kkt_rules::testing::fail_next_read(&product.db, "org_announcements").expect("a test database");
    let reclaim = json!({ "handle": made.handle, "recovery_code": made.recovery_code });
    let said = product.agent("reclaim", reclaim).await.text();
    let token = said.lines().find_map(|line| line.strip_prefix("token: "));
    let token = token.unwrap_or_else(|| panic!("no token in {said}"));
    assert!(product.rules.authenticate(Some(token)).await.is_ok());
    let logged = format!("{:?}", product.log.entries());
    assert!(logged.contains("failed on purpose"), "{logged}");
}

#[tokio::test]
async fn a_wait_whose_token_is_reclaimed_ends_with_a_tool_error() {
    let product = Product::new().await;
    let rules = product.rules.clone();
    let (sends, channel) = product.seeded(main(), "apples").await;
    let sender = rules.authenticate(Some(&sends)).await.expect("itself");
    let me = rules.register().await.expect("an avatar");
    let waiter = rules.authenticate(Some(&me.token)).await.expect("itself");
    Channels::join_channel(&rules, &waiter, channel.clone())
        .await
        .expect("joined");
    let wait = json!({ "token": me.token, "after_id": 1, "timeout_s": 5 });
    let late = async {
        product.access.identified().await;
        reclaimed(&product, &me).await;
        Messages::send(&rules, &sender, channel, "secret".into())
            .await
            .expect("sent");
    };
    let (reply, ()) = tokio::join!(product.agent("wait_for_messages", wait), late);
    assert_eq!(reply.challenge, None);
    assert!(!reply.refused("unauthenticated").contains("secret"));
}

/// Signing in again would not mend the `token` a call gives, so a wrong one
/// is the tool's own error, at the start and at the check before the result
/// is sent. With a credential that is not good, it is still a challenge.
#[tokio::test]
async fn a_wrong_avatar_token_is_a_tool_error_only_under_a_good_credential() {
    let product = Product::new().await;
    let (token, channel) = product.seeded(main(), "apples").await;
    let (elsewhere, _) = product.seeded(other(), "pears").await;
    let before = product.rules.register().await.expect("an avatar");
    reclaimed(&product, &before).await;
    let read = |token: Value| json!({ "channel_id": channel, "token": token });
    let mut said = Vec::new();
    for wrong in [
        json!(null),
        json!("act_none"),
        json!(elsewhere),
        json!(before.token),
    ] {
        let reply = product.agent("read", read(wrong.clone())).await;
        assert_eq!(reply.challenge, None);
        said.push(reply.refused("unauthenticated"));

        product.access.change(|grant| grant.good = false);
        let reply = product.agent("read", read(wrong)).await;
        reply.challenged(AGENT_METADATA);
        product.access.change(|grant| grant.good = true);
    }
    // In kkt's own words, which tell one kind from another no more than kkt
    // does.
    assert!(said[0].contains("missing or unknown token"), "{}", said[0]);
    assert!(said.iter().all(|one| *one == said[0]), "{said:?}");

    product.access.change(|grant| grant.good = false);
    let reply = product.agent("read", read(json!(token))).await;
    reply.challenged(AGENT_METADATA);
    product.access.change(|grant| grant.good = true);

    let reclaim = json!({ "handle": "no-one", "recovery_code": "no-code" });
    let reply = product.agent("reclaim", reclaim).await;
    assert_eq!(reply.challenge, None);
    reply.refused("unauthenticated");

    // The token is good when the call starts, and not when it ends.
    product
        .access
        .change_in_call(|grant| grant.agent_is = Some("act_none".into()));
    let reply = product.agent("read", read(json!(token))).await;
    assert_eq!(reply.challenge, None);
    assert!(!reply.refused("unauthenticated").contains("apples"));
}

/// The credential stays good and in the same swarm, but acts for another
/// avatar by the time the wait has its message.
#[tokio::test]
async fn a_wait_whose_credential_comes_to_act_for_another_avatar_gives_it_nothing() {
    let product = Product::new().await;
    let (token, channel) = product.seeded(main(), "apples").await;
    let rules = product.rules.clone();
    let someone = rules.register().await.expect("another avatar").token;
    let wait = json!({ "token": token, "after_id": 1, "timeout_s": 5 });
    let late = async {
        product.access.identified().await;
        let sender = rules.authenticate(Some(&someone)).await.expect("itself");
        product
            .access
            .change(|grant| grant.agent_is = Some(someone.clone()));
        Channels::join_channel(&rules, &sender, channel.clone())
            .await
            .expect("joined");
        Messages::send(&rules, &sender, channel, "secret".into())
            .await
            .expect("sent");
    };
    let (reply, ()) = tokio::join!(product.agent("wait_for_messages", wait), late);
    assert_eq!(reply.challenge, None);
    assert!(!reply.refused("unauthenticated").contains("secret"));
}

#[tokio::test]
async fn losing_the_swarm_a_call_is_for_drops_its_result_though_another_is_kept() {
    let product = Product::new().await;
    let (token, channel) = product.seeded(main(), "apples").await;
    let read = json!({ "token": token, "channel_id": channel, "swarm": "sw_main" });
    product
        .access
        .change_in_call(|grant| grant.operates = vec![other()]);
    let reply = product.admin("read", read.clone()).await;
    assert!(!reply.refused("not_found").contains("apples"));

    // An agent's credential that now lets it into another swarm only.
    product
        .access
        .change_in_call(|grant| grant.agent_in = other());
    let reply = product.agent("list_lanes", json!({})).await;
    assert_eq!(reply.status, StatusCode::OK);
    product.access.change(|grant| grant.agent_in = main());
    product
        .access
        .change_in_call(|grant| grant.agent_in = other());
    let reply = product.agent("register", json!({})).await;
    assert!(!reply.refused("not_found").contains("token: "));
}

#[tokio::test]
async fn losing_the_level_a_result_was_read_at_drops_it() {
    let product = Product::new().await;
    let lane = json!({
        "swarm": "sw_main", "lane": "tester", "description": "Tests.", "text": "Break it.",
    });
    assert!(
        product
            .admin("set_lane", lane.clone())
            .await
            .text()
            .contains("Break it.")
    );
    product
        .access
        .change_in_call(|grant| grant.scope = Scope::Swarm);
    let reply = product.admin("get_lane", lane).await;
    assert!(!reply.refused("unauthenticated").contains("Break it."));

    product.access.change(|grant| grant.scope = Scope::Server);
    product
        .access
        .change_in_call(|grant| grant.scope = Scope::Org);
    let text = json!({ "text": "News." });
    let reply = product.admin("set_server_announcement", text).await;
    assert!(!reply.refused("unauthenticated").contains("News."));
}

#[tokio::test]
async fn a_credential_that_becomes_another_users_gets_nothing_of_the_first() {
    let product = Product::new().await;
    let (_, channel) = product.seeded(main(), "apples").await;
    product
        .access
        .change_in_call(|grant| grant.user = UserId::new("user_else"));
    let read = json!({ "channel_id": channel, "swarm": "sw_main" });
    let reply = product.admin("read", read).await;
    assert!(!reply.refused("unauthenticated").contains("apples"));
}

/// Lists every swarm its caller operates in, as `my_swarms` might, and then
/// changes the caller's access to `then`.
fn lists_then(access: &Arc<Access>, then: Option<Vec<SwarmId>>) -> ProductTool {
    let access = access.clone();
    tool("my_swarms", READS, move |_| {
        let swarms = access.grant.lock().unwrap().operates.clone();
        let names: Vec<_> = swarms.iter().map(SwarmId::as_str).collect();
        let mut out = says(&names.join(" "));
        out.swarms = swarms.clone();
        if let Some(then) = &then {
            access.change(|grant| grant.operates = then.clone());
        }
        Ok(out)
    })
}

#[tokio::test]
async fn a_list_of_swarms_is_dropped_if_one_of_them_is_lost() {
    let product = Product::with(Vec::new(), |access| {
        vec![lists_then(access, Some(vec![main()]))]
    })
    .await;
    let reply = product.admin("my_swarms", json!({})).await;
    assert!(!reply.refused("not_found").contains("sw_other"));
    let reply = product.admin("my_swarms", json!({})).await;
    assert_eq!(reply.text(), "sw_main");
}

/// One swarm is lost, and then comes back as the other goes. Asked of one at
/// a time, each would be there when its turn came.
#[tokio::test]
async fn a_list_of_swarms_is_checked_in_one_read() {
    let product = Product::with(Vec::new(), |access| {
        vec![lists_then(access, Some(vec![main()]))]
    })
    .await;
    let access = product.access.clone();
    let check = {
        let access = access.clone();
        // After the caller is identified, and again after the next question.
        move |_: &mut Grant| access.change_after(1, |grant| grant.operates = vec![main()])
    };
    access.change_in_call(check);
    let reply = product.admin("my_swarms", json!({})).await;
    reply.refused("not_found");
    assert_eq!(
        access.asked(),
        ["operator", "operator", "operator", "operators_in"]
    );
}

/// An `Identify` that answers for another swarm than it was asked about is
/// not believed, at the start, at the check or for a list.
#[tokio::test]
async fn an_answer_for_another_swarm_than_the_one_named_is_refused() {
    let product = Product::with(Vec::new(), |access| vec![lists_then(access, None)]).await;
    product.seeded(main(), "apples").await;
    product.seeded(other(), "pears").await;
    let here = json!({ "swarm": "sw_main" });
    product
        .access
        .change(|grant| grant.answers_in = Some(other()));
    let reply = product.admin("list_channels", here.clone()).await;
    assert!(!reply.refused("not_found").contains("pears"));
    let reply = product.admin("my_swarms", json!({})).await;
    assert!(!reply.refused("not_found").contains("sw_main"));

    product.access.change(|grant| grant.answers_in = None);
    product
        .access
        .change_in_call(|grant| grant.answers_in = Some(other()));
    let reply = product.admin("list_channels", here).await;
    assert!(!reply.refused("not_found").contains("apples"));
}

#[tokio::test]
async fn a_list_of_swarms_is_dropped_if_its_caller_may_not_read_one() {
    let product = Product::with(Vec::new(), |access| vec![lists_then(access, None)]).await;
    product
        .access
        .change(|grant| grant.powerless_in = Some(other()));
    let reply = product.admin("my_swarms", json!({})).await;
    assert!(!reply.refused("unauthenticated").contains("sw_other"));
}

#[tokio::test]
async fn losing_the_permission_a_change_needs_drops_its_result() {
    let product = Product::new().await;
    product
        .access
        .change_in_call(|grant| grant.permissions = vec![Permission::Read]);
    let lane = json!({
        "swarm": "sw_main", "lane": "tester", "description": "Tests.", "text": "Break it.",
    });
    let reply = product.admin("set_lane", lane).await;
    assert!(!reply.refused("unauthenticated").contains("Break it."));
}

#[tokio::test]
async fn whoami_says_whose_announcements_it_gives() {
    let product = Product::new().await;
    let tools = product.tools("/mcp").await;
    let said = named(&tools, "whoami")["description"]
        .as_str()
        .expect("text");
    assert!(said.contains("your org's and your avatar's owner's"));
}

/// The grant of a product's operator at the admin endpoint, as a product
/// gives it: its audit names the same user as its permissions.
fn product_admin(grant: &mut Grant) {
    grant.audit = Audit::ProductAdmin {
        user: grant.user.clone(),
    };
}

#[tokio::test]
async fn a_product_admin_is_the_author_of_the_lanes_it_saves_and_retires() {
    let product = Product::new().await;
    product.access.change(product_admin);
    let lane = json!({
        "swarm": "sw_main", "lane": "tester", "description": "Tests.", "text": "Break it.",
        "format": "json",
    });
    product.admin("set_lane", lane.clone()).await.text();
    let got: Value =
        serde_json::from_str(&product.admin("get_lane", lane.clone()).await.text()).expect("json");
    assert_eq!(got["saved_by_admin"], "user_main", "{got}");
    product.admin("retire_lane", lane.clone()).await.text();
    let got: Value =
        serde_json::from_str(&product.admin("get_lane", lane).await.text()).expect("json");
    assert_eq!(got["retired_by_admin"], "user_main", "{got}");
}

#[tokio::test]
async fn a_product_admin_refused_a_change_gets_the_rules_words() {
    let product = Product::new().await;
    product.access.change(|grant| {
        product_admin(grant);
        grant.permissions = vec![Permission::Read];
    });
    let lane = json!({
        "swarm": "sw_main", "lane": "tester", "description": "Tests.", "text": "Break it.",
    });
    let text = product
        .admin("set_lane", lane)
        .await
        .refused("unauthenticated");
    assert!(!text.contains("kkt key create"), "{text}");
    assert!(!text.contains("admin key"), "{text}");
}

#[tokio::test]
async fn a_product_admins_changes_are_logged_with_its_user_at_the_admin_endpoint() {
    let product = Product::new().await;
    product.access.change(product_admin);
    let lane = json!({
        "swarm": "sw_main", "lane": "tester", "description": "Tests.", "text": "Break it.",
    });
    product.admin("set_lane", lane).await.text();
    let log = product.change_log().await;
    let saved = log
        .iter()
        .find(|record| record.subject == "tester")
        .expect("the lane's save is logged");
    assert_eq!(saved.surface, "mcp-admin");
    assert_eq!(saved.user, Some(UserId::new("user_main")));
}
