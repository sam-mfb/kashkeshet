use futures::future::BoxFuture;
use kkt_admission::{AdminAdmission, Admission, Principal};
use kkt_api_admin::{Endings, Swarms};
use kkt_api_agent::{
    Agent, Answer, Audit, Code, Operator, OrgId, Permission, Permissions, RuleError, Scope,
    SwarmId, UserId,
};
use kkt_clock::testing::FixedClock;
use kkt_clock::{Clock, Span, Time};
use kkt_clock_system::SystemClock;
use kkt_entropy::testing::SeqEntropy;
use kkt_fake_product::{Bearers, main, other};
use kkt_identity::{CredentialId, Identified, Identify, Identifying, Tokens};
use kkt_mcp::{Capability, ProductTool, ToolCall, ToolCaller, ToolHandler, ToolOutput};
use kkt_rules::{ChangeLogRetention, NewServerRun, Rules, Startup, testing};
use kkt_server::{AppConfig, Parts, Product};
use kkt_shutdown::Shutdown;
use kkt_web as web;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde_json::{Value, json};
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

pub const AGENT: &str = Bearers::MAIN_AGENTS;
pub const ADMIN: &str = Bearers::MAIN_ADMIN;
pub const AGENT_METADATA: &str = "https://agents.example/resource";
pub const ADMIN_METADATA: &str = "https://admin.example/resource";
pub const SWARM_DESCRIPTION: &str = "The swarm ID from your workspace";
pub const TIMEOUT: Duration = Duration::from_secs(10);

pub async fn wait_for_signal(signal: oneshot::Receiver<()>) {
    let clock = SystemClock;
    tokio::select! {
        value = signal => value.expect("the other task sends its signal"),
        () = clock.sleep_until(clock.now() + TIMEOUT) => panic!("the other task did not send its signal in time"),
    }
}

pub struct WaitClock {
    time: FixedClock,
    waiting: Mutex<Option<oneshot::Sender<()>>>,
}

impl WaitClock {
    fn new() -> Self {
        Self {
            time: FixedClock::new(Time::from_text("2026-12-16T12:00:00Z").unwrap()),
            waiting: Mutex::new(None),
        }
    }

    pub fn observe_wait(&self) -> oneshot::Receiver<()> {
        let (ready, waiting) = oneshot::channel();
        assert!(self.waiting.lock().unwrap().replace(ready).is_none());
        waiting
    }

    pub fn advance(&self, by: Span) {
        self.time.advance(by);
    }
}

impl Clock for WaitClock {
    fn now(&self) -> Time {
        self.time.now()
    }

    fn sleep_until(&self, deadline: Time) -> BoxFuture<'_, ()> {
        if let Some(ready) = self.waiting.lock().unwrap().take() {
            ready.send(()).unwrap();
        }
        self.time.sleep_until(deadline)
    }
}

#[derive(Clone)]
pub struct Grant {
    pub agent_live: bool,
    pub swarms: Vec<SwarmId>,
    pub scope: Scope,
    pub user: UserId,
}

impl Grant {
    fn operator(&self, swarm: SwarmId, audit: Audit) -> Operator {
        Operator::new(
            Permissions::of(
                &[Permission::Read, Permission::Change],
                self.scope,
                self.user.clone(),
                Some(swarm),
            ),
            audit,
        )
    }

    fn in_swarm(&self, swarm: SwarmId) -> kkt_api_agent::Result<Identified<Operator>> {
        if !self.swarms.contains(&swarm) {
            return Err(RuleError::new(Code::NotFound, "swarm unavailable"));
        }
        let actor = self.operator(swarm.clone(), Audit::AdminEndpoint { key_name: None });
        Ok(Identified { swarm, actor })
    }
}

struct Pause {
    read: &'static str,
    skip: usize,
    reached: oneshot::Sender<()>,
    resume: oneshot::Receiver<()>,
}

pub struct Access {
    grant: Mutex<Grant>,
    pause: Mutex<Option<Pause>>,
    // A toy store for which two individual swarm reads can both succeed
    // even though no single state admits both.
    move_after_main: Mutex<Option<SwarmId>>,
}

