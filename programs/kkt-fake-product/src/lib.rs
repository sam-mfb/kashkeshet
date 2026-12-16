//! A fake product with two swarms, for tests only: the shared crates
//! assembled the way a product other than kkt would assemble them, with
//! the real server (`kkt_listen::listen`) in the test's process.
//!
//! Callers are let in by any bearer token (`Admission::Bearer`), and
//! [`FakeIdentify`] decides who each made-up bearer is: a swarm's agents,
//! its operator on the web page, or its admin at `/mcp-admin`, which also
//! takes any bearer (`AdminAdmission::Bearer`). The tests in `tests/` seed
//! both swarms over HTTP and check that nothing of one reaches the other.
//!
//! The tests start it over an in-memory database; the `kkt-fake-product`
//! program serves it over a database file, to look at by hand. Never part
//! of a release; see `[package.metadata.kkt]` in Cargo.toml.

use kkt_admission::{AdminAdmission, Admission, Principal};
use kkt_api_admin::Swarms;
use kkt_api_agent::{
    Agent, Audit, Code, Operator, OrgId, Permission, Permissions, RuleError, Scope, SwarmId, UserId,
};
use kkt_clock::Clock;
use kkt_entropy::Entropy;
use kkt_identity::{CredentialId, Identified, Identify, Identifying};
use kkt_names::AdminName;
use kkt_rules::{Db, NewServerRun, Startup};
use kkt_server::{AppConfig, Parts};
use kkt_shutdown::Shutdown;
use kkt_terminal::Terminal;
use std::net::SocketAddr;
use std::sync::Arc;

/// The first swarm: kkt's own, `sw_main`.
pub fn main() -> SwarmId {
    SwarmId::main()
}

/// The second swarm, which the product makes at startup.
pub fn other() -> SwarmId {
    SwarmId::new("sw_other")
}

/// The made-up bearers [`FakeIdentify`] knows, three for each swarm.
pub struct Bearers;

impl Bearers {
    pub const MAIN_AGENTS: &'static str = "fake-agents-of-main";
    pub const MAIN_OPERATOR: &'static str = "fake-operator-of-main";
    pub const MAIN_ADMIN: &'static str = "fake-admin-of-main";
    pub const OTHER_AGENTS: &'static str = "fake-agents-of-other";
    pub const OTHER_OPERATOR: &'static str = "fake-operator-of-other";
    pub const OTHER_ADMIN: &'static str = "fake-admin-of-other";

    /// The bearer that lets `swarm`'s agents in.
    pub fn agents(swarm: &SwarmId) -> &'static str {
        if *swarm == main() {
            Bearers::MAIN_AGENTS
        } else {
            Bearers::OTHER_AGENTS
        }
    }

    /// The bearer `swarm`'s operator signs in to the web page with.
    pub fn operator(swarm: &SwarmId) -> &'static str {
        if *swarm == main() {
            Bearers::MAIN_OPERATOR
        } else {
            Bearers::OTHER_OPERATOR
        }
    }

    /// The bearer `swarm`'s admin presents at `/mcp-admin`.
    pub fn admin(swarm: &SwarmId) -> &'static str {
        if *swarm == main() {
            Bearers::MAIN_ADMIN
        } else {
            Bearers::OTHER_ADMIN
        }
    }
}

/// The name an admin's changes are announced under.
pub const ADMIN_NAME: &str = "fake";

/// What a made-up bearer is.
enum Role {
    Agents,
    Operator,
    Admin,
}

/// Who each caller is, in the fake product: a made-up bearer names a swarm
/// and a role. An operator or admin is bound to its swarm. Every other caller
/// is refused.
pub struct FakeIdentify;

impl FakeIdentify {
    fn bearer(principal: &Principal) -> kkt_api_agent::Result<(SwarmId, Role)> {
        let refused = || RuleError::new(Code::Unauthenticated, "not a bearer the fake knows");
        let Principal::Bearer(token) = principal else {
            return Err(refused());
        };
        match token.expose() {
            Bearers::MAIN_AGENTS => Ok((main(), Role::Agents)),
            Bearers::MAIN_OPERATOR => Ok((main(), Role::Operator)),
            Bearers::MAIN_ADMIN => Ok((main(), Role::Admin)),
            Bearers::OTHER_AGENTS => Ok((other(), Role::Agents)),
            Bearers::OTHER_OPERATOR => Ok((other(), Role::Operator)),
            Bearers::OTHER_ADMIN => Ok((other(), Role::Admin)),
            _ => Err(refused()),
        }
    }

