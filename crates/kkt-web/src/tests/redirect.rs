//! Sign-in by redirect: the round trip, its one-time pending state,
//! and the recheck before an answer or a feed notice is sent.

use crate::redirect::return_path;
use crate::testing::start_time;
use crate::*;
use axum::body::Body;
use axum::http::Request as HttpRequest;
use axum::http::Uri;
use futures::future::BoxFuture;
use kkt_api_agent::{Actor, NewChannel, SwarmId};
use kkt_api_operator::OperatorApi;
use kkt_api_sim::{PREVIEW_SWARM, Preview, PreviewSettings};
use kkt_clock::testing::FixedClock;
use kkt_entropy::SeededEntropy;
use kkt_entropy::testing::SeqEntropy;
use kkt_shutdown::Shutdown;
use std::sync::Mutex;
use tower::ServiceExt;

const PROVIDER: &str = "https://provider.example/authorize?from=page";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Start {
    ToProvider,
    NotOffered,
    Failed,
}

/// What the gate admits after the first admission.
#[derive(Clone, Copy, PartialEq, Eq)]
enum After {
    /// The same viewer.
    Same,
    /// Nobody: the session's access has gone.
    Gone,
    /// The same user with a swarm-only scope.
    Demote,
    /// Another user, with the same scope.
    OtherUser,
}

/// A redirect gate. A live session first admits a server-scope
/// viewer; `after` says what later admissions give, so the check made
/// before an answer is sent can be made to fail in each of its ways.
struct Double {
    start: Start,
    after: After,
    asked: Mutex<usize>,
}

impl Double {
    fn new(start: Start) -> Double {
        Double {
            start,
            after: After::Same,
            asked: Mutex::new(0),
        }
    }
}

/// The viewer with `scope`, acting as `user`, in the preview's swarm.
fn viewer_with(scope: kkt_api_agent::Scope, user: &str) -> Viewer {
    Viewer {
        swarm: SwarmId::new(PREVIEW_SWARM),
        operator: kkt_api_agent::Operator::new(
            kkt_api_agent::Permissions::of(
                &[
                    kkt_api_agent::Permission::Read,
                    kkt_api_agent::Permission::Change,
                ],
                scope,
                kkt_api_agent::UserId::new(user),
                Some(SwarmId::new(PREVIEW_SWARM)),
            ),
            kkt_api_agent::Audit::WebPage,
        ),
    }
}

impl Gate for Double {
    type SignedIn = String;

    fn admits(&self, session: Session<String>) -> BoxFuture<'_, Admit<Viewer>> {
        let mut asked = self.asked.lock().expect("count");
        *asked += 1;
        let first = *asked == 1;
        let admit = match session {
            Session::Live(_) if first || self.after == After::Same => {
                Admit::Yes(viewer_with(kkt_api_agent::Scope::Server, "user-alice"))
            }
            Session::Live(_) => match self.after {
                After::Same => unreachable!("the same viewer, above"),
                After::Gone => Admit::No("access has gone".to_string()),
                After::Demote => Admit::Yes(viewer_with(kkt_api_agent::Scope::Swarm, "user-alice")),
                After::OtherUser => {
                    Admit::Yes(viewer_with(kkt_api_agent::Scope::Server, "user-other"))
                }
            },
            Session::Absent | Session::Ended => Admit::No("sign in first".to_string()),
        };
        Box::pin(std::future::ready(admit))
    }

    fn sign_in(&self, _key: &str) -> SignIn<String> {
        SignIn::Refused(SignInRefused::new("no key sign-in here"))
    }
}

impl RedirectGate for Double {
    fn start_redirect(&self) -> BoxFuture<'_, Redirect> {
        let redirect = match self.start {
            Start::ToProvider => Redirect::To {
                location: PROVIDER.to_string(),
                pending: b"kept-state".to_vec(),
            },
            Start::NotOffered => Redirect::NotOffered,
            Start::Failed => Redirect::Failed(SignInRefused::new("the provider is down")),
        };
        Box::pin(std::future::ready(redirect))
    }

    fn finish_redirect<'a>(
        &'a self,
        query: &'a str,
        pending: Vec<u8>,
    ) -> BoxFuture<'a, SignIn<String>> {
        assert_eq!(pending, b"kept-state", "what was kept comes back");
        let answer = if query.contains("denied") {
            SignIn::Refused(SignInRefused::new("the provider refused"))
        } else {
            SignIn::Admitted("alice".to_string())
        };
        Box::pin(std::future::ready(answer))
    }
}

