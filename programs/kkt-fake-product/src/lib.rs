//! A fake product with two orgs, for tests only: the shared crates
//! assembled the way a product other than kkt would assemble them, with
//! the real server (`kkt_listen::listen`) in the test's process. `org_main`
//! holds `sw_main` and `sw_second`, and `org_other` holds `sw_other`; each
//! swarm's avatars belong to a user of its org.
//!
//! Callers are let in by any bearer token (`Admission::Bearer`), and
//! [`FakeIdentify`] decides who each made-up bearer is: a swarm's agents,
//! its operator on the web page, or one of its admins at `/mcp-admin`, which
//! also takes any bearer (`AdminAdmission::Bearer`). The tests in `tests/`
//! seed the swarms over HTTP and check that nothing of one reaches another.
//!
//! The tests start it over an in-memory database; the `kkt-fake-product`
//! program serves it over a database file, to look at by hand. Never part
//! of a release; see `[package.metadata.kkt]` in Cargo.toml.

use kkt_admission::{AdminAdmission, Admission, Principal};
use kkt_api_admin::{Orgs, Users, Via};
use kkt_api_agent::{
    Actor, Agent, Audit, Code, Operator, OrgId, Permission, Permissions, RuleError, Scope, SwarmId,
    UserId,
};
use kkt_clock::Clock;
use kkt_entropy::Entropy;
use kkt_identity::{CredentialId, Identified, Identify, Identifying};
use kkt_names::AdminName;
use kkt_rules::{ChangeLogRetention, Db, NewServerRun, ProductRules, Startup};
use kkt_server::{AppConfig, Parts};
use kkt_shutdown::Shutdown;
use kkt_terminal::Terminal;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::sync::Arc;

/// The first swarm: kkt's own, `sw_main`, in [`main_org`].
pub fn main() -> SwarmId {
    SwarmId::main()
}

/// The second swarm of [`main_org`], which the product makes at startup.
pub fn second() -> SwarmId {
    SwarmId::new("sw_second")
}

/// The one swarm of [`other_org`], which the product makes at startup.
pub fn other() -> SwarmId {
    SwarmId::new("sw_other")
}

/// The first org: kkt's own, `org_main`, holding [`main`] and [`second`].
pub fn main_org() -> OrgId {
    OrgId::main()
}

/// The second org, holding [`other`].
pub fn other_org() -> OrgId {
    OrgId::new("org_other")
}

/// The org `swarm` is in.
pub fn org_of(swarm: &SwarmId) -> OrgId {
    if *swarm == other() {
        other_org()
    } else {
        main_org()
    }
}

/// The user who owns the avatars of `swarm`, and whom its operators act as:
/// one for each swarm, in the swarm's org.
pub fn user_of(swarm: &SwarmId) -> UserId {
    if *swarm == main() {
        UserId::main()
    } else if *swarm == second() {
        UserId::new("user_second")
    } else {
        UserId::new("user_other")
    }
}

/// What a made-up bearer lets its holder do, in its swarm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    /// Be an agent.
    Agents,
    /// Sign in to the web page, as an operator who reaches the server.
    Operator,
    /// Call `/mcp-admin`, as an admin who reaches this far.
    Admin(Scope),
}

/// The made-up bearers [`FakeIdentify`] knows: for each swarm its agents',
/// its operator's, and three admins', who reach the server, the org or only
/// the swarm.
pub struct Bearers;

impl Bearers {
    pub const MAIN_AGENTS: &'static str = "fake-agents-of-main";
    pub const MAIN_OPERATOR: &'static str = "fake-operator-of-main";
    pub const MAIN_ADMIN: &'static str = "fake-admin-of-main";
    pub const SECOND_AGENTS: &'static str = "fake-agents-of-second";
    pub const SECOND_OPERATOR: &'static str = "fake-operator-of-second";
    pub const SECOND_ADMIN: &'static str = "fake-admin-of-second";
    pub const OTHER_AGENTS: &'static str = "fake-agents-of-other";
    pub const OTHER_OPERATOR: &'static str = "fake-operator-of-other";
    pub const OTHER_ADMIN: &'static str = "fake-admin-of-other";

