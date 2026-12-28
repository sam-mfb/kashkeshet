use super::*;
use axum::Router;
use axum::body::Body;
use axum::http::header::{AUTHORIZATION, COOKIE, HOST, LOCATION, SET_COOKIE, WWW_AUTHENTICATE};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use futures::future::BoxFuture;
use kkt_admission::{AdminAdmission, Admission};
use kkt_api_agent::{Audit, Operator, Permission, Permissions, Scope, SwarmId, UserId};
use kkt_clock::testing::FixedClock;
use kkt_entropy::testing::SeqEntropy;
use tower::ServiceExt;

struct Provider;

const AUTHORIZE: &str = "https://provider.example/authorize";
const CALLBACK: &str = "/provider/callback";
const AGENT: &str = "https://product.example/agent-metadata";
const ADMIN: &str = "https://product.example/admin-metadata";

impl web::Gate for Provider {
    type SignedIn = String;

    fn admits(&self, session: web::Session<String>) -> BoxFuture<'_, web::Admit<web::Viewer>> {
        Box::pin(async move {
            let web::Session::Live(session) = session else {
                return web::Admit::No("sign-in required".into());
            };
            assert_eq!(session, "signed-in-person");
            let swarm = SwarmId::main();
            let operator = Operator::new(
                Permissions::of(
                    &[Permission::Read],
                    Scope::Server,
                    UserId::main(),
                    Some(swarm.clone()),
                ),
                Audit::WebPage,
            );
            web::Admit::Yes(web::Viewer { operator, swarm })
        })
    }

    fn sign_in(&self, _key: &str) -> web::SignIn<String> {
        panic!("the product page uses the provider")
    }
}

impl web::RedirectGate for Provider {
    fn start_redirect(&self) -> BoxFuture<'_, web::Redirect> {
        Box::pin(async {
            web::Redirect::To {
                location: AUTHORIZE.into(),
                pending: b"provider state".to_vec(),
            }
        })
    }

    fn finish_redirect<'a>(
        &'a self,
        query: &'a str,
        pending: Vec<u8>,
    ) -> BoxFuture<'a, web::SignIn<String>> {
        Box::pin(async move {
            assert_eq!(query, "code=accepted");
            assert_eq!(pending, b"provider state");
            web::SignIn::Admitted("signed-in-person".into())
        })
    }
}

async fn parts() -> Parts {
    let clock = Arc::new(FixedClock::new(web::testing::start_time()));
    let entropy = Arc::new(SeqEntropy::new(7));
    let rules = kkt_rules::testing::memory(kkt_rules::testing::Memory::new(
        clock.clone(),
        entropy.clone(),
    ))
    .await
    .unwrap();
    let settings = crate::ServerSettings {
        allowed_hosts: vec!["product.example".into()],
        ..crate::ServerSettings::DEFAULT
    }
    .check([])
    .unwrap();
    Parts::new(
        Arc::new(rules),
        clock,
        entropy,
        Arc::new(kkt_identity_keymode::KeyMode::new(None)),
        Arc::new(kkt_log::testing::CapturedLog::default()),
        settings,
    )
}

fn assemble(
    parts: Parts,
    access: web::Access,
    admin_admission: Option<AdminAdmission>,
) -> Result<App, ProductRefused> {
    let product = product(&parts, access);
    build_product(parts, config(admin_admission), product, Shutdown::new())
}

fn config(admin_admission: Option<AdminAdmission>) -> AppConfig {
    AppConfig {
        admission: Admission::Bearer,
        web_admission: Admission::Open,
        admin_admission,
        instructions: None,
    }
}

fn product(parts: &Parts, access: web::Access) -> Product<String> {
    let sessions = Arc::new(web::Sessions::new(
        parts.clock.clone(),
        parts.entropy.clone(),
        parts.settings.web.session_lifetime,
        access,
    ));
    Product {
        gate: Arc::new(Provider),
        sessions,
        sign_in: web::RedirectSignIn {
            session_cookie: "product_session".into(),
            pending_cookie: "product_pending".into(),
            callback_path: CALLBACK.into(),
            pending_lifetime: std::time::Duration::from_secs(60),
            max_pending: 64,
            secure: true,
        },
        agent_tools: vec![],
        admin_tools: vec![],
        swarm_parameter: "The swarm to administer".into(),
        agent_resource_metadata: AGENT.into(),
        admin_resource_metadata: ADMIN.into(),
    }
}

