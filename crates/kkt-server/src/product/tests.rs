use super::*;
use crate::{admitted_endpoint, mount};
use axum::body::Body;
use axum::http::header::{AUTHORIZATION, COOKIE, HOST, LOCATION, SET_COOKIE, WWW_AUTHENTICATE};
use axum::http::{HeaderValue, Request, StatusCode};
use axum::response::Response;
use axum::routing::get;
use futures::future::BoxFuture;
use kkt_admission::{Admission, Principal};
use kkt_api_agent::{Audit, Operator, Permission, Permissions, Scope, SwarmId, UserId};
use kkt_clock::testing::FixedClock;
use kkt_entropy::testing::SeqEntropy;
use tower::ServiceExt;

struct Provider;

const AUTHORIZE: &str = "https://provider.example/authorize";
const CALLBACK: &str = "/provider/callback";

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

fn product_page(parts: &Parts, access: web::Access) -> Result<Router, web::OpenAccess> {
    let sessions = Arc::new(web::Sessions::new(
        parts.clock.clone(),
        parts.entropy.clone(),
        parts.settings.web.session_lifetime,
        access,
    ));
    redirect_page(
        parts,
        Arc::new(Provider),
        sessions,
        web::RedirectSignIn {
            session_cookie: "product_session".into(),
            pending_cookie: "product_pending".into(),
            callback_path: CALLBACK.into(),
            pending_lifetime: std::time::Duration::from_secs(60),
            secure: true,
        },
    )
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

fn mcp_stub(path: &str, challenge: &'static str) -> Router {
    let router = Router::new().route(
        path,
        get(|request: axum::extract::Request| async move {
            assert!(matches!(
                request.extensions().get::<Principal>(),
                Some(Principal::Bearer(_))
            ));
            StatusCode::NO_CONTENT
        }),
    );
    admitted_endpoint(
        router,
        Admission::Bearer,
        HeaderValue::from_static(challenge),
    )
}

#[tokio::test]
async fn the_assembled_page_uses_the_products_provider_and_sessions() {
    let parts = parts().await;
    let mcp = mcp_stub("/mcp", "Bearer");
    let router = mount(
        product_page(&parts, web::Access::SignIn).unwrap(),
        mcp,
        None,
    );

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
async fn the_product_page_refuses_open_sessions() {
    assert!(matches!(
        product_page(&parts().await, web::Access::Open),
        Err(web::OpenAccess)
    ));
}

#[tokio::test]
async fn each_mcp_endpoint_uses_its_own_admission_challenge() {
    const AGENT: &str = "Bearer resource_metadata=\"https://product.example/agent-metadata\"";
    const ADMIN: &str = "Bearer resource_metadata=\"https://product.example/admin-metadata\"";
    let parts = parts().await;
    let page = product_page(&parts, web::Access::SignIn).unwrap();
    let router = mount(
        page,
        mcp_stub("/mcp", AGENT),
        Some(mcp_stub("/mcp-admin", ADMIN)),
    );
    for (path, challenge) in [("/mcp", AGENT), ("/mcp-admin", ADMIN)] {
        let refused = request(&router, path, None, None).await;
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(refused.headers()[WWW_AUTHENTICATE], challenge);
        let accepted = request(&router, path, None, Some("Bearer example-token")).await;
        assert_eq!(accepted.status(), StatusCode::NO_CONTENT);
    }
}