impl Access {
    fn new() -> Self {
        Self {
            grant: Mutex::new(Grant {
                agent_live: true,
                swarms: vec![main(), other()],
                scope: Scope::Server,
                user: UserId::main(),
            }),
            pause: Mutex::new(None),
            move_after_main: Mutex::new(None),
        }
    }

    pub fn change(&self, change: impl FnOnce(&mut Grant)) {
        change(&mut self.grant.lock().unwrap());
    }

    pub fn move_after_main(&self) {
        *self.move_after_main.lock().unwrap() = Some(other());
    }

    pub fn pause_after(
        &self,
        read: &'static str,
        skip: usize,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (reached, waiting) = oneshot::channel();
        let (release, resume) = oneshot::channel();
        assert!(
            self.pause
                .lock()
                .unwrap()
                .replace(Pause {
                    read,
                    skip,
                    reached,
                    resume
                })
                .is_none()
        );
        (waiting, release)
    }

    async fn after_read(&self, read: &str) {
        let pause = {
            let mut slot = self.pause.lock().unwrap();
            match slot.as_mut() {
                Some(pause) if pause.read == read && pause.skip == 0 => slot.take(),
                Some(pause) if pause.read == read => {
                    pause.skip -= 1;
                    None
                }
                _ => None,
            }
        };
        if let Some(pause) = pause {
            pause.reached.send(()).unwrap();
            wait_for_signal(pause.resume).await;
        }
    }

    fn grant(&self) -> Grant {
        self.grant.lock().unwrap().clone()
    }

    fn credential_grant(
        &self,
        principal: &Principal,
        bearer: &str,
    ) -> kkt_api_agent::Result<Grant> {
        let grant = self.grant();
        match principal {
            Principal::Bearer(token)
                if token.expose() == bearer && (bearer != AGENT || grant.agent_live) =>
            {
                Ok(grant)
            }
            _ => Err(RuleError::new(
                Code::Unauthenticated,
                "credential unavailable",
            )),
        }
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
            self.credential_grant(principal, AGENT)?;
            let swarm = main();
            let actor = tokens.authenticate(swarm.clone(), token).await?;
            self.after_read("avatar").await;
            Ok(Identified { swarm, actor })
        })
    }

    fn newcomer<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, SwarmId> {
        Box::pin(async move { self.credential_grant(principal, AGENT).map(|_| main()) })
    }

    fn org<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, OrgId> {
        Box::pin(async move {
            self.credential_grant(principal, AGENT)
                .map(|_| OrgId::main())
        })
    }

    fn newcomer_owner<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, UserId> {
        Box::pin(async move {
            self.credential_grant(principal, AGENT)
                .map(|grant| grant.user)
        })
    }

    fn operator<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, Identified<Operator>> {
        Box::pin(async move {
            let grant = self.credential_grant(principal, ADMIN)?;
            let home = grant.swarms.first().cloned().unwrap_or_else(main);
            grant.in_swarm(home)
        })
    }

    fn operator_in<'a>(
        &'a self,
        principal: &'a Principal,
        swarm: SwarmId,
    ) -> Identifying<'a, Identified<Operator>> {
        Box::pin(async move {
            let answer = self
                .credential_grant(principal, ADMIN)?
                .in_swarm(swarm.clone());
            if swarm == main()
                && let Some(swarm) = self.move_after_main.lock().unwrap().take()
            {
                self.change(|grant| grant.swarms = vec![swarm]);
            }
            self.after_read("operator_in").await;
            answer
        })
    }

    fn operators_in<'a>(
        &'a self,
        principal: &'a Principal,
        swarms: &'a [SwarmId],
    ) -> Identifying<'a, Vec<Identified<Operator>>> {
        Box::pin(async move {
            let grant = self.credential_grant(principal, ADMIN)?;
            swarms
                .iter()
                .cloned()
                .map(|swarm| grant.in_swarm(swarm))
                .collect()
        })
    }

    fn credential<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, Option<CredentialId>> {
        Box::pin(async move {
            match principal {
                Principal::Bearer(token) if token.expose() == AGENT => {
                    self.credential_grant(principal, AGENT)?
                }
                _ => self.credential_grant(principal, ADMIN)?,
            };
            Ok(Some(CredentialId("fixture credential".into())))
        })
    }
}