    /// Refuses `swarm` unless it is the one `me` is bound to.
    fn check_swarm(me: &Identified<Operator>, swarm: &SwarmId) -> kkt_api_agent::Result<()> {
        if me.swarm == *swarm {
            Ok(())
        } else {
            Err(RuleError::new(Code::NotFound, "no such swarm"))
        }
    }

    fn agents_swarm(principal: &Principal) -> kkt_api_agent::Result<SwarmId> {
        match FakeIdentify::bearer(principal)? {
            (swarm, Role::Agents) => Ok(swarm),
            (_, Role::Operator | Role::Admin) => Err(RuleError::new(
                Code::Unauthenticated,
                "an operator's or admin's bearer does not let agents in",
            )),
        }
    }
}

impl Identify for FakeIdentify {
    fn avatar<'a>(
        &'a self,
        tokens: &'a dyn kkt_identity::Tokens,
        principal: &'a Principal,
        token: Option<&'a str>,
    ) -> Identifying<'a, Identified<Agent>> {
        Box::pin(async move {
            let swarm = FakeIdentify::agents_swarm(principal)?;
            let actor = tokens.authenticate(swarm.clone(), token).await?;
            Ok(Identified { swarm, actor })
        })
    }

    fn newcomer<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, SwarmId> {
        Box::pin(async move { FakeIdentify::agents_swarm(principal) })
    }

    /// Both swarms are in `org_main`.
    fn org<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, OrgId> {
        Box::pin(async move { FakeIdentify::agents_swarm(principal).map(|_| OrgId::main()) })
    }

    fn newcomer_owner<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, UserId> {
        Box::pin(async move { FakeIdentify::agents_swarm(principal).map(|_| UserId::main()) })
    }

    fn operator<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, Identified<Operator>> {
        Box::pin(async move {
            match FakeIdentify::bearer(principal)? {
                (swarm, Role::Operator) => Ok(Identified {
                    actor: Operator::new(
                        Permissions::of(
                            &[
                                Permission::Read,
                                Permission::Change,
                                Permission::IssueRecoveryCodes,
                            ],
                            Scope::Server,
                            UserId::main(),
                            Some(swarm.clone()),
                        ),
                        Audit::WebPage,
                    ),
                    swarm,
                }),
                (swarm, Role::Admin) => {
                    let name = AdminName::new(ADMIN_NAME, kkt_names::MAX_ADMIN_NAME_CHARS)
                        .map_err(|e| RuleError::new(Code::Internal, e.to_string()))?;
                    Ok(Identified {
                        actor: Operator::new(
                            Permissions::of(
                                &[Permission::Read, Permission::Change],
                                Scope::Server,
                                UserId::main(),
                                Some(swarm.clone()),
                            ),
                            Audit::AdminEndpoint {
                                key_name: Some(name.to_string()),
                            },
                        ),
                        swarm,
                    })
                }
                (_, Role::Agents) => Err(RuleError::new(
                    Code::Unauthenticated,
                    "an agents' bearer does not make an operator",
                )),
            }
        })
    }

    fn operator_in<'a>(
        &'a self,
        principal: &'a Principal,
        swarm: SwarmId,
    ) -> Identifying<'a, Identified<Operator>> {
        Box::pin(async move {
            let me = self.operator(principal).await?;
            FakeIdentify::check_swarm(&me, &swarm)?;
            Ok(me)
        })
    }

    fn operators_in<'a>(
        &'a self,
        principal: &'a Principal,
        swarms: &'a [SwarmId],
    ) -> Identifying<'a, Vec<Identified<Operator>>> {
        Box::pin(async move {
            let me = self.operator(principal).await?;
            for swarm in swarms {
                FakeIdentify::check_swarm(&me, swarm)?;
            }
            Ok(swarms.iter().map(|_| me.clone()).collect())
        })
    }

    fn credential<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, Option<CredentialId>> {
        Box::pin(async move {
            FakeIdentify::bearer(principal)?;
            Ok(match principal {
                Principal::Bearer(token) => Some(CredentialId(format!("cred-{}", token.expose()))),
                Principal::Anyone | Principal::KeyHolder(_) => None,
            })
        })
    }
}