fn config(lifetime: Duration) -> RedirectSignIn {
    RedirectSignIn {
        session_cookie: "pro_session".to_string(),
        pending_cookie: "pro_pending".to_string(),
        callback_path: "/auth/callback".to_string(),
        pending_lifetime: lifetime,
    }
}

fn sessions(access: Access) -> Arc<Sessions<String>> {
    Arc::new(Sessions::new(
        Arc::new(FixedClock::new(start_time())),
        Arc::new(SeqEntropy::new(11)),
        Settings::DEFAULT.session_lifetime,
        access,
    ))
}

fn preview() -> Arc<Preview> {
    Arc::new(
        Preview::new(
            Arc::new(FixedClock::new(start_time())),
            Arc::new(SeededEntropy::new(3)),
            PreviewSettings::DEFAULT,
            &Shutdown::new(),
        )
        .expect("the preview's constants are valid"),
    )
}

fn build_site(
    gate: Arc<Double>,
    sessions: Arc<Sessions<String>>,
    sign_in: RedirectSignIn,
) -> Router {
    router_with_redirect(
        preview() as Arc<dyn OperatorApi>,
        AllowedHosts::new(&[]).expect("loopback hosts"),
        gate,
        sessions,
        Arc::new(kkt_log::testing::CapturedLog::default()),
        Settings::DEFAULT,
        sign_in,
    )
    .expect("sign-in sessions")
}

struct Reply {
    status: StatusCode,
    location: Option<String>,
    cookies: Vec<String>,
    body: String,
}

async fn send(site: &Router, request: axum::http::Request<Body>) -> Reply {
    let response = site.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    Reply {
        status,
        location: headers
            .get("Location")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
        cookies: headers
            .get_all("Set-Cookie")
            .iter()
            .filter_map(|value| value.to_str().ok().map(str::to_string))
            .collect(),
        body: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

fn get(path: &str, cookies: &[(&str, &str)]) -> axum::http::Request<Body> {
    let mut request = HttpRequest::builder().uri(path).header("Host", "localhost");
    for (name, value) in cookies {
        request = request.header("Cookie", format!("{name}={value}"));
    }
    request.body(Body::empty()).expect("request")
}

/// The value a `Set-Cookie` in `reply` gives `name`, if it sets one.
fn cookie_value<'a>(reply: &'a Reply, name: &str) -> Option<&'a str> {
    reply.cookies.iter().find_map(|cookie| {
        cookie
            .split(';')
            .next()?
            .trim()
            .split_once('=')
            .filter(|(set, _)| *set == name)
            .map(|(_, value)| value)
    })
}

#[test]
fn open_sessions_are_refused() {
    let refused = router_with_redirect(
        preview() as Arc<dyn OperatorApi>,
        AllowedHosts::new(&[]).expect("loopback hosts"),
        Arc::new(Double::new(Start::ToProvider)),
        sessions(Access::Open),
        Arc::new(kkt_log::testing::CapturedLog::default()),
        Settings::DEFAULT,
        config(Duration::from_secs(600)),
    );
    let Err(error) = refused else {
        panic!("open sessions are refused");
    };
    assert_eq!(
        error.to_string(),
        "the page needs sessions that require sign-in"
    );
}