impl web::Gate for Access {
    type SignedIn = SwarmId;

    fn admits(&self, session: web::Session<SwarmId>) -> BoxFuture<'_, web::Admit<web::Viewer>> {
        Box::pin(async move {
            let web::Session::Live(home) = session else {
                return web::Admit::No("session ended".into());
            };
            let grant = self.grant();
            let swarm = if grant.swarms.contains(&home) {
                home
            } else if let Some(swarm) = grant.swarms.first() {
                swarm.clone()
            } else {
                return web::Admit::No("no swarms".into());
            };
            let operator = grant.operator(swarm.clone(), Audit::WebPage);
            self.after_read("page").await;
            web::Admit::Yes(web::Viewer { swarm, operator })
        })
    }

    fn sign_in(&self, _: &str) -> web::SignIn<SwarmId> {
        unreachable!("the redirect page never asks for a key")
    }
}

impl web::RedirectGate for Access {
    fn start_redirect(&self) -> BoxFuture<'_, web::Redirect> {
        Box::pin(async {
            web::Redirect::To {
                location: "https://provider.example/authorize".into(),
                pending: vec![],
            }
        })
    }

    fn finish_redirect<'a>(
        &'a self,
        _: &'a str,
        _: Vec<u8>,
    ) -> BoxFuture<'a, web::SignIn<SwarmId>> {
        unreachable!("tests create signed-in sessions directly")
    }
}

enum Example {
    Avatar(Arc<AtomicUsize>),
    Swarm,
    Swarms,
}

impl ToolHandler for Example {
    fn call<'a>(&'a self, call: ToolCall<'a>) -> Answer<'a, ToolOutput> {
        Box::pin(async move {
            assert_eq!(
                call.credential,
                Some(CredentialId("fixture credential".into()))
            );
            let (json, swarms) = match (self, call.caller) {
                (Self::Avatar(runs), ToolCaller::Avatar(me)) => {
                    runs.fetch_add(1, Ordering::SeqCst);
                    (
                        json!({"message": call.arguments["message"], "swarm": me.swarm}),
                        vec![me.swarm.clone()],
                    )
                }
                (Self::Swarm, ToolCaller::Operator(me)) => {
                    assert!(call.arguments.is_empty());
                    (json!({"swarm": me.swarm}), vec![me.swarm.clone()])
                }
                (Self::Swarms, ToolCaller::Operator(_)) => {
                    let swarms = vec![main(), other()];
                    (json!({"listed": swarms}), swarms)
                }
                _ => panic!("tool routed to the wrong endpoint"),
            };
            Ok(ToolOutput {
                text: json.to_string(),
                json,
                swarms,
            })
        })
    }
}

fn tool(name: &str, handler: Example, names_swarm: bool) -> ProductTool {
    ProductTool {
        name: name.into(),
        description: format!("Test the {name} tool"),
        parameters: Default::default(),
        required: vec![],
        handler: Arc::new(handler),
        needs: Capability {
            permission: Permission::Read,
            level: Scope::Swarm,
            names_swarm,
        },
    }
}

pub struct Fixture {
    pub access: Arc<Access>,
    pub rules: Rules,
    pub endings: Arc<dyn Endings>,
    pub clock: Arc<WaitClock>,
    pub sessions: Arc<web::Sessions<SwarmId>>,
    pub agent_runs: Arc<AtomicUsize>,
    pub client: reqwest::Client,
    pub base: String,
    shutdown: Shutdown,
}