/// Each part's settings, as the product gives them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// What the rules enforce and fill in.
    pub rules: kkt_rules::Settings,
    /// How large a response may be.
    pub fmt: kkt_mcp::result_format::Settings,
    /// How much the web page shows at once, and how long a sign-in lasts.
    pub web: kkt_web::Settings,
    /// How the MCP endpoints' event streams keep in touch with clients.
    pub mcp: kkt_mcp::Settings,
}

impl Settings {
    /// Every part's defaults.
    pub const DEFAULT: Settings = Settings {
        rules: kkt_rules::Settings::DEFAULT,
        fmt: kkt_mcp::result_format::Settings::DEFAULT,
        web: kkt_web::Settings::DEFAULT,
        mcp: kkt_mcp::Settings::DEFAULT,
    };
}

/// The fake product, serving on a loopback port until dropped or stopped.
pub struct Product {
    pub address: SocketAddr,
    shutdown: Shutdown,
}

impl Product {
    /// Starts the product with `settings`, over `db`, a new database with
    /// the core's tables: it records its run and makes the second swarm
    /// through the rules (`Swarms::create_swarm`). Its time comes
    /// from `clock` and its randomness from `entropy`: the system's, or a
    /// test's fixed clock and seeded entropy, so two runs can be compared.
    pub async fn start(
        db: Db,
        clock: Arc<dyn Clock>,
        entropy: Arc<dyn Entropy>,
        settings: Settings,
    ) -> Product {
        let shutdown = Shutdown::new();
        let rules = kkt_rules::start(
            NewServerRun {
                version: "fake".into(),
                git_commit: "fake".into(),
                settings: "fake".into(),
                instructions_sha256: "fake".into(),
            },
            Startup {
                db,
                swarm: SwarmId::main(),
                shutdown: shutdown.clone(),
                clock: clock.clone(),
                entropy: entropy.clone(),
                settings: settings.rules,
                wording: Arc::new(kkt_rules::DefaultWording),
            },
            kkt_rules::ChangeLogRetention {
                days: std::num::NonZeroU32::new(90).unwrap(),
            },
        )
        .await
        .expect("a server run");
        Swarms::create_swarm(&rules, other())
            .await
            .expect("the second swarm");
        let server_settings = kkt_server::ServerSettings {
            formatter: settings.fmt,
            web: settings.web,
            mcp: settings.mcp,
            ..kkt_server::ServerSettings::DEFAULT
        };
        let server_settings = server_settings.check([]).expect("valid server settings");
        let parts = Parts::new(
            Arc::new(rules),
            clock,
            entropy,
            Arc::new(FakeIdentify),
            Arc::new(kkt_log_tracing::TracingLog),
            server_settings,
        );
        let config = AppConfig {
            admission: Admission::Bearer,
            web_admission: Admission::Bearer,
            admin_admission: Some(AdminAdmission::Bearer),
            instructions: None,
        };
        Product::serve(parts, config, shutdown).await
    }

    /// Serves the product assembled from `parts` and `config` on a loopback
    /// port until `shutdown` stops.
    async fn serve(parts: Parts, config: AppConfig, shutdown: Shutdown) -> Product {
        let app = kkt_server::build(parts, config, shutdown.child());
        let listening =
            kkt_listen::listen(app.into_router(), SocketAddr::from(([127, 0, 0, 1], 0)))
                .await
                .expect("a loopback port");
        let address = listening.address().expect("the bound address");
        let stop = shutdown.clone();
        tokio::spawn(async move {
            listening
                .serve_until(async move { stop.stopped().await }, |e| {
                    Terminal.errors(format_args!(
                        "kkt-fake-product: could not set TCP_NODELAY on a connection: {e}\n"
                    ))
                })
                .await
                .expect("serving")
        });
        Product { address, shutdown }
    }

    /// Stops the product.
    pub fn stop(&self) {
        self.shutdown.stop();
    }

    /// Waits until the product is stopped.
    pub async fn stopped(&self) {
        self.shutdown.stopped().await;
    }

    /// The product's stop signal, to stop it from elsewhere.
    pub fn shutdown(&self) -> Shutdown {
        self.shutdown.clone()
    }

    /// `path` on the product, as a URL.
    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }
}

impl Drop for Product {
    fn drop(&mut self) {
        self.shutdown.stop();
    }
}