#[tokio::test]
async fn the_round_trip_lands_back_on_the_path_asked_for() {
    let sessions = sessions(Access::SignIn);
    let site = build_site(
        Arc::new(Double::new(Start::ToProvider)),
        sessions.clone(),
        config(Duration::from_secs(600)),
    );
    // A page that needs sign-in starts the trip and keeps its path.
    let start = send(&site, get("/history", &[])).await;
    assert_eq!(start.status, StatusCode::SEE_OTHER);
    let pending_cookie = start
        .cookies
        .iter()
        .find(|cookie| cookie.starts_with("pro_pending="))
        .expect("a pending cookie");
    assert!(pending_cookie.contains("SameSite=Lax"), "{pending_cookie}");
    assert!(pending_cookie.contains("HttpOnly"), "{pending_cookie}");
    assert!(!pending_cookie.contains("Domain"), "{pending_cookie}");
    let pending = cookie_value(&start, "pro_pending").expect("a pending ID");
    let back = send(
        &site,
        get("/auth/callback?code=ok", &[("pro_pending", pending)]),
    )
    .await;
    assert_eq!(back.location.as_deref(), Some("/history"));
    let session = cookie_value(&back, "pro_session").expect("a session ID");
    assert_eq!(
        sessions.session(Some(session)),
        Session::Live("alice".to_string())
    );
    // The session cookie the callback set, under the listener's own
    // name, admits the viewer to the page itself.
    let page = send(&site, get("/history", &[("pro_session", session)])).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);
    // There is no key form to sign in at.
    let login = send(&site, get("/login", &[])).await;
    assert_ne!(login.status, StatusCode::OK);
}