impl Fixture {
    pub async fn start() -> Self {
        let shutdown = Shutdown::new();
        let clock = Arc::new(WaitClock::new());
        let entropy = Arc::new(SeqEntropy::new(7));
        let started = kkt_rules::start_for_product(
            NewServerRun {
                version: "fake".into(),
                git_commit: "fake".into(),
                settings: "fake".into(),
                instructions_sha256: "fake".into(),
            },
            Startup {
                db: testing::database().unwrap(),
                shutdown: shutdown.clone(),
                swarm: main(),
                clock: clock.clone(),
                entropy: entropy.clone(),
                settings: kkt_rules::Settings::DEFAULT,
                wording: Arc::new(kkt_rules::DefaultWording),
            },
            ChangeLogRetention {
                days: NonZeroU32::new(90).unwrap(),
            },
        )
        .await
        .unwrap();
        let rules = started.rules;
        Swarms::create_swarm(&rules, other()).await.unwrap();
        let access = Arc::new(Access::new());
        let settings = kkt_server::ServerSettings::DEFAULT.check([]).unwrap();
        let parts = Parts::new(
            Arc::new(rules.clone()),
            clock.clone(),
            entropy.clone(),
            access.clone(),
            Arc::new(kkt_log_tracing::TracingLog),
            settings,
        );
        let config = AppConfig {
            admission: Admission::Bearer,
            web_admission: Admission::Bearer,
            admin_admission: Some(AdminAdmission::Bearer),
            instructions: Some("Fixture product instructions.".into()),
        };
        let sessions = Arc::new(web::Sessions::new(
            clock.clone(),
            entropy,
            TIMEOUT,
            web::Access::SignIn,
        ));
        let agent_runs = Arc::new(AtomicUsize::new(0));
        let mut echo = tool("echo_as_avatar", Example::Avatar(agent_runs.clone()), false);
        echo.parameters
            .insert("message".into(), json!({"type": "string"}));
        echo.required.push("message".into());
        let product = Product {
            gate: access.clone(),
            sessions: sessions.clone(),
            sign_in: web::RedirectSignIn {
                session_cookie: "fake_session".into(),
                pending_cookie: "fake_pending".into(),
                callback_path: "/provider/callback".into(),
                pending_lifetime: TIMEOUT,
                max_pending: 64,
                secure: false,
            },
            agent_tools: vec![echo],
            admin_tools: vec![
                tool("named_swarm", Example::Swarm, true),
                tool("my_swarms", Example::Swarms, false),
            ],
            swarm_parameter: SWARM_DESCRIPTION.into(),
            agent_resource_metadata: AGENT_METADATA.into(),
            admin_resource_metadata: ADMIN_METADATA.into(),
        };
        let app = kkt_server::build_product(parts, config, product, shutdown.child()).unwrap();
        let listening = kkt_listen::listen(app.into_router(), ([127, 0, 0, 1], 0).into())
            .await
            .unwrap();
        let base = format!("http://{}", listening.address().unwrap());
        let stop = shutdown.clone();
        tokio::spawn(async move {
            listening
                .serve_until(async move { stop.stopped().await }, |_| {})
                .await
                .unwrap()
        });
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(TIMEOUT)
            .build()
            .unwrap();
        Self {
            access,
            rules,
            endings: started.endings,
            clock,
            sessions,
            agent_runs,
            client,
            base,
            shutdown,
        }
    }

    pub async fn rpc(
        &self,
        path: &str,
        bearer: Option<&str>,
        method: &str,
        params: Value,
    ) -> reqwest::Response {
        let payload = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let mut request = self
            .client
            .post(format!("{}{path}", self.base))
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .header("mcp-protocol-version", "2025-06-18")
            .body(payload.to_string());
        if let Some(bearer) = bearer {
            request = request.bearer_auth(bearer);
        }
        request.send().await.unwrap()
    }

    pub async fn call(
        &self,
        path: &str,
        bearer: &str,
        name: &str,
        arguments: Value,
    ) -> reqwest::Response {
        self.rpc(
            path,
            Some(bearer),
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        )
        .await
    }

    pub fn stop(&self) {
        self.shutdown.stop();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.stop();
    }
}