async fn request(
    router: &Router,
    path: &str,
    cookie: Option<&str>,
    bearer: Option<&str>,
) -> Response {
    let mut request = Request::get(path).header(HOST, "product.example");
    if let Some(cookie) = cookie {
        request = request.header(COOKIE, cookie);
    }
    if let Some(bearer) = bearer {
        request = request.header(AUTHORIZATION, bearer);
    }
    router
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

fn cookie(response: &Response, name: &str) -> String {
    response
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .map(|cookie| cookie.to_str().unwrap())
        .find(|cookie| cookie.split_once('=').is_some_and(|(key, _)| key == name))
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .into()
}

#[tokio::test]
async fn the_assembled_page_uses_the_products_provider_and_sessions() {
    let router = assemble(parts().await, web::Access::SignIn, None)
        .unwrap()
        .into_router();

    let start = request(&router, "/", None, None).await;
    assert!(start.status().is_redirection());
    assert_eq!(start.headers()[LOCATION], AUTHORIZE);
    let pending = cookie(&start, "product_pending");
    let callback = request(
        &router,
        &format!("{CALLBACK}?code=accepted"),
        Some(&pending),
        None,
    )
    .await;
    assert!(callback.status().is_redirection());
    assert_eq!(callback.headers()[LOCATION], "/");
    let session = cookie(&callback, "product_session");
    assert_eq!(
        request(&router, "/", Some(&session), None).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        request(&router, "/mcp", Some(&session), None)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let bearer_at_page = request(&router, "/", None, Some("Bearer example-token")).await;
    assert!(bearer_at_page.status().is_redirection());
    assert_eq!(bearer_at_page.headers()[LOCATION], AUTHORIZE);
    for path in ["/mcp-admin", "/.well-known/oauth-protected-resource"] {
        assert_eq!(
            request(&router, path, Some(&session), None).await.status(),
            StatusCode::NOT_FOUND
        );
    }
}

#[tokio::test]
async fn the_product_page_refuses_open_sessions_and_invalid_redirect_settings() {
    assert!(matches!(
        assemble(parts().await, web::Access::Open, None),
        Err(ProductRefused::Page(web::RedirectRefused::OpenAccess))
    ));
    let parts = parts().await;
    let mut bad = product(&parts, web::Access::SignIn);
    bad.sign_in.max_pending = 0;
    assert!(matches!(
        build_product(parts, config(None), bad, Shutdown::new()),
        Err(ProductRefused::Page(web::RedirectRefused::ZeroMaxPending))
    ));
}

#[tokio::test]
async fn each_mcp_endpoint_uses_its_own_admission_challenge() {
    let router = assemble(
        parts().await,
        web::Access::SignIn,
        Some(AdminAdmission::Bearer),
    )
    .unwrap()
    .into_router();
    for (path, challenge) in [("/mcp", AGENT), ("/mcp-admin", ADMIN)] {
        let refused = request(&router, path, None, None).await;
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            refused.headers()[WWW_AUTHENTICATE],
            format!("Bearer resource_metadata=\"{challenge}\"")
        );
    }
}

#[tokio::test]
async fn the_builder_returns_tool_refusals_from_both_endpoints() {
    struct Uncalled;

    impl mcp::ToolHandler for Uncalled {
        fn call<'a>(&'a self, _: mcp::ToolCall<'a>) -> kkt_api_agent::Answer<'a, mcp::ToolOutput> {
            unreachable!("tool declaration refused at assembly")
        }
    }

    for (name, admin) in [("unregister", false), ("hide_agent", true)] {
        let parts = parts().await;
        let mut product = product(&parts, web::Access::SignIn);
        let tool = mcp::ProductTool {
            name: name.into(),
            description: "A duplicate name".into(),
            parameters: Default::default(),
            required: vec![],
            handler: Arc::new(Uncalled),
            needs: mcp::Capability {
                permission: Permission::Read,
                level: Scope::Swarm,
                names_swarm: false,
            },
        };
        if admin {
            product.admin_tools.push(tool);
        } else {
            product.agent_tools.push(tool);
        }
        let result = build_product(
            parts,
            config(Some(AdminAdmission::Bearer)),
            product,
            Shutdown::new(),
        );
        assert!(
            matches!(result, Err(ProductRefused::Tool(mcp::ToolRefused::Duplicate(duplicate))) if duplicate == name)
        );
    }
}