    /// Every bearer, with its swarm and role.
    fn all() -> [(&'static str, SwarmId, Role); 15] {
        let (swarm, org, server) = (Scope::Swarm, Scope::Org, Scope::Server);
        [
            (Bearers::MAIN_AGENTS, main(), Role::Agents),
            (Bearers::MAIN_OPERATOR, main(), Role::Operator),
            (Bearers::MAIN_ADMIN, main(), Role::Admin(server)),
            ("fake-org-admin-of-main", main(), Role::Admin(org)),
            ("fake-swarm-admin-of-main", main(), Role::Admin(swarm)),
            (Bearers::SECOND_AGENTS, second(), Role::Agents),
            (Bearers::SECOND_OPERATOR, second(), Role::Operator),
            (Bearers::SECOND_ADMIN, second(), Role::Admin(server)),
            ("fake-org-admin-of-second", second(), Role::Admin(org)),
            ("fake-swarm-admin-of-second", second(), Role::Admin(swarm)),
            (Bearers::OTHER_AGENTS, other(), Role::Agents),
            (Bearers::OTHER_OPERATOR, other(), Role::Operator),
            (Bearers::OTHER_ADMIN, other(), Role::Admin(server)),
            ("fake-org-admin-of-other", other(), Role::Admin(org)),
            ("fake-swarm-admin-of-other", other(), Role::Admin(swarm)),
        ]
    }

    /// The bearer with this swarm and role.
    fn of(swarm: &SwarmId, role: Role) -> &'static str {
        Bearers::all()
            .into_iter()
            .find(|(_, s, r)| s == swarm && *r == role)
            .map(|(bearer, _, _)| bearer)
            .expect("a swarm of the fake product")
    }

    /// The bearer that lets `swarm`'s agents in.
    pub fn agents(swarm: &SwarmId) -> &'static str {
        Bearers::of(swarm, Role::Agents)
    }

    /// The bearer `swarm`'s operator signs in to the web page with.
    pub fn operator(swarm: &SwarmId) -> &'static str {
        Bearers::of(swarm, Role::Operator)
    }

    /// The bearer `swarm`'s admin who reaches the server presents at
    /// `/mcp-admin`.
    pub fn admin(swarm: &SwarmId) -> &'static str {
        Bearers::admin_reaching(swarm, Scope::Server)
    }

    /// The bearer of `swarm`'s admin who reaches as far as `scope`.
    pub fn admin_reaching(swarm: &SwarmId, scope: Scope) -> &'static str {
        Bearers::of(swarm, Role::Admin(scope))
    }
}

/// The name an admin's changes are announced under.
pub const ADMIN_NAME: &str = "fake";

/// The operator that acts in `swarm` as its user, reaching as far as
/// `scope`, with the web page's permissions.
pub fn operator(swarm: &SwarmId, scope: Scope) -> Operator {
    Operator::new(
        Permissions::of(
            &[
                Permission::Read,
                Permission::Change,
                Permission::IssueRecoveryCodes,
            ],
            scope,
            user_of(swarm),
            Some(swarm.clone()),
        ),
        Audit::WebPage,
    )
}

/// Who each caller is, in the fake product: a made-up bearer names a swarm
/// and a role. An operator or admin is bound to its swarm. Every other caller
/// is refused.
pub struct FakeIdentify;