#[tokio::test]
async fn a_pending_sign_in_is_taken_once_and_not_after_its_lifetime() {
    // Taken once: the callback replayed with the same cookie is refused.
    let site = build_site(
        Arc::new(Double::new(Start::ToProvider)),
        sessions(Access::SignIn),
        config(Duration::from_secs(600)),
    );
    let start = send(&site, get("/", &[])).await;
    let pending = cookie_value(&start, "pro_pending").expect("a pending ID");
    let callback = get("/auth/callback?code=ok", &[("pro_pending", pending)]);
    let first = send(&site, callback).await;
    assert_eq!(first.status, StatusCode::SEE_OTHER, "{}", first.body);
    let replay = send(
        &site,
        get("/auth/callback?code=ok", &[("pro_pending", pending)]),
    )
    .await;
    assert_eq!(replay.status, StatusCode::BAD_REQUEST);
    assert!(replay.body.contains("already used"), "{}", replay.body);
    assert!(!replay.body.contains("name=\"key\""), "no key form");

    // And not late: a pending state past its lifetime is refused.
    let late = build_site(
        Arc::new(Double::new(Start::ToProvider)),
        sessions(Access::SignIn),
        config(Duration::ZERO),
    );
    let start = send(&late, get("/", &[])).await;
    let pending = cookie_value(&start, "pro_pending").expect("a pending ID");
    let back = send(
        &late,
        get("/auth/callback?code=ok", &[("pro_pending", pending)]),
    )
    .await;
    assert_eq!(back.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_refused_callback_signs_nobody_in() {
    let sessions = sessions(Access::SignIn);
    let site = build_site(
        Arc::new(Double::new(Start::ToProvider)),
        sessions.clone(),
        config(Duration::from_secs(600)),
    );
    let start = send(&site, get("/", &[])).await;
    let pending = cookie_value(&start, "pro_pending").expect("a pending ID");
    let back = send(
        &site,
        get("/auth/callback?denied=1", &[("pro_pending", pending)]),
    )
    .await;
    assert_eq!(back.status, StatusCode::UNAUTHORIZED);
    assert!(back.body.contains("the provider refused"), "{}", back.body);
    assert!(!back.body.contains("name=\"key\""), "no key form");
    assert!(cookie_value(&back, "pro_session").is_none());
}

#[tokio::test]
async fn a_start_that_fails_or_is_not_offered_shows_an_error_and_no_key_form() {
    for (start, words) in [
        (Start::Failed, "the provider is down"),
        (Start::NotOffered, "not offered"),
    ] {
        let site = build_site(
            Arc::new(Double::new(start)),
            sessions(Access::SignIn),
            config(Duration::from_secs(600)),
        );
        let reply = send(&site, get("/", &[])).await;
        assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(reply.body.contains(words), "{}", reply.body);
        assert!(!reply.body.contains("name=\"key\""), "no key form");
        assert!(cookie_value(&reply, "pro_session").is_none());
    }
}

#[tokio::test]
async fn an_answer_whose_viewer_is_gone_is_discarded() {
    let sessions = sessions(Access::SignIn);
    let session = sessions.start("alice".to_string());
    let mut gate = Double::new(Start::ToProvider);
    gate.after = After::Gone;
    let site = build_site(Arc::new(gate), sessions, config(Duration::from_secs(600)));
    // The request is admitted, its page is made, and the check before
    // the answer is sent refuses: the page never reaches the viewer,
    // who goes on the round trip instead.
    let reply = send(&site, get("/", &[("pro_session", &session)])).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.location.as_deref(), Some(PROVIDER));
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "the live feed has no clock; real time only bounds how long the test waits for it to end"
)]
async fn the_feed_ends_at_the_first_notice_whose_check_fails() {
    let sessions = sessions(Access::SignIn);
    let session = sessions.start("alice".to_string());
    let mut gate = Double::new(Start::ToProvider);
    gate.after = After::Gone;
    let sources = preview();
    let site = router_with_redirect(
        sources.clone() as Arc<dyn OperatorApi>,
        AllowedHosts::new(&[]).expect("loopback hosts"),
        Arc::new(gate),
        sessions,
        Arc::new(kkt_log::testing::CapturedLog::default()),
        Settings::DEFAULT,
        config(Duration::from_secs(600)),
    )
    .expect("sign-in sessions");
    let feed = {
        let site = site.clone();
        let session = session.clone();
        tokio::spawn(async move { send(&site, get("/events", &[("pro_session", &session)])).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    // A notice arrives in the viewer's swarm; the check before it is
    // sent refuses, so the feed ends without it.
    let api = sources.in_swarm_operator(SwarmId::new(PREVIEW_SWARM));
    api.create_channel_as_operator(
        Actor::Operator(kkt_api_sim::preview_viewer().operator),
        NewChannel {
            name: "after".to_string(),
            open: true,
            purpose: None,
            members: Vec::new(),
        },
    )
    .await
    .expect("a channel, and its notice");
    let reply = tokio::time::timeout(Duration::from_secs(10), feed)
        .await
        .expect("the feed ends")
        .expect("the feed task");
    assert_eq!(reply.status, StatusCode::OK);
    assert!(!reply.body.contains("after"), "{}", reply.body);
    assert!(!reply.body.contains("event:"), "{}", reply.body);
}

#[test]
fn only_a_path_on_the_pages_own_origin_is_kept() {
    let uri = |text: &str| text.parse::<Uri>().expect("a URI");
    assert_eq!(
        return_path(&uri("/history?x=1"), "/auth/callback"),
        "/history?x=1"
    );
    assert_eq!(return_path(&uri("/"), "/auth/callback"), "/");
    assert_eq!(
        return_path(&uri("//evil.example/history"), "/auth/callback"),
        "/"
    );
    assert_eq!(
        return_path(&uri("https://evil.example/history"), "/auth/callback"),
        "/history",
    );
    assert_eq!(
        return_path(&uri("/auth/callback?code=ok"), "/auth/callback"),
        "/"
    );
}

#[tokio::test]
async fn an_answer_for_a_demoted_or_different_viewer_is_discarded() {
    // Demoted to a swarm scope: the server announcement's answer is
    // discarded, and a swarm page still goes through.
    let first_sessions = sessions(Access::SignIn);
    let session = first_sessions.start("alice".to_string());
    let mut gate = Double::new(Start::ToProvider);
    gate.after = After::Demote;
    let site = build_site(
        Arc::new(gate),
        first_sessions,
        config(Duration::from_secs(600)),
    );
    let reply = send(&site, get("/announcement", &[("pro_session", &session)])).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.location.as_deref(), Some(PROVIDER));
    let page = send(&site, get("/", &[("pro_session", &session)])).await;
    assert_eq!(page.status, StatusCode::OK, "{}", page.body);

    // Another user entirely: even a swarm page is discarded.
    let other_sessions = sessions(Access::SignIn);
    let session = other_sessions.start("alice".to_string());
    let mut gate = Double::new(Start::ToProvider);
    gate.after = After::OtherUser;
    let site = build_site(
        Arc::new(gate),
        other_sessions,
        config(Duration::from_secs(600)),
    );
    let reply = send(&site, get("/", &[("pro_session", &session)])).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.location.as_deref(), Some(PROVIDER));
}