impl FakeIdentify {
    fn bearer(principal: &Principal) -> kkt_api_agent::Result<(SwarmId, Role)> {
        let token = match principal {
            Principal::Bearer(token) => Some(token.expose()),
            _ => None,
        };
        Bearers::all()
            .into_iter()
            .find(|(bearer, _, _)| token == Some(*bearer))
            .map(|(_, swarm, role)| (swarm, role))
            .ok_or_else(|| RuleError::new(Code::Unauthenticated, "not a bearer the fake knows"))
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
            (_, Role::Operator | Role::Admin(_)) => Err(RuleError::new(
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

    fn org<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, OrgId> {
        Box::pin(async move { FakeIdentify::agents_swarm(principal).map(|s| org_of(&s)) })
    }

    fn newcomer_owner<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, UserId> {
        Box::pin(async move { FakeIdentify::agents_swarm(principal).map(|s| user_of(&s)) })
    }

    fn operator<'a>(&'a self, principal: &'a Principal) -> Identifying<'a, Identified<Operator>> {
        Box::pin(async move {
            match FakeIdentify::bearer(principal)? {
                (swarm, Role::Operator) => Ok(Identified {
                    actor: operator(&swarm, Scope::Server),
                    swarm,
                }),
                (swarm, Role::Admin(scope)) => {
                    let name = AdminName::new(ADMIN_NAME, kkt_names::MAX_ADMIN_NAME_CHARS)
                        .map_err(|e| RuleError::new(Code::Internal, e.to_string()))?;
                    Ok(Identified {
                        actor: Operator::new(
                            Permissions::of(
                                &[Permission::Read, Permission::Change],
                                scope,
                                user_of(&swarm),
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

/// How long the product keeps its change log.
const RETENTION: ChangeLogRetention = ChangeLogRetention {
    days: NonZeroU32::new(90).expect("more than none"),
};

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
    /// The rules, acting in [`main`], and the product's own handles on them:
    /// what its own pages and jobs would call.
    pub rules: ProductRules,
    shutdown: Shutdown,
}

impl Product {
    /// Starts the product with `settings`, over `db`, a database with
    /// the core's tables and none of the product's orgs: it records its run and makes the second org and
    /// the swarms and users `db` lacks, through the rules. Its time comes
    /// from `clock` and its randomness from `entropy`: the system's, or a
    /// test's fixed clock and seeded entropy, so two runs can be compared.
    pub async fn start(
        db: Db,
        clock: Arc<dyn Clock>,
        entropy: Arc<dyn Entropy>,
        settings: Settings,
    ) -> Product {
        let shutdown = Shutdown::new();
        let rules = kkt_rules::start_for_product(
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
            RETENTION,
        )
        .await
        .expect("a server run");
        Product::make_orgs(&rules.rules).await;
        let server_settings = kkt_server::ServerSettings {
            formatter: settings.fmt,
            web: settings.web,
            mcp: settings.mcp,
            ..kkt_server::ServerSettings::DEFAULT
        };
        let server_settings = server_settings.check([]).expect("valid server settings");
        let parts = Parts::new(
            Arc::new(rules.rules.clone()),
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
        Product::serve(rules, parts, config, shutdown).await
    }

    /// Makes `org_other`, `sw_second`, `sw_other` and their users, as the
    /// product itself, acting as `org_main`'s operator.
    async fn make_orgs(rules: &kkt_rules::Rules) {
        let by = Actor::Operator(operator(&main(), Scope::Server));
        let via = || Via("setup".into());
        Orgs::create_org(rules, by.clone(), via(), other_org())
            .await
            .expect("the second org");
        for swarm in [second(), other()] {
            let (org, user) = (org_of(&swarm), user_of(&swarm));
            Users::create_user(rules, Some(by.clone()), via(), org, user, Some(swarm))
                .await
                .expect("a swarm and its user");
        }
    }

    /// Serves the product assembled from `parts` and `config` on a loopback
    /// port until `shutdown` stops.
    async fn serve(
        rules: ProductRules,
        parts: Parts,
        config: AppConfig,
        shutdown: Shutdown,
    ) -> Product {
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
        Product {
            address,
            rules,
            shutdown,
        }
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
