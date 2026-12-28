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
    started: Mutex<usize>,
    /// With `After::Gone`, admissions from this count on say no.
    no_from: usize,
}

impl Double {
    fn new(start: Start) -> Double {
        Double {
            start,
            after: After::Same,
            asked: Mutex::new(0),
            started: Mutex::new(0),
            no_from: 2,
        }
    }

    fn started_count(&self) -> usize {
        *self.started.lock().expect("started count")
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
            Session::Live(_) if first || self.after == After::Same || *asked < self.no_from => {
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
        *self.started.lock().expect("started count") += 1;
        let redirect = match self.start {
            Start::ToProvider => Redirect::To {
                location: PROVIDER.to_string(),
                pending: b"kept-state".to_vec(),
            },
            Start::NotOffered => Redirect::NotOffered,
            Start::Failed => Redirect::Failed(SignInRefused::new(
                "provider refused: code=abc token=synthetic-secret-123",
            )),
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
        max_pending: 64,
        secure: false,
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
    retry_after: Option<String>,
    cache_control: Option<String>,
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
        retry_after: headers
            .get("Retry-After")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string),
        cache_control: headers
            .get("Cache-Control")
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
    assert_eq!(error, RedirectRefused::OpenAccess);
    assert_eq!(
        error.to_string(),
        "the page needs sessions that require sign-in"
    );
}

#[test]
fn redirect_sign_in_settings_are_checked_at_assembly() {
    let try_build = |sign_in: RedirectSignIn| {
        router_with_redirect(
            preview() as Arc<dyn OperatorApi>,
            AllowedHosts::new(&[]).expect("loopback hosts"),
            Arc::new(Double::new(Start::ToProvider)),
            sessions(Access::SignIn),
            Arc::new(kkt_log::testing::CapturedLog::default()),
            Settings::DEFAULT,
            sign_in,
        )
    };

    for bad in [
        "",
        "bad cookie",
        "bad;cookie",
        "bad=cookie",
        "bad,cookie",
        "bad\"cookie",
        "bad\r\ncookie",
        "non-ascii-é",
    ] {
        let mut session = config(Duration::from_secs(600));
        session.session_cookie = bad.to_string();
        assert_eq!(
            try_build(session).err(),
            Some(RedirectRefused::InvalidCookieName {
                which: "session_cookie"
            }),
            "{bad:?}"
        );
        let mut pending = config(Duration::from_secs(600));
        pending.pending_cookie = bad.to_string();
        assert_eq!(
            try_build(pending).err(),
            Some(RedirectRefused::InvalidCookieName {
                which: "pending_cookie"
            }),
            "{bad:?}"
        );
    }

    for prefixed in ["__Host-sess", "__Secure-sess", "__host-sess"] {
        let mut insecure = config(Duration::from_secs(600));
        insecure.secure = false;
        insecure.session_cookie = prefixed.to_string();
        assert_eq!(
            try_build(insecure).err(),
            Some(RedirectRefused::InsecureCookiePrefix {
                which: "session_cookie"
            }),
            "{prefixed}"
        );
        let mut secure = config(Duration::from_secs(600));
        secure.secure = true;
        secure.session_cookie = prefixed.to_string();
        assert!(try_build(secure).is_ok(), "{prefixed}");
    }

    let mut duplicate = config(Duration::from_secs(600));
    duplicate.pending_cookie = duplicate.session_cookie.clone();
    assert_eq!(
        try_build(duplicate).err(),
        Some(RedirectRefused::DuplicateCookieNames)
    );

    for bad_path in [
        "",
        "auth/callback",
        "//auth/callback",
        "/auth//callback",
        "/auth/callback/",
        "/auth/callback?x=1",
        "/auth/callback#frag",
        "/auth\\callback",
        "/auth/{id}",
        "/auth/call back",
        "/",
        "/login",
        "/logout",
        "/events",
        "/history",
        "/announcement",
        "/instructions",
        "/lanes",
        "/stale-agents",
        "/stale-agents/hide",
        "/channels/create",
        "/channels/callback",
        "/agents/callback",
        "/lanes/callback",
    ] {
        let mut sign_in = config(Duration::from_secs(600));
        sign_in.callback_path = bad_path.to_string();
        assert_eq!(
            try_build(sign_in).err(),
            Some(RedirectRefused::InvalidCallbackPath),
            "{bad_path:?}"
        );
    }

    let mut zero_lifetime = config(Duration::ZERO);
    zero_lifetime.max_pending = 8;
    assert_eq!(
        try_build(zero_lifetime).err(),
        Some(RedirectRefused::ZeroPendingLifetime)
    );

    let mut zero_cap = config(Duration::from_secs(600));
    zero_cap.max_pending = 0;
    assert_eq!(
        try_build(zero_cap).err(),
        Some(RedirectRefused::ZeroMaxPending)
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
    let session_cookie = back
        .cookies
        .iter()
        .find(|cookie| cookie.starts_with("pro_session="))
        .expect("a session cookie");
    assert!(session_cookie.contains("SameSite=Lax"), "{session_cookie}");
    assert!(session_cookie.contains("HttpOnly"), "{session_cookie}");
    assert!(!session_cookie.contains("Domain"), "{session_cookie}");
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
    let clock = Arc::new(FixedClock::new(start_time()));
    let timed_sessions = Arc::new(Sessions::new(
        clock.clone(),
        Arc::new(SeqEntropy::new(19)),
        Settings::DEFAULT.session_lifetime,
        Access::SignIn,
    ));
    let late = build_site(
        Arc::new(Double::new(Start::ToProvider)),
        timed_sessions,
        config(Duration::from_secs(60)),
    );
    let start = send(&late, get("/", &[])).await;
    let pending = cookie_value(&start, "pro_pending").expect("a pending ID");
    clock.advance(kkt_clock::Span::seconds(60));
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
    assert!(
        back.body.contains(crate::redirect::SIGN_IN_FAILED),
        "{}",
        back.body
    );
    assert!(!back.body.contains("the provider refused"), "{}", back.body);
    assert!(!back.body.contains("name=\"key\""), "no key form");
    assert!(cookie_value(&back, "pro_session").is_none());
}

#[tokio::test]
async fn a_start_that_fails_or_is_not_offered_shows_an_error_and_no_key_form() {
    for start in [Start::Failed, Start::NotOffered] {
        let log = Arc::new(kkt_log::testing::CapturedLog::default());
        let site = router_with_redirect(
            preview() as Arc<dyn OperatorApi>,
            AllowedHosts::new(&[]).expect("loopback hosts"),
            Arc::new(Double::new(start)),
            sessions(Access::SignIn),
            log.clone(),
            Settings::DEFAULT,
            config(Duration::from_secs(600)),
        )
        .expect("sign-in sessions");
        let reply = send(&site, get("/", &[])).await;
        assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
        // The browser gets one fixed sentence. The gate's own text —
        // an internal detail — stays out of the answer...
        assert!(
            reply.body.contains(crate::redirect::SIGN_IN_FAILED),
            "{}",
            reply.body
        );
        assert!(
            !reply.body.contains("the provider is down"),
            "{}",
            reply.body
        );
        assert!(!reply.body.contains("not offered"), "{}", reply.body);
        assert!(!reply.body.contains("name=\"key\""), "no key form");
        assert!(cookie_value(&reply, "pro_session").is_none());
        // ...and the log holds only the step and a fixed kind: the
        // gate's text is in neither place.
        let logged = format!("{:?}", log.entries());
        assert!(!logged.contains("synthetic-secret-123"), "{logged}");
        assert!(!logged.contains("provider refused"), "{logged}");
        assert!(!logged.contains("not offered"), "{logged}");
        if start == Start::Failed {
            assert!(logged.contains("failed"), "{logged}");
        }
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
    gate.no_from = 3;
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
    // An absolute-form target has an authority: not the page's own.
    assert_eq!(
        return_path(&uri("https://evil.example/history"), "/auth/callback"),
        "/"
    );
    assert_eq!(
        return_path(&uri("/auth/callback?code=ok"), "/auth/callback"),
        "/"
    );
    // A backslash, which a browser reads as a separator.
    assert_eq!(return_path(&uri("/a\\b"), "/auth/callback"), "/");
    assert_eq!(return_path(&uri("/\\evil.example"), "/auth/callback"), "/");
    // The logout would end the session the callback just started.
    assert_eq!(return_path(&uri("/logout"), "/auth/callback"), "/");
    assert_eq!(return_path(&uri("/logout?next=/"), "/auth/callback"), "/");
}

#[tokio::test]
async fn an_answer_for_a_demoted_or_different_viewer_is_discarded() {
    // Each protected answer gets its own admission at the server's
    // scope, so the demotion lands while that answer is pending, not
    // before the request was admitted.
    async fn demoted(path: &str) -> Reply {
        let sessions = sessions(Access::SignIn);
        let session = sessions.start("alice".to_string());
        let mut gate = Double::new(Start::ToProvider);
        gate.after = After::Demote;
        let site = build_site(Arc::new(gate), sessions, config(Duration::from_secs(600)));
        send(&site, get(path, &[("pro_session", &session)])).await
    }
    for path in ["/announcement", "/history", "/", "/lanes"] {
        let reply = demoted(path).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{path}");
        assert_eq!(reply.location.as_deref(), Some(PROVIDER), "{path}");
    }
    // A page that read only its swarm's records still goes through.
    let reply = demoted("/stale-agents").await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);

    // Another user entirely: even a swarm page is discarded.
    let sessions = sessions(Access::SignIn);
    let session = sessions.start("alice".to_string());
    let mut gate = Double::new(Start::ToProvider);
    gate.after = After::OtherUser;
    let site = build_site(Arc::new(gate), sessions, config(Duration::from_secs(600)));
    let reply = send(&site, get("/", &[("pro_session", &session)])).await;
    assert_eq!(reply.status, StatusCode::SEE_OTHER);
    assert_eq!(reply.location.as_deref(), Some(PROVIDER));
}

#[tokio::test]
async fn a_feed_whose_first_check_fails_is_refused() {
    let sessions = sessions(Access::SignIn);
    let session = sessions.start("alice".to_string());
    let mut gate = Double::new(Start::ToProvider);
    gate.after = After::Gone;
    let site = build_site(Arc::new(gate), sessions, config(Duration::from_secs(600)));
    let reply = send(&site, get("/events", &[("pro_session", &session)])).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

/// A callback with no pending cookie — a browser that never started
/// the trip — is refused and signs nobody in.
#[tokio::test]
async fn a_callback_without_the_initiating_cookie_is_refused() {
    let site = build_site(
        Arc::new(Double::new(Start::ToProvider)),
        sessions(Access::SignIn),
        config(Duration::from_secs(600)),
    );
    let reply = send(&site, get("/auth/callback?code=ok", &[])).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert!(cookie_value(&reply, "pro_session").is_none());
    assert!(!reply.body.contains("name=\"key\""), "no key form");
}

fn post(path: &str, cookies: &[(&str, &str)], form: String) -> axum::http::Request<Body> {
    let mut request = HttpRequest::builder()
        .method("POST")
        .uri(path)
        .header("Host", "localhost")
        .header("Origin", "http://localhost")
        .header("Content-Type", "application/x-www-form-urlencoded");
    for (name, value) in cookies {
        request = request.header("Cookie", format!("{name}={value}"));
    }
    request.body(Body::from(form)).expect("request")
}

/// Signing out ends a live session whatever the gate says of it now,
/// and an open feed — idle, with no notice coming — closes at once.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "the live feed has no clock; real time only bounds how long the test waits for it to close"
)]
async fn signing_out_ends_the_session_and_closes_an_idle_feed() {
    let first = sessions(Access::SignIn);
    let session = first.start("alice".to_string());
    let token = first
        .form_token(Some(&session))
        .expect("a live session's form token");
    let site = build_site(
        Arc::new(Double::new(Start::ToProvider)),
        first.clone(),
        config(Duration::from_secs(600)),
    );
    let feed = {
        let site = site.clone();
        let session = session.clone();
        tokio::spawn(async move { send(&site, get("/events", &[("pro_session", &session)])).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    let out = send(
        &site,
        post(
            "/logout",
            &[("pro_session", &session)],
            format!("form_token={token}"),
        ),
    )
    .await;
    assert_eq!(out.status, StatusCode::SEE_OTHER);
    assert_eq!(first.session(Some(&session)), Session::Ended);
    let reply = tokio::time::timeout(Duration::from_secs(10), feed)
        .await
        .expect("the feed closes at once")
        .expect("the feed task");
    assert_eq!(reply.status, StatusCode::OK);
    assert!(!reply.body.contains("event:"), "{}", reply.body);

    // And signing out ends a live session even when the gate no
    // longer admits its holder at all.
    let other = sessions(Access::SignIn);
    let session = other.start("alice".to_string());
    let token = other
        .form_token(Some(&session))
        .expect("a live session's form token");
    let mut gate = Double::new(Start::ToProvider);
    gate.after = After::Gone;
    let site = build_site(
        Arc::new(gate),
        other.clone(),
        config(Duration::from_secs(600)),
    );
    let out = send(
        &site,
        post(
            "/logout",
            &[("pro_session", &session)],
            format!("form_token={token}"),
        ),
    )
    .await;
    assert_eq!(out.status, StatusCode::SEE_OTHER);
    assert_eq!(other.session(Some(&session)), Session::Ended);
}

/// Every change on the redirect page is a `POST` with its form
/// token: without it, signing out (and any other change) is refused
/// and nothing happens.
#[tokio::test]
async fn a_post_without_its_form_token_changes_nothing() {
    let sessions = sessions(Access::SignIn);
    let session = sessions.start("alice".to_string());
    let site = build_site(
        Arc::new(Double::new(Start::ToProvider)),
        sessions.clone(),
        config(Duration::from_secs(600)),
    );
    let out = send(
        &site,
        post("/logout", &[("pro_session", &session)], String::new()),
    )
    .await;
    assert_eq!(out.status, StatusCode::FORBIDDEN);
    assert_eq!(
        sessions.session(Some(&session)),
        Session::Live("alice".to_string()),
        "the session is untouched"
    );
    let create = send(
        &site,
        post(
            "/channels/create",
            &[("pro_session", &session)],
            "name=nope&open=1".to_string(),
        ),
    )
    .await;
    assert_eq!(create.status, StatusCode::FORBIDDEN);
}

/// A gate for the browser test: any live session admits the preview's
/// viewer, and the provider is the test's second site.
struct BrowserGate {
    location: String,
    finished: std::sync::atomic::AtomicUsize,
}

impl Gate for BrowserGate {
    type SignedIn = String;

    fn admits(&self, session: Session<String>) -> BoxFuture<'_, Admit<Viewer>> {
        let admit = match session {
            Session::Live(_) => Admit::Yes(viewer_with(kkt_api_agent::Scope::Server, "user-alice")),
            Session::Absent | Session::Ended => Admit::No("sign in first".to_string()),
        };
        Box::pin(std::future::ready(admit))
    }

    fn sign_in(&self, _key: &str) -> SignIn<String> {
        SignIn::Refused(SignInRefused::new("no key sign-in here"))
    }
}

impl RedirectGate for BrowserGate {
    fn start_redirect(&self) -> BoxFuture<'_, Redirect> {
        let redirect = Redirect::To {
            location: self.location.clone(),
            pending: b"kept-state".to_vec(),
        };
        Box::pin(std::future::ready(redirect))
    }

    fn finish_redirect<'a>(
        &'a self,
        _query: &'a str,
        _pending: Vec<u8>,
    ) -> BoxFuture<'a, SignIn<String>> {
        self.finished
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(std::future::ready(SignIn::Admitted("alice".to_string())))
    }
}

/// A Chromium binary for the browser test, when this machine has one:
/// `KKT_TEST_CHROMIUM`, then the usual names, then a Playwright cache.
fn chromium() -> Option<std::path::PathBuf> {
    if let Some(path) = std::env::var_os("KKT_TEST_CHROMIUM") {
        return Some(std::path::PathBuf::from(path));
    }
    for name in ["google-chrome", "chromium", "chromium-browser"] {
        if let Ok(found) = std::process::Command::new("which").arg(name).output()
            && found.status.success()
        {
            let text = String::from_utf8_lossy(&found.stdout);
            if let Some(line) = text.lines().next() {
                return Some(std::path::PathBuf::from(line.trim()));
            }
        }
    }
    let home = std::env::var_os("HOME")?;
    let cache = std::path::PathBuf::from(home).join(".cache/ms-playwright");
    let mut candidates: Vec<std::path::PathBuf> = std::fs::read_dir(cache)
        .ok()?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .flat_map(|folder| {
            [
                folder.join("chrome-headless-shell-linux-arm64/chrome-headless-shell"),
                folder.join("chrome-headless-shell-linux-arm64/headless_shell"),
                folder.join("chrome-linux/headless_shell"),
                folder.join("chrome-linux/chrome"),
                folder.join("chrome-linux-arm64/chrome"),
            ]
        })
        .filter(|path| path.exists())
        .collect();
    candidates.sort();
    candidates.into_iter().next()
}

#[expect(
    clippy::disallowed_methods,
    reason = "real time bounds the external Chromium process so a broken navigation cannot hang CI"
)]
async fn run_chromium(
    browser: &std::path::Path,
    tmp_dir: &std::path::Path,
    args: &[&str],
) -> std::process::Output {
    use tokio::io::AsyncReadExt as _;
    let mut child = tokio::process::Command::new(browser)
        .args(args)
        .env("TMPDIR", tmp_dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("Chromium starts");
    let mut stdout = child.stdout.take().expect("Chromium stdout");
    let mut stderr = child.stderr.take().expect("Chromium stderr");
    let result = tokio::time::timeout(Duration::from_secs(30), async {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let (status, r1, r2) = tokio::join!(
            child.wait(),
            stdout.read_to_end(&mut out),
            stderr.read_to_end(&mut err),
        );
        r1.expect("read Chromium stdout");
        r2.expect("read Chromium stderr");
        std::process::Output {
            status: status.expect("wait for Chromium"),
            stdout: out,
            stderr: err,
        }
    })
    .await;
    if let Ok(output) = result {
        assert!(
            output.status.success(),
            "Chromium exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        output
    } else {
        let _ = child.kill().await;
        let _ = child.wait().await;
        panic!("Chromium timed out after 30s");
    }
}

/// The whole round trip in a real browser, across two sites: the page
/// on one host, the provider on another. Only the browser can say
/// whether the session cookie set at the callback is carried into the
/// page after the cross-site return; a hand-supplied cookie in a test
/// request cannot. Without a Chromium on the machine the test says
/// so and does not run; `KKT_TEST_CHROMIUM` names one.
#[tokio::test]
async fn the_browser_round_trip_across_two_sites() {
    use axum::routing::get as route_get;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let Some(browser) = chromium() else {
        // The required CI step sets KKT_TEST_BROWSER_REQUIRED: there,
        // and only there, a missing browser is a failure, not a skip.
        assert!(
            std::env::var_os("KKT_TEST_BROWSER_REQUIRED").is_none(),
            "no Chromium found, and this run requires one (set KKT_TEST_CHROMIUM)"
        );
        eprintln!("no Chromium found (set KKT_TEST_CHROMIUM); browser round trip not run");
        return;
    };
    let page_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("page listener");
    let page_addr = page_listener.local_addr().expect("page address");
    // The provider is a site of its own: it loads a document, and
    // the document navigates to the callback, as a real provider's
    // page sends the browser back. A bare redirect from the provider
    // would not test the cookie in the same way. A second call stops on
    // a terminal page with no script, so a withheld session cookie
    // fails at once instead of looping.
    let authorize_calls = Arc::new(AtomicUsize::new(0));
    let authorize_seen = authorize_calls.clone();
    let provider = axum::Router::new()
        .route(
            "/authorize",
            route_get(move || {
                let calls = authorize_seen.clone();
                async move {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        axum::response::Html(format!(
                            "<!doctype html><title>Provider</title>                 <p>signing you in</p>                 <script>location.replace('http://page.test:{}/auth/callback?code=ok')</script>",
                            page_addr.port()
                        ))
                    } else {
                        axum::response::Html(
                            "<!doctype html><title>Provider</title><p>Unexpected second sign-in</p>"
                                .to_string(),
                        )
                    }
                }
            }),
        )
        .route(
            "/go",
            route_get(move || async move {
                axum::response::Html(format!(
                    "<!doctype html><title>Provider</title>                 <p>back to the page</p>                 <script>location.replace('http://page.test:{}/history')</script>",
                    page_addr.port()
                ))
            }),
        );
    let provider_listener = tokio::net::TcpListener::bind("127.0.0.2:0")
        .await
        .expect("provider listener");
    let provider_addr = provider_listener.local_addr().expect("provider address");
    let gate = Arc::new(BrowserGate {
        location: format!("http://provider.test:{}/authorize", provider_addr.port()),
        finished: AtomicUsize::new(0),
    });
    let site = router_with_redirect(
        preview() as Arc<dyn OperatorApi>,
        AllowedHosts::new(&["page.test".to_string()]).expect("the page\u{2019}s host"),
        gate.clone(),
        sessions(Access::SignIn),
        Arc::new(kkt_log::testing::CapturedLog::default()),
        Settings::DEFAULT,
        config(Duration::from_secs(600)),
    )
    .expect("sign-in sessions");
    let page_server = tokio::spawn(async move {
        axum::serve(page_listener, site).await.expect("page server");
    });
    let provider_server = tokio::spawn(async move {
        axum::serve(provider_listener, provider)
            .await
            .expect("provider server");
    });

    // Scratch lives under target/, as the repo's tests keep it: the
    // system temp dir may be read-only where tests run. Keep folder
    // names short so Chromium's Unix domain sockets stay below 108 bytes.
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("../../target"));
    let scratch = target.join(format!("tmp/b-{}", std::process::id()));
    let profile = scratch.join("p");
    let browser_tmp = scratch.join("t");
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&profile).expect("a browser profile");
    std::fs::create_dir_all(&browser_tmp).expect("a browser temp folder");
    let host_rules = "--host-resolver-rules=MAP page.test 127.0.0.1, MAP provider.test 127.0.0.2";
    let profile_arg = format!("--user-data-dir={}", profile.display());
    let history_url = format!("http://page.test:{}/history", page_addr.port());
    let output = run_chromium(
        &browser,
        &browser_tmp,
        &[
            "--headless",
            "--disable-gpu",
            "--no-sandbox",
            "--dump-dom",
            host_rules,
            &profile_arg,
            &history_url,
        ],
    )
    .await;
    let dom = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        gate.finished.load(Ordering::SeqCst),
        1,
        "the callback completed once"
    );
    assert!(
        dom.contains("Upgrade history"),
        "the browser ends on the authenticated history, not in a sign-in loop: {dom}"
    );
    assert!(
        !dom.contains("Provider"),
        "the browser ends on the authenticated history, not in a sign-in loop: {dom}"
    );
    assert_eq!(
        authorize_calls.load(Ordering::SeqCst),
        1,
        "authorize was visited once"
    );
    // A second visit, initiated from the provider's site: the session
    // cookie must be carried on that cross-site top-level request
    // too. A `Strict` cookie is withheld there, and the visit falls
    // back into sign-in; `Lax` is sent, as it must be.
    let go_url = format!("http://provider.test:{}/go", provider_addr.port());
    let output = run_chromium(
        &browser,
        &browser_tmp,
        &[
            "--headless",
            "--disable-gpu",
            "--no-sandbox",
            "--dump-dom",
            host_rules,
            &profile_arg,
            &go_url,
        ],
    )
    .await;
    let dom = String::from_utf8_lossy(&output.stdout);
    assert!(
        dom.contains("Upgrade history"),
        "the session cookie is carried on a cross-site visit: {dom}"
    );
    assert_eq!(
        gate.finished.load(Ordering::SeqCst),
        1,
        "no second sign-in was needed"
    );
    assert_eq!(
        authorize_calls.load(Ordering::SeqCst),
        1,
        "no second authorize request was made"
    );
    assert!(
        !dom.contains("ERR_TOO_MANY_REDIRECTS"),
        "the browser ends on the authenticated history, not in a sign-in loop: {dom}"
    );
    page_server.abort();
    provider_server.abort();
    let _ = std::fs::remove_dir_all(&scratch);
}

/// With `secure` configured, the pending cookie is cleared with the
/// `Secure` it was set with, so the browser deletes it.
#[tokio::test]
async fn a_cleared_pending_cookie_keeps_its_secure_mark() {
    let mut sign_in = config(Duration::from_secs(600));
    sign_in.secure = true;
    let site = build_site(
        Arc::new(Double::new(Start::ToProvider)),
        sessions(Access::SignIn),
        sign_in,
    );
    let start = send(&site, get("/", &[])).await;
    let pending = cookie_value(&start, "pro_pending").expect("a pending ID");
    let set = start
        .cookies
        .iter()
        .find(|cookie| cookie.starts_with("pro_pending="))
        .expect("a pending cookie");
    assert!(set.contains("Secure"), "{set}");
    let back = send(
        &site,
        get("/auth/callback?code=ok", &[("pro_pending", pending)]),
    )
    .await;
    let cleared = back
        .cookies
        .iter()
        .find(|cookie| cookie.starts_with("pro_pending="))
        .expect("the pending cookie is cleared");
    assert!(cleared.contains("Secure"), "{cleared}");
    assert!(cleared.contains("Max-Age=0"), "{cleared}");
}

/// Every write route refuses a `POST` without its form token and
/// changes nothing; the reads change nothing either, which is what
/// makes the session cookie's `Lax` safe.
#[tokio::test]
async fn every_write_needs_its_token_and_reads_change_nothing() {
    let sources = preview();
    let sessions = sessions(Access::SignIn);
    let session = sessions.start("alice".to_string());
    let site = router_with_redirect(
        sources.clone() as Arc<dyn OperatorApi>,
        AllowedHosts::new(&[]).expect("loopback hosts"),
        Arc::new(Double::new(Start::ToProvider)),
        sessions,
        Arc::new(kkt_log::testing::CapturedLog::default()),
        Settings::DEFAULT,
        config(Duration::from_secs(600)),
    )
    .expect("sign-in sessions");
    let operator = kkt_api_sim::preview_viewer().operator;
    let api = sources.in_swarm_operator(SwarmId::new(PREVIEW_SWARM));
    let before = api
        .overview(
            &operator,
            crate::WEB_ACTIVITY_WINDOW,
            crate::WEB_ACTIVITY_BUCKET,
        )
        .await
        .expect("overview");
    let channel = before
        .channels
        .first()
        .map(|activity| activity.info.id.clone())
        .expect("a channel in the preview world");
    let agent = before
        .agents
        .first()
        .map(|activity| activity.info.handle.clone())
        .expect("an agent in the preview world");
    let lane = api
        .lanes(&operator)
        .await
        .ok()
        .and_then(|lanes| lanes.first().map(|lane| lane.name.clone()));

    // Every write route, without a form token.
    let mut writes = vec![
        "/channels/create".to_string(),
        format!("/channels/{channel}/purpose"),
        format!("/channels/{channel}/visibility"),
        format!("/channels/{channel}/members/add"),
        format!("/channels/{channel}/members/remove"),
        format!("/channels/{channel}/owner"),
        format!("/channels/{channel}/hide"),
        "/announcement".to_string(),
        "/lanes".to_string(),
        "/logout".to_string(),
    ];
    if let Some(lane) = &lane {
        writes.push(format!("/lanes/{lane}"));
        writes.push(format!("/lanes/{lane}/retire"));
    }
    // Fields enough for each route's form to parse; the token is
    // the empty one no page issued.
    let form = "name=x&open=1&text=t&description=d&purpose=p&handle=amber-falcon&owner=amber-falcon&chosen=&hours=24"
        .to_string();
    for path in &writes {
        let reply = send(
            &site,
            post(path, &[("pro_session", &session)], form.clone()),
        )
        .await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{path}");
    }

    // The reads, with the session: none of them changes the world.
    for path in [
        "/",
        "/history",
        "/announcement",
        "/lanes",
        "/stale-agents",
        &format!("/channels/{channel}"),
        &format!("/agents/{agent}"),
    ] {
        let reply = send(&site, get(path, &[("pro_session", &session)])).await;
        assert_eq!(reply.status, StatusCode::OK, "{path}: {}", reply.body);
    }
    let after = api
        .overview(
            &operator,
            crate::WEB_ACTIVITY_WINDOW,
            crate::WEB_ACTIVITY_BUCKET,
        )
        .await
        .expect("overview");
    let ids = |overview: &kkt_api_operator::Overview| {
        overview
            .channels
            .iter()
            .map(|activity| activity.info.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&after), ids(&before), "no channel was made or hidden");
    assert_eq!(
        after.agents.len(),
        before.agents.len(),
        "no agent was hidden"
    );
}

/// The redirect page neither offers nor serves the key-mode routes that
/// hide avatars or issue recovery codes, even to a signed-in viewer
/// presenting a valid form token.
#[tokio::test]
async fn avatar_hiding_and_recovery_code_routes_are_absent() {
    let sources = preview();
    let sessions = sessions(Access::SignIn);
    let session = sessions.start("alice".to_string());
    let token = sessions
        .form_token(Some(&session))
        .expect("a live session's form token");
    let site = router_with_redirect(
        sources.clone() as Arc<dyn OperatorApi>,
        AllowedHosts::new(&[]).expect("loopback hosts"),
        Arc::new(Double::new(Start::ToProvider)),
        sessions,
        Arc::new(kkt_log::testing::CapturedLog::default()),
        Settings::DEFAULT,
        config(Duration::from_secs(600)),
    )
    .expect("sign-in sessions");
    let operator = kkt_api_sim::preview_viewer().operator;
    let api = sources.in_swarm_operator(SwarmId::new(PREVIEW_SWARM));
    let before = api
        .overview(
            &operator,
            crate::WEB_ACTIVITY_WINDOW,
            crate::WEB_ACTIVITY_BUCKET,
        )
        .await
        .expect("overview");
    let agent = before
        .agents
        .iter()
        .find(|activity| activity.channels.is_empty())
        .or_else(|| before.agents.first())
        .map(|activity| activity.info.handle.clone())
        .expect("an agent in the preview world");

    for (path, extra) in [
        (format!("/agents/{agent}/hide"), String::new()),
        (format!("/agents/{agent}/recovery-code"), String::new()),
        (
            "/stale-agents/hide".to_string(),
            format!("&hours=1&agent_{agent}=yes"),
        ),
    ] {
        let reply = send(
            &site,
            post(
                &path,
                &[("pro_session", &session)],
                format!("form_token={token}{extra}"),
            ),
        )
        .await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}");
    }

    for path in [
        "/".to_string(),
        format!("/agents/{agent}"),
        "/stale-agents?hours=1".to_string(),
    ] {
        let reply = send(&site, get(&path, &[("pro_session", &session)])).await;
        assert_eq!(reply.status, StatusCode::OK, "{path}");
        for absent in [
            "/hide\"",
            "/recovery-code\"",
            "/stale-agents/hide",
            "Issue a new recovery code",
            "Hide agent and revoke access",
        ] {
            if absent == "/hide\"" && path.starts_with("/channels/") {
                continue;
            }
            assert!(
                !reply.body.contains(absent),
                "{path} must not offer {absent}"
            );
        }
    }

    let after = api
        .overview(
            &operator,
            crate::WEB_ACTIVITY_WINDOW,
            crate::WEB_ACTIVITY_BUCKET,
        )
        .await
        .expect("overview");
    let handles = |overview: &kkt_api_operator::Overview| {
        overview
            .agents
            .iter()
            .map(|activity| activity.info.handle.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(handles(&after), handles(&before), "no agent was hidden");
}

/// The preview, with a subscription that always fails: for the feed's
/// error answer, which is checked before it is sent like any other.
struct NoSubscribe {
    inner: Arc<Preview>,
}

impl kkt_api_agent::Api for NoSubscribe {
    fn in_swarm(&self, swarm: SwarmId) -> Arc<dyn kkt_api_agent::Api> {
        self.inner.in_swarm(swarm)
    }
    fn limits(&self) -> kkt_api_agent::Limits {
        self.inner.limits()
    }
    fn current_server_announcement(
        &self,
    ) -> kkt_api_agent::Answer<'_, Option<kkt_api_agent::ServerAnnouncement>> {
        self.inner.current_server_announcement()
    }
    fn reply_announcements<'a>(
        &'a self,
        handle: Option<&'a str>,
        owner: &'a kkt_api_agent::UserId,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::ReplyAnnouncements> {
        self.inner.reply_announcements(handle, owner)
    }
}

impl kkt_api_agent::Agents for NoSubscribe {
    fn authenticate<'a>(
        &'a self,
        token: Option<&'a str>,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::Agent> {
        self.inner.authenticate(token)
    }
    fn register_with_client(
        &self,
        client: Option<kkt_api_agent::ClientInfo>,
        proposed: Option<String>,
        lane: Option<String>,
    ) -> kkt_api_agent::Answer<'_, kkt_api_agent::Registration> {
        self.inner.register_with_client(client, proposed, lane)
    }
    fn register_owned(
        &self,
        owner: kkt_api_agent::UserId,
        client: Option<kkt_api_agent::ClientInfo>,
        proposed: Option<String>,
        lane: Option<String>,
    ) -> kkt_api_agent::Answer<'_, kkt_api_agent::Registration> {
        self.inner.register_owned(owner, client, proposed, lane)
    }
    fn reclaim_with_client(
        &self,
        handle: String,
        recovery_code: String,
        client: Option<kkt_api_agent::ClientInfo>,
        lane: Option<String>,
    ) -> kkt_api_agent::Answer<'_, kkt_api_agent::Reclaimed> {
        self.inner
            .reclaim_with_client(handle, recovery_code, client, lane)
    }
    fn unregister<'a>(&'a self, me: &'a kkt_api_agent::Agent) -> kkt_api_agent::Answer<'a, ()> {
        self.inner.unregister(me)
    }
    fn set_description<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        text: String,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::AgentInfo> {
        self.inner.set_description(me, text)
    }
    fn list_agents<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        query: Option<String>,
        lane: Option<String>,
        limit: usize,
        cursor: Option<String>,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::Page<kkt_api_agent::AgentInfo>> {
        self.inner.list_agents(me, query, lane, limit, cursor)
    }
}

impl kkt_api_agent::Channels for NoSubscribe {
    fn create_channel<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        new: NewChannel,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::ChannelInfo> {
        self.inner.create_channel(me, new)
    }
    fn list_channels<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        q: kkt_api_agent::ChannelQuery,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::Page<kkt_api_agent::ChannelInfo>> {
        self.inner.list_channels(me, q)
    }
    fn join_channel<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        channel_id: String,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::ChannelInfo> {
        self.inner.join_channel(me, channel_id)
    }
    fn leave_channel<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        channel_id: String,
    ) -> kkt_api_agent::Answer<'a, ()> {
        self.inner.leave_channel(me, channel_id)
    }
    fn add_to_channel<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        channel_id: String,
        agents: Vec<String>,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::Members> {
        self.inner.add_to_channel(me, channel_id, agents)
    }
    fn remove_from_channel<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        channel_id: String,
        agent: String,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::Members> {
        self.inner.remove_from_channel(me, channel_id, agent)
    }
    fn transfer_owner<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        channel_id: String,
        agent: String,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::ChannelInfo> {
        self.inner.transfer_owner(me, channel_id, agent)
    }
    fn set_purpose(
        &self,
        actor: Actor,
        channel_id: String,
        purpose: String,
    ) -> kkt_api_agent::Answer<'_, kkt_api_agent::ChannelInfo> {
        self.inner.set_purpose(actor, channel_id, purpose)
    }
    fn set_note<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        channel_id: String,
        text: String,
    ) -> kkt_api_agent::Answer<'a, ()> {
        self.inner.set_note(me, channel_id, text)
    }
    fn get_note<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        channel_id: String,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::ChannelNote> {
        self.inner.get_note(me, channel_id)
    }
    fn hide_channel<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        channel_id: String,
    ) -> kkt_api_agent::Answer<'a, ()> {
        self.inner.hide_channel(me, channel_id)
    }
    fn list_members<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        channel_id: String,
        limit: usize,
        cursor: Option<String>,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::Members> {
        self.inner.list_members(me, channel_id, limit, cursor)
    }
}

impl kkt_api_agent::Messages for NoSubscribe {
    fn send<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        channel_id: String,
        body: String,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::Message> {
        self.inner.send(me, channel_id, body)
    }
    fn read<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        q: kkt_api_agent::ReadQuery,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::MessagePage> {
        self.inner.read(me, q)
    }
    fn get_message<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        id: i64,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::Message> {
        self.inner.get_message(me, id)
    }
    fn search<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        q: kkt_api_agent::SearchQuery,
    ) -> kkt_api_agent::Answer<'a, Vec<kkt_api_agent::SearchHit>> {
        self.inner.search(me, q)
    }
    fn activity<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        after_id: i64,
    ) -> kkt_api_agent::Answer<'a, Vec<kkt_api_agent::ActivityRow>> {
        self.inner.activity(me, after_id)
    }
    fn wait_for_messages<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        q: kkt_api_agent::WaitQuery,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::WaitResult> {
        self.inner.wait_for_messages(me, q)
    }
}

impl kkt_api_agent::Memory for NoSubscribe {
    fn remember<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        name: String,
        text: String,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::MemorySaved> {
        self.inner.remember(me, name, text)
    }
    fn recall<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        name: String,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::MemoryEntry> {
        self.inner.recall(me, name)
    }
    fn forget<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        name: String,
    ) -> kkt_api_agent::Answer<'a, ()> {
        self.inner.forget(me, name)
    }
    fn list_memories<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        limit: usize,
        cursor: Option<String>,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::MemoryList> {
        self.inner.list_memories(me, limit, cursor)
    }
}

impl kkt_api_agent::Lanes for NoSubscribe {
    fn held_lane<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
    ) -> kkt_api_agent::Answer<'a, Option<kkt_api_agent::HeldLane>> {
        self.inner.held_lane(me)
    }
    fn take_lane<'a>(
        &'a self,
        me: &'a kkt_api_agent::Agent,
        lane: Option<String>,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::LaneTaking> {
        self.inner.take_lane(me, lane)
    }
    fn takeable_lanes_page(
        &self,
        limit: usize,
        cursor: Option<String>,
    ) -> kkt_api_agent::Answer<'_, kkt_api_agent::Page<kkt_api_agent::Lane>> {
        self.inner.takeable_lanes_page(limit, cursor)
    }
    fn takeable_lanes_in(
        &self,
        org: kkt_api_agent::OrgId,
        limit: usize,
        cursor: Option<String>,
    ) -> kkt_api_agent::Answer<'_, kkt_api_agent::Page<kkt_api_agent::Lane>> {
        self.inner.takeable_lanes_in(org, limit, cursor)
    }
}

impl kkt_api_operator::Views for NoSubscribe {
    fn overview<'a>(
        &'a self,
        operator: &'a kkt_api_agent::Operator,
        window: Duration,
        bucket: Duration,
    ) -> kkt_api_agent::Answer<'a, kkt_api_operator::Overview> {
        self.inner.overview(operator, window, bucket)
    }
    fn hidden_channels<'a>(
        &'a self,
        operator: &'a kkt_api_agent::Operator,
        window: Duration,
        bucket: Duration,
    ) -> kkt_api_agent::Answer<'a, Vec<kkt_api_operator::ChannelActivity>> {
        self.inner.hidden_channels(operator, window, bucket)
    }
    fn channel_view<'a>(
        &'a self,
        operator: &'a kkt_api_agent::Operator,
        id: String,
        before_id: Option<i64>,
        page_messages: usize,
    ) -> kkt_api_agent::Answer<'a, kkt_api_operator::ChannelView> {
        self.inner
            .channel_view(operator, id, before_id, page_messages)
    }
    fn agent_view<'a>(
        &'a self,
        operator: &'a kkt_api_agent::Operator,
        handle: String,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::AgentView> {
        self.inner.agent_view(operator, handle)
    }
    fn subscribe<'a>(
        &'a self,
        _operator: &'a kkt_api_agent::Operator,
    ) -> kkt_api_agent::Answer<'a, Box<dyn kkt_api_operator::Notices>> {
        Box::pin(std::future::ready(Err(kkt_api_agent::RuleError::new(
            kkt_api_agent::Code::Internal,
            "no subscription in this test",
        ))))
    }
}

impl kkt_api_operator::Changes for NoSubscribe {
    fn create_channel_as_operator(
        &self,
        actor: Actor,
        new: NewChannel,
    ) -> kkt_api_agent::Answer<'_, kkt_api_agent::ChannelInfo> {
        self.inner.create_channel_as_operator(actor, new)
    }
    fn change_channel(
        &self,
        actor: Actor,
        channel_id: String,
        change: kkt_api_operator::ChannelChange,
    ) -> kkt_api_agent::Answer<'_, ()> {
        self.inner.change_channel(actor, channel_id, change)
    }
    fn hide_agent(&self, actor: Actor, handle: String) -> kkt_api_agent::Answer<'_, ()> {
        self.inner.hide_agent(actor, handle)
    }
    fn stale_agents<'a>(
        &'a self,
        operator: &'a kkt_api_agent::Operator,
        idle: Duration,
    ) -> kkt_api_agent::Answer<'a, Vec<kkt_api_operator::StaleAgent>> {
        self.inner.stale_agents(operator, idle)
    }
    fn hide_stale_agents(
        &self,
        actor: Actor,
        idle: Duration,
        chosen: Vec<String>,
    ) -> kkt_api_agent::Answer<'_, kkt_api_operator::StaleHidden> {
        self.inner.hide_stale_agents(actor, idle, chosen)
    }
    fn new_recovery_code<'a>(
        &'a self,
        operator: &'a kkt_api_agent::Operator,
        handle: String,
    ) -> kkt_api_agent::Answer<'a, String> {
        self.inner.new_recovery_code(operator, handle)
    }
}

impl kkt_api_operator::Lanes for NoSubscribe {
    fn lanes<'a>(
        &'a self,
        operator: &'a kkt_api_agent::Operator,
    ) -> kkt_api_agent::Answer<'a, Vec<kkt_api_agent::Lane>> {
        self.inner.lanes(operator)
    }
    fn lanes_page<'a>(
        &'a self,
        operator: &'a kkt_api_agent::Operator,
        limit: usize,
        cursor: Option<String>,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::Page<kkt_api_agent::Lane>> {
        self.inner.lanes_page(operator, limit, cursor)
    }
    fn lane<'a>(
        &'a self,
        operator: &'a kkt_api_agent::Operator,
        name: String,
    ) -> kkt_api_agent::Answer<'a, kkt_api_agent::Lane> {
        self.inner.lane(operator, name)
    }
    fn lane_history<'a>(
        &'a self,
        operator: &'a kkt_api_agent::Operator,
        name: String,
    ) -> kkt_api_agent::Answer<'a, kkt_api_operator::LaneHistory> {
        self.inner.lane_history(operator, name)
    }
    fn save_lane(
        &self,
        actor: Actor,
        save: kkt_api_operator::LaneSave,
    ) -> kkt_api_agent::Answer<'_, kkt_api_agent::Lane> {
        self.inner.save_lane(actor, save)
    }
    fn create_lane(
        &self,
        actor: Actor,
        save: kkt_api_operator::LaneSave,
    ) -> kkt_api_agent::Answer<'_, kkt_api_agent::Lane> {
        self.inner.create_lane(actor, save)
    }
    fn update_lane(
        &self,
        actor: Actor,
        save: kkt_api_operator::LaneSave,
    ) -> kkt_api_agent::Answer<'_, kkt_api_agent::Lane> {
        self.inner.update_lane(actor, save)
    }
    fn retire_lane(
        &self,
        actor: Actor,
        name: String,
    ) -> kkt_api_agent::Answer<'_, kkt_api_agent::Lane> {
        self.inner.retire_lane(actor, name)
    }
}

impl kkt_api_operator::Server for NoSubscribe {
    fn server_announcement_history<'a>(
        &'a self,
        operator: &'a kkt_api_agent::Operator,
    ) -> kkt_api_agent::Answer<'a, Vec<kkt_api_agent::ServerAnnouncement>> {
        self.inner.server_announcement_history(operator)
    }
    fn save_server_announcement(
        &self,
        actor: Actor,
        text: String,
    ) -> kkt_api_agent::Answer<'_, kkt_api_agent::ServerAnnouncement> {
        self.inner.save_server_announcement(actor, text)
    }
    fn server_runs<'a>(
        &'a self,
        operator: &'a kkt_api_agent::Operator,
    ) -> kkt_api_agent::Answer<'a, Vec<kkt_api_operator::ServerRunInfo>> {
        self.inner.server_runs(operator)
    }
}

impl OperatorApi for NoSubscribe {
    fn in_swarm_operator(&self, _swarm: SwarmId) -> Arc<dyn OperatorApi> {
        // The failing subscription is in every swarm; the preview
        // serves each swarm from the same world keeper.
        Arc::new(NoSubscribe {
            inner: self.inner.clone(),
        })
    }
}

/// A feed whose subscription fails is still checked before its error
/// answer is sent: with the viewer's access gone, the refusal is
/// `401`, not the subscription's error page.
#[tokio::test]
async fn a_failed_subscription_is_checked_before_its_error_is_sent() {
    let sessions = sessions(Access::SignIn);
    let session = sessions.start("alice".to_string());
    let mut gate = Double::new(Start::ToProvider);
    gate.after = After::Gone;
    let site = router_with_redirect(
        Arc::new(NoSubscribe { inner: preview() }) as Arc<dyn OperatorApi>,
        AllowedHosts::new(&[]).expect("loopback hosts"),
        Arc::new(gate),
        sessions,
        Arc::new(kkt_log::testing::CapturedLog::default()),
        Settings::DEFAULT,
        config(Duration::from_secs(600)),
    )
    .expect("sign-in sessions");
    let reply = send(&site, get("/events", &[("pro_session", &session)])).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.body);
}

/// The page's script asks `/events` with `HEAD` whether its viewer is
/// still let in when the feed drops. Behind sign-in by redirect, the
/// answer is `200` while the session is live and `401` once it has
/// ended, and the question never begins a sign-in.
#[tokio::test]
async fn asking_whether_a_feed_is_let_in_begins_no_sign_in() {
    let sessions = sessions(Access::SignIn);
    let session = sessions.start("alice".to_string());
    let site = build_site(
        Arc::new(Double::new(Start::ToProvider)),
        sessions.clone(),
        config(Duration::from_secs(600)),
    );
    let head = |cookies: &[(&str, &str)]| {
        let mut request = get("/events", cookies);
        *request.method_mut() = axum::http::Method::HEAD;
        request
    };
    let live = send(&site, head(&[("pro_session", &session)])).await;
    assert_eq!(live.status, StatusCode::OK);
    sessions.end(&session);
    for cookies in [&[("pro_session", session.as_str())][..], &[]] {
        let ended = send(&site, head(cookies)).await;
        assert_eq!(ended.status, StatusCode::UNAUTHORIZED);
        assert!(ended.cookies.is_empty(), "{:?}", ended.cookies);
        assert_eq!(ended.location, None);
    }
}

/// A watch made after its session ended finishes at once: the end is
/// state a watch reads, not only an event it might miss.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "real time only bounds how long the test waits for a watch that should already be finished"
)]
async fn a_watch_made_after_the_end_sees_it() {
    let sessions = sessions(Access::SignIn);
    let id = sessions.start("alice".to_string());
    sessions.end(&id);
    let mut watch = sessions.session_end(&id);
    tokio::time::timeout(Duration::from_secs(5), watch.ended())
        .await
        .expect("the end is already state");
}

/// A feed whose session ends behind a flood of other ends — more
/// than the tells hold — still closes: lag cannot hide the end.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "the live feed has no clock; real time only bounds how long the test waits for it to close"
)]
async fn a_lagged_feed_still_closes_when_its_session_ends() {
    let sessions = sessions(Access::SignIn);
    let session = sessions.start("alice".to_string());
    let site = build_site(
        Arc::new(Double::new(Start::ToProvider)),
        sessions.clone(),
        config(Duration::from_secs(600)),
    );
    let feed = {
        let site = site.clone();
        let session = session.clone();
        tokio::spawn(async move { send(&site, get("/events", &[("pro_session", &session)])).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    // End the feed's own session, then flood the tells past their
    // buffer with other sessions' ends, so its own end is pushed out
    // of what the watch can hear.
    sessions.end(&session);
    for _ in 0..40 {
        let other = sessions.start("someone".to_string());
        sessions.end(&other);
    }
    let reply = tokio::time::timeout(Duration::from_secs(10), feed)
        .await
        .expect("the feed closes despite the lag")
        .expect("the feed task");
    assert_eq!(reply.status, StatusCode::OK);
    assert!(!reply.body.contains("event:"), "{}", reply.body);
}

#[tokio::test]
async fn only_get_requests_begin_a_pending_sign_in() {
    let gate = Arc::new(Double::new(Start::ToProvider));
    let sessions_store = sessions(Access::SignIn);
    let mut sign_in = config(Duration::from_secs(600));
    sign_in.max_pending = 1;
    let site = build_site(gate.clone(), sessions_store.clone(), sign_in.clone());

    for _ in 0..4 {
        let post_reply = send(&site, post("/channels/create", &[], String::new())).await;
        assert_eq!(post_reply.status, StatusCode::UNAUTHORIZED);
        assert!(post_reply.cookies.is_empty());
        let head = HttpRequest::builder()
            .method("HEAD")
            .uri("/history")
            .header("Host", "localhost")
            .body(Body::empty())
            .expect("HEAD request");
        let head_reply = send(&site, head).await;
        assert_eq!(head_reply.status, StatusCode::UNAUTHORIZED);
        assert!(head_reply.cookies.is_empty());
    }
    assert_eq!(
        gate.started_count(),
        0,
        "non-GET requests never start a redirect"
    );

    // Even when a live session loses access during or before a POST, the
    // POST gets 401 and stores no pending sign-in.
    let gone_sessions = sessions(Access::SignIn);
    let session = gone_sessions.start("alice".to_string());
    let token = gone_sessions
        .form_token(Some(&session))
        .expect("a live session's form token");
    let mut gone_gate = Double::new(Start::ToProvider);
    gone_gate.after = After::Gone;
    let gone_gate = Arc::new(gone_gate);
    let gone_site = build_site(gone_gate.clone(), gone_sessions, sign_in);
    let during_post = send(
        &gone_site,
        post(
            "/announcement",
            &[("pro_session", &session)],
            format!("form_token={token}&text=hello"),
        ),
    )
    .await;
    assert_eq!(during_post.status, StatusCode::UNAUTHORIZED);
    assert!(during_post.cookies.is_empty());
    let after_gone_post = send(
        &gone_site,
        post(
            "/announcement",
            &[("pro_session", &session)],
            format!("form_token={token}&text=hello"),
        ),
    )
    .await;
    assert_eq!(after_gone_post.status, StatusCode::UNAUTHORIZED);
    assert!(after_gone_post.cookies.is_empty());
    assert_eq!(gone_gate.started_count(), 0);

    // The single pending slot on `site` is still free for a real GET.
    let start = send(&site, get("/history", &[])).await;
    assert_eq!(start.status, StatusCode::SEE_OTHER);
    assert_eq!(gate.started_count(), 1);
}

#[tokio::test]
async fn pending_sign_ins_stop_at_the_cap_with_503_and_retry_after_without_evicting() {
    let clock = Arc::new(FixedClock::new(start_time()));
    let timed_sessions = Arc::new(Sessions::new(
        clock.clone(),
        Arc::new(SeqEntropy::new(23)),
        Settings::DEFAULT.session_lifetime,
        Access::SignIn,
    ));
    let gate = Arc::new(Double::new(Start::ToProvider));
    let mut sign_in = config(Duration::from_secs(60));
    sign_in.max_pending = 2;
    let site = build_site(gate.clone(), timed_sessions, sign_in);

    let first = send(&site, get("/history", &[])).await;
    assert_eq!(first.status, StatusCode::SEE_OTHER);
    let p1 = cookie_value(&first, "pro_pending")
        .expect("first pending ID")
        .to_string();

    clock.advance(kkt_clock::Span::seconds(20));
    let second = send(&site, get("/lanes", &[])).await;
    assert_eq!(second.status, StatusCode::SEE_OTHER);
    let p2 = cookie_value(&second, "pro_pending")
        .expect("second pending ID")
        .to_string();
    assert_eq!(gate.started_count(), 2);

    // At the cap: refused with 503 and Retry-After (40s until `p1` expires),
    // without calling `start_redirect` or setting a cookie.
    let busy = send(&site, get("/announcement", &[])).await;
    assert_eq!(busy.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(busy.retry_after.as_deref(), Some("40"));
    assert!(busy.cookies.is_empty());
    assert_eq!(gate.started_count(), 2);

    // Neither `p1` nor `p2` was evicted: `p1` finishes its round trip,
    // which frees one slot.
    let finish_p1 = send(
        &site,
        get("/auth/callback?code=ok", &[("pro_pending", &p1)]),
    )
    .await;
    assert_eq!(finish_p1.status, StatusCode::SEE_OTHER);
    assert_eq!(finish_p1.location.as_deref(), Some("/history"));

    clock.advance(kkt_clock::Span::seconds(20));
    let third = send(&site, get("/announcement", &[])).await;
    assert_eq!(third.status, StatusCode::SEE_OTHER);
    let p3 = cookie_value(&third, "pro_pending")
        .expect("third pending ID")
        .to_string();

    // Full again (`p2` at t=20s and `p3` at t=40s), so 40s remain until
    // `p2` expires at t=80s; advancing to t=80s prunes `p2` and keeps
    // `p3` (age 40s) alive.
    let busy_again = send(&site, get("/", &[])).await;
    assert_eq!(busy_again.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(busy_again.retry_after.as_deref(), Some("40"));

    clock.advance(kkt_clock::Span::seconds(40));
    let fourth = send(&site, get("/", &[])).await;
    assert_eq!(fourth.status, StatusCode::SEE_OTHER);

    let expired_p2 = send(
        &site,
        get("/auth/callback?code=ok", &[("pro_pending", &p2)]),
    )
    .await;
    assert_eq!(expired_p2.status, StatusCode::BAD_REQUEST);

    let finish_p3 = send(
        &site,
        get("/auth/callback?code=ok", &[("pro_pending", &p3)]),
    )
    .await;
    assert_eq!(finish_p3.status, StatusCode::SEE_OTHER);
    assert_eq!(finish_p3.location.as_deref(), Some("/announcement"));
}

/// A redirect gate whose answer for an existing session can be set or
/// switched mid-request, while a freshly signed-in `"fresh"` session is
/// admitted.
struct TurnAwayGate {
    answer: Mutex<Option<Admit<Viewer>>>,
    from_call: usize,
    asked: Mutex<usize>,
    started: Mutex<usize>,
}

impl TurnAwayGate {
    fn always(answer: Admit<Viewer>) -> TurnAwayGate {
        TurnAwayGate {
            answer: Mutex::new(Some(answer)),
            from_call: 1,
            asked: Mutex::new(0),
            started: Mutex::new(0),
        }
    }

    fn from_call(from_call: usize, answer: Admit<Viewer>) -> TurnAwayGate {
        TurnAwayGate {
            answer: Mutex::new(Some(answer)),
            from_call,
            asked: Mutex::new(0),
            started: Mutex::new(0),
        }
    }

    fn started_count(&self) -> usize {
        *self.started.lock().expect("started count")
    }
}

impl Gate for TurnAwayGate {
    type SignedIn = String;

    fn admits(&self, session: Session<String>) -> BoxFuture<'_, Admit<Viewer>> {
        let mut asked = self.asked.lock().expect("asked count");
        *asked += 1;
        let call = *asked;
        let admit = match session {
            Session::Live(holder) if holder == "fresh" => {
                Admit::Yes(viewer_with(kkt_api_agent::Scope::Server, "user-alice"))
            }
            Session::Live(_) => match self.answer.lock().expect("answer").clone() {
                Some(turn_away) if call >= self.from_call => turn_away,
                _ => Admit::Yes(viewer_with(kkt_api_agent::Scope::Server, "user-alice")),
            },
            Session::Absent | Session::Ended => Admit::No("sign in first".to_string()),
        };
        Box::pin(std::future::ready(admit))
    }

    fn sign_in(&self, _key: &str) -> SignIn<String> {
        SignIn::Refused(SignInRefused::new("no key sign-in here"))
    }
}

impl RedirectGate for TurnAwayGate {
    fn start_redirect(&self) -> BoxFuture<'_, Redirect> {
        *self.started.lock().expect("started count") += 1;
        Box::pin(std::future::ready(Redirect::To {
            location: PROVIDER.to_string(),
            pending: b"kept-state".to_vec(),
        }))
    }

    fn finish_redirect<'a>(
        &'a self,
        _query: &'a str,
        pending: Vec<u8>,
    ) -> BoxFuture<'a, SignIn<String>> {
        assert_eq!(pending, b"kept-state");
        Box::pin(std::future::ready(SignIn::Admitted("fresh".to_string())))
    }
}

fn build_turn_away_site(
    sources: Arc<Preview>,
    gate: Arc<TurnAwayGate>,
    sessions: Arc<Sessions<String>>,
    sign_in: RedirectSignIn,
) -> Router {
    router_with_redirect(
        sources as Arc<dyn OperatorApi>,
        AllowedHosts::new(&[]).expect("loopback hosts"),
        gate,
        sessions,
        Arc::new(kkt_log::testing::CapturedLog::default()),
        Settings::DEFAULT,
        sign_in,
    )
    .expect("sign-in sessions")
}

#[tokio::test]
async fn sign_in_again_shows_the_reason_ends_the_session_and_offers_the_round_trip() {
    let sessions_store = sessions(Access::SignIn);
    let old_session = sessions_store.start("alice".to_string());
    let gate = Arc::new(TurnAwayGate::always(Admit::SignInAgain(
        "Access paused for <review> & check.".to_string(),
    )));
    let mut sign_in = config(Duration::from_secs(600));
    sign_in.secure = true;
    let site = build_turn_away_site(
        preview(),
        gate.clone(),
        sessions_store.clone(),
        sign_in.clone(),
    );

    let notice = send(&site, get("/history?x=1", &[("pro_session", &old_session)])).await;
    assert_eq!(notice.status, StatusCode::FORBIDDEN, "{}", notice.body);
    assert_eq!(notice.cache_control.as_deref(), Some("no-store"));
    assert_eq!(notice.location, None);
    assert_eq!(
        gate.started_count(),
        0,
        "showing the reason does not start a pending redirect yet"
    );
    assert_eq!(
        sessions_store.session(Some(&old_session)),
        Session::Ended,
        "the turned-away session ends at once"
    );
    let cleared = notice
        .cookies
        .iter()
        .find(|cookie| cookie.starts_with("pro_session="))
        .expect("the session cookie is cleared");
    assert_eq!(cookie_value(&notice, "pro_session"), Some(""));
    assert!(cleared.contains("Max-Age=0"), "{cleared}");
    assert!(cleared.contains("SameSite=Lax"), "{cleared}");
    assert!(cleared.contains("HttpOnly"), "{cleared}");
    assert!(cleared.contains("Secure"), "{cleared}");
    assert!(
        notice
            .body
            .contains("Access paused for &#60;review&#62; &#38; check."),
        "{}",
        notice.body
    );
    assert!(!notice.body.contains("<review>"), "{}", notice.body);
    assert!(
        notice
            .body
            .contains("<a class=\"button\" href=\"/history?x=1\">Sign in</a>"),
        "{}",
        notice.body
    );
    assert!(!notice.body.contains("name=\"key\""), "no key form");
    assert!(
        !notice.body.contains("action=\"/logout\""),
        "no logout form once the session has ended"
    );
    assert!(
        !notice.body.contains("EventSource"),
        "no live-feed script that would reload away from the reason"
    );

    // Even a client that sends the ended cookie again goes on the redirect
    // round trip rather than looping on the ended session.
    let with_stale_cookie =
        send(&site, get("/history?x=1", &[("pro_session", &old_session)])).await;
    assert_eq!(with_stale_cookie.status, StatusCode::SEE_OTHER);
    assert_eq!(with_stale_cookie.location.as_deref(), Some(PROVIDER));
    assert_eq!(gate.started_count(), 1);

    // Following the offered link without the cleared cookie starts the
    // redirect round trip and lands back on the requested path and query.
    let start = send(&site, get("/history?x=1", &[])).await;
    assert_eq!(start.status, StatusCode::SEE_OTHER);
    assert_eq!(start.location.as_deref(), Some(PROVIDER));
    assert_eq!(gate.started_count(), 2);
    let pending = cookie_value(&start, "pro_pending").expect("a pending ID");
    let back = send(
        &site,
        get("/auth/callback?code=ok", &[("pro_pending", pending)]),
    )
    .await;
    assert_eq!(back.status, StatusCode::SEE_OTHER);
    assert_eq!(back.location.as_deref(), Some("/history?x=1"));
    let fresh_session = cookie_value(&back, "pro_session").expect("a new session ID");
    assert_ne!(fresh_session, old_session);
    let admitted = send(
        &site,
        get("/history?x=1", &[("pro_session", fresh_session)]),
    )
    .await;
    assert_eq!(admitted.status, StatusCode::OK, "{}", admitted.body);
    assert!(admitted.body.contains("Upgrade history"));

    // Admit::No and Admit::Refused keep their existing behavior unchanged.
    let no_sessions = sessions(Access::SignIn);
    let no_session = no_sessions.start("alice".to_string());
    let no_gate = Arc::new(TurnAwayGate::always(Admit::No("gone".to_string())));
    let no_site = build_turn_away_site(
        preview(),
        no_gate.clone(),
        no_sessions.clone(),
        sign_in.clone(),
    );
    let no_reply = send(&no_site, get("/history", &[("pro_session", &no_session)])).await;
    assert_eq!(no_reply.status, StatusCode::SEE_OTHER);
    assert_eq!(no_reply.location.as_deref(), Some(PROVIDER));
    assert_eq!(no_gate.started_count(), 1);
    assert_eq!(
        no_sessions.session(Some(&no_session)),
        Session::Live("alice".to_string())
    );
    assert!(cookie_value(&no_reply, "pro_session").is_none());

    let refused_sessions = sessions(Access::SignIn);
    let refused_session = refused_sessions.start("alice".to_string());
    let refused_gate = Arc::new(TurnAwayGate::always(Admit::Refused(
        "not allowed".to_string(),
    )));
    let refused_site = build_turn_away_site(
        preview(),
        refused_gate.clone(),
        refused_sessions.clone(),
        sign_in,
    );
    let refused_reply = send(
        &refused_site,
        get("/history", &[("pro_session", &refused_session)]),
    )
    .await;
    assert_eq!(refused_reply.status, StatusCode::FORBIDDEN);
    assert_eq!(refused_reply.body, "not allowed");
    assert!(refused_reply.cookies.is_empty());
    assert_eq!(refused_gate.started_count(), 0);
    assert_eq!(
        refused_sessions.session(Some(&refused_session)),
        Session::Live("alice".to_string())
    );
}

#[tokio::test]
async fn an_answer_that_turns_into_sign_in_again_at_recheck_shows_the_reason_and_ends_the_session()
{
    let sessions_store = sessions(Access::SignIn);
    let session = sessions_store.start("alice".to_string());
    let gate = Arc::new(TurnAwayGate::from_call(
        2,
        Admit::SignInAgain("Your access changed while loading.".to_string()),
    ));
    let site = build_turn_away_site(
        preview(),
        gate.clone(),
        sessions_store.clone(),
        config(Duration::from_secs(600)),
    );

    let reply = send(
        &site,
        get("/history?from=recheck", &[("pro_session", &session)]),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);
    assert!(
        !reply.body.contains("Upgrade history"),
        "the built page is discarded: {}",
        reply.body
    );
    assert!(
        reply.body.contains("Your access changed while loading."),
        "{}",
        reply.body
    );
    assert!(
        reply
            .body
            .contains("<a class=\"button\" href=\"/history?from=recheck\">Sign in</a>"),
        "{}",
        reply.body
    );
    assert_eq!(sessions_store.session(Some(&session)), Session::Ended);
    assert_eq!(cookie_value(&reply, "pro_session"), Some(""));
    assert_eq!(gate.started_count(), 0);
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "the live feed has no clock; real time only bounds how long the test waits for it to close"
)]
async fn sign_in_again_closes_an_idle_feed_and_a_dropped_tab_reloads_to_the_reason() {
    // When one tab visits a page and receives SignInAgain, ending the
    // session closes another tab's idle feed at once.
    let first_sessions = sessions(Access::SignIn);
    let first_session = first_sessions.start("alice".to_string());
    let first_gate = Arc::new(TurnAwayGate {
        answer: Mutex::new(None),
        from_call: 1,
        asked: Mutex::new(0),
        started: Mutex::new(0),
    });
    let first_site = build_turn_away_site(
        preview(),
        first_gate.clone(),
        first_sessions.clone(),
        config(Duration::from_secs(600)),
    );
    let idle_feed = {
        let site = first_site.clone();
        let session = first_session.clone();
        tokio::spawn(async move { send(&site, get("/events", &[("pro_session", &session)])).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    *first_gate.answer.lock().expect("answer") =
        Some(Admit::SignInAgain("Sign in again to continue.".to_string()));
    let page_reply = send(
        &first_site,
        get("/lanes", &[("pro_session", &first_session)]),
    )
    .await;
    assert_eq!(page_reply.status, StatusCode::FORBIDDEN);
    assert_eq!(first_sessions.session(Some(&first_session)), Session::Ended);
    let feed_reply = tokio::time::timeout(Duration::from_secs(10), idle_feed)
        .await
        .expect("the idle feed closes when SignInAgain ends the session")
        .expect("the feed task");
    assert_eq!(feed_reply.status, StatusCode::OK);
    assert!(!feed_reply.body.contains("event:"), "{}", feed_reply.body);

    // When an open tab's feed drops first because a notice's recheck saw
    // SignInAgain, the tab's HEAD/GET /events probes get 401 without
    // consuming the session, so its reload still shows the reason.
    let second_sources = preview();
    let second_sessions = sessions(Access::SignIn);
    let tab_session = second_sessions.start("alice".to_string());
    let second_gate = Arc::new(TurnAwayGate::from_call(
        3,
        Admit::SignInAgain("Session paused; sign in again.".to_string()),
    ));
    let second_site = build_turn_away_site(
        second_sources.clone(),
        second_gate.clone(),
        second_sessions.clone(),
        config(Duration::from_secs(600)),
    );
    let dropping_feed = {
        let site = second_site.clone();
        let session = tab_session.clone();
        tokio::spawn(async move { send(&site, get("/events", &[("pro_session", &session)])).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    let api = second_sources.in_swarm_operator(SwarmId::new(PREVIEW_SWARM));
    api.create_channel_as_operator(
        Actor::Operator(kkt_api_sim::preview_viewer().operator),
        NewChannel {
            name: "after-pause".to_string(),
            open: true,
            purpose: None,
            members: Vec::new(),
        },
    )
    .await
    .expect("a channel, and its notice");
    let dropped = tokio::time::timeout(Duration::from_secs(10), dropping_feed)
        .await
        .expect("the feed closes when the notice recheck sees SignInAgain")
        .expect("the feed task");
    assert_eq!(dropped.status, StatusCode::OK);
    assert!(!dropped.body.contains("after-pause"), "{}", dropped.body);

    let mut head_events = get("/events", &[("pro_session", &tab_session)]);
    *head_events.method_mut() = axum::http::Method::HEAD;
    let head_reply = send(&second_site, head_events).await;
    assert_eq!(head_reply.status, StatusCode::UNAUTHORIZED);
    assert!(head_reply.cookies.is_empty());

    let reconnect_reply = send(
        &second_site,
        get("/events", &[("pro_session", &tab_session)]),
    )
    .await;
    assert_eq!(reconnect_reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reconnect_reply.body, "Session paused; sign in again.");
    assert!(reconnect_reply.cookies.is_empty());
    assert_eq!(
        second_sessions.session(Some(&tab_session)),
        Session::Live("alice".to_string()),
        "feed probes leave the session for the tab's reload to show the reason"
    );
    assert_eq!(second_gate.started_count(), 0);

    let reload = send(
        &second_site,
        get("/lanes", &[("pro_session", &tab_session)]),
    )
    .await;
    assert_eq!(reload.status, StatusCode::FORBIDDEN, "{}", reload.body);
    assert!(
        reload.body.contains("Session paused; sign in again."),
        "{}",
        reload.body
    );
    assert!(
        reload
            .body
            .contains("<a class=\"button\" href=\"/lanes\">Sign in</a>"),
        "{}",
        reload.body
    );
    assert_eq!(second_sessions.session(Some(&tab_session)), Session::Ended);
    assert_eq!(cookie_value(&reload, "pro_session"), Some(""));
}

#[tokio::test]
async fn a_post_refused_with_sign_in_again_changes_nothing_uses_no_pending_slot_and_offers_the_front_page()
 {
    let sources = preview();
    let sessions_store = sessions(Access::SignIn);
    let session = sessions_store.start("alice".to_string());
    let token = sessions_store
        .form_token(Some(&session))
        .expect("a live session's form token");
    let gate = Arc::new(TurnAwayGate::always(Admit::SignInAgain(
        "Refresh your sign-in.".to_string(),
    )));
    let mut sign_in = config(Duration::from_secs(600));
    sign_in.max_pending = 1;
    let site = build_turn_away_site(
        sources.clone(),
        gate.clone(),
        sessions_store.clone(),
        sign_in.clone(),
    );

    let operator = kkt_api_sim::preview_viewer().operator;
    let api = sources.in_swarm_operator(SwarmId::new(PREVIEW_SWARM));
    let before = api
        .overview(
            &operator,
            crate::WEB_ACTIVITY_WINDOW,
            crate::WEB_ACTIVITY_BUCKET,
        )
        .await
        .expect("overview");

    let reply = send(
        &site,
        post(
            "/channels/create",
            &[("pro_session", &session)],
            format!("form_token={token}&name=blocked-channel&open=1"),
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{}", reply.body);
    assert!(
        reply.body.contains("Refresh your sign-in."),
        "{}",
        reply.body
    );
    assert!(
        reply
            .body
            .contains("<a class=\"button\" href=\"/\">Sign in</a>"),
        "a POST-only route links Sign in to the front page: {}",
        reply.body
    );
    assert_eq!(sessions_store.session(Some(&session)), Session::Ended);
    assert_eq!(cookie_value(&reply, "pro_session"), Some(""));
    assert_eq!(gate.started_count(), 0);

    let after = api
        .overview(
            &operator,
            crate::WEB_ACTIVITY_WINDOW,
            crate::WEB_ACTIVITY_BUCKET,
        )
        .await
        .expect("overview");
    assert_eq!(after.channels.len(), before.channels.len());

    // Delivery-time recheck on a POST also ends the session, offers `/`,
    // and consumes no pending slot.
    let recheck_sessions = sessions(Access::SignIn);
    let recheck_session = recheck_sessions.start("alice".to_string());
    let recheck_token = recheck_sessions
        .form_token(Some(&recheck_session))
        .expect("a live session's form token");
    let recheck_gate = Arc::new(TurnAwayGate::from_call(
        2,
        Admit::SignInAgain("Refresh after change.".to_string()),
    ));
    let recheck_site = build_turn_away_site(
        preview(),
        recheck_gate.clone(),
        recheck_sessions.clone(),
        sign_in,
    );
    let recheck_post = send(
        &recheck_site,
        post(
            "/announcement",
            &[("pro_session", &recheck_session)],
            format!("form_token={recheck_token}&text=hello"),
        ),
    )
    .await;
    assert_eq!(recheck_post.status, StatusCode::FORBIDDEN);
    assert!(recheck_post.body.contains("Refresh after change."));
    assert!(
        recheck_post
            .body
            .contains("<a class=\"button\" href=\"/\">Sign in</a>")
    );
    assert_eq!(
        recheck_sessions.session(Some(&recheck_session)),
        Session::Ended
    );
    assert_eq!(cookie_value(&recheck_post, "pro_session"), Some(""));
    assert_eq!(recheck_gate.started_count(), 0);

    // The single pending slot on `site` is still available when the
    // front-page Sign in link is followed.
    let start = send(&site, get("/", &[])).await;
    assert_eq!(start.status, StatusCode::SEE_OTHER);
    assert_eq!(gate.started_count(), 1);
}

/// In a real browser, a turned-away session stays on the reason page
/// without auto-reloading to the provider, deletes its cleared cookie,
/// and following the Sign in link completes a fresh cross-site round trip.
#[tokio::test]
async fn the_browser_stays_on_the_sign_in_again_reason_and_follows_its_link_through_the_provider() {
    use axum::routing::get as route_get;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct BrowserTurnAwayGate {
        location: String,
        turn_away_first: AtomicBool,
        finished: AtomicUsize,
    }

    impl Gate for BrowserTurnAwayGate {
        type SignedIn = String;

        fn admits(&self, session: Session<String>) -> BoxFuture<'_, Admit<Viewer>> {
            let admit = match session {
                Session::Live(holder)
                    if holder == "visit-1" && self.turn_away_first.load(Ordering::SeqCst) =>
                {
                    Admit::SignInAgain("Your session must sign in again.".to_string())
                }
                Session::Live(_) => {
                    Admit::Yes(viewer_with(kkt_api_agent::Scope::Server, "user-alice"))
                }
                Session::Absent | Session::Ended => Admit::No("sign in first".to_string()),
            };
            Box::pin(std::future::ready(admit))
        }

        fn sign_in(&self, _key: &str) -> SignIn<String> {
            SignIn::Refused(SignInRefused::new("no key sign-in here"))
        }
    }

    impl RedirectGate for BrowserTurnAwayGate {
        fn start_redirect(&self) -> BoxFuture<'_, Redirect> {
            Box::pin(std::future::ready(Redirect::To {
                location: self.location.clone(),
                pending: b"kept-state".to_vec(),
            }))
        }

        fn finish_redirect<'a>(
            &'a self,
            _query: &'a str,
            _pending: Vec<u8>,
        ) -> BoxFuture<'a, SignIn<String>> {
            let n = self.finished.fetch_add(1, Ordering::SeqCst) + 1;
            Box::pin(std::future::ready(SignIn::Admitted(format!("visit-{n}"))))
        }
    }

    let Some(browser) = chromium() else {
        assert!(
            std::env::var_os("KKT_TEST_BROWSER_REQUIRED").is_none(),
            "no Chromium found, and this run requires one (set KKT_TEST_CHROMIUM)"
        );
        eprintln!("no Chromium found (set KKT_TEST_CHROMIUM); browser SignInAgain test not run");
        return;
    };
    let page_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("page listener");
    let page_addr = page_listener.local_addr().expect("page address");
    let authorize_calls = Arc::new(AtomicUsize::new(0));
    let authorize_seen = authorize_calls.clone();
    let provider = axum::Router::new().route(
        "/authorize",
        route_get(move || {
            let calls = authorize_seen.clone();
            async move {
                if calls.fetch_add(1, Ordering::SeqCst) < 2 {
                    axum::response::Html(format!(
                        "<!doctype html><title>Provider</title><p>signing you in</p><script>location.replace('http://page.test:{}/auth/callback?code=ok')</script>",
                        page_addr.port()
                    ))
                } else {
                    axum::response::Html(
                        "<!doctype html><title>Provider</title><p>Unexpected third sign-in</p>"
                            .to_string(),
                    )
                }
            }
        }),
    );
    let provider_listener = tokio::net::TcpListener::bind("127.0.0.2:0")
        .await
        .expect("provider listener");
    let provider_addr = provider_listener.local_addr().expect("provider address");
    let gate = Arc::new(BrowserTurnAwayGate {
        location: format!("http://provider.test:{}/authorize", provider_addr.port()),
        turn_away_first: AtomicBool::new(false),
        finished: AtomicUsize::new(0),
    });
    let site = router_with_redirect(
        preview() as Arc<dyn OperatorApi>,
        AllowedHosts::new(&["page.test".to_string()]).expect("the page's host"),
        gate.clone(),
        sessions(Access::SignIn),
        Arc::new(kkt_log::testing::CapturedLog::default()),
        Settings::DEFAULT,
        config(Duration::from_secs(600)),
    )
    .expect("sign-in sessions");
    let page_server = tokio::spawn(async move {
        axum::serve(page_listener, site).await.expect("page server");
    });
    let provider_server = tokio::spawn(async move {
        axum::serve(provider_listener, provider)
            .await
            .expect("provider server");
    });

    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("../../target"));
    let scratch = target.join(format!("tmp/sa-{}", std::process::id()));
    let profile = scratch.join("p");
    let browser_tmp = scratch.join("t");
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&profile).expect("a browser profile");
    std::fs::create_dir_all(&browser_tmp).expect("a browser temp folder");
    let host_rules = "--host-resolver-rules=MAP page.test 127.0.0.1, MAP provider.test 127.0.0.2";
    let profile_arg = format!("--user-data-dir={}", profile.display());
    let history_url = format!("http://page.test:{}/history", page_addr.port());

    // First visit signs the browser in to `/history`.
    let first = run_chromium(
        &browser,
        &browser_tmp,
        &[
            "--headless",
            "--disable-gpu",
            "--no-sandbox",
            "--dump-dom",
            host_rules,
            &profile_arg,
            &history_url,
        ],
    )
    .await;
    let first_dom = String::from_utf8_lossy(&first.stdout);
    assert!(first_dom.contains("Upgrade history"), "{first_dom}");
    assert_eq!(authorize_calls.load(Ordering::SeqCst), 1);

    // Turn the first session away with SignInAgain: the browser stays on
    // the reason page and does not auto-reload to the provider.
    gate.turn_away_first.store(true, Ordering::SeqCst);
    let turned_away = run_chromium(
        &browser,
        &browser_tmp,
        &[
            "--headless",
            "--disable-gpu",
            "--no-sandbox",
            "--virtual-time-budget=2000",
            "--dump-dom",
            host_rules,
            &profile_arg,
            &history_url,
        ],
    )
    .await;
    let reason_dom = String::from_utf8_lossy(&turned_away.stdout);
    assert!(
        reason_dom.contains("Your session must sign in again."),
        "{reason_dom}"
    );
    assert!(
        reason_dom.contains("<a class=\"button\" href=\"/history\">Sign in</a>"),
        "{reason_dom}"
    );
    assert!(!reason_dom.contains("Upgrade history"), "{reason_dom}");
    assert_eq!(
        authorize_calls.load(Ordering::SeqCst),
        1,
        "the browser stays on the reason until the person chooses to sign in"
    );

    // Visiting `/history` (the Sign in link's target) with the same
    // profile uses neither the deleted cookie nor a cached 403: it goes
    // through the provider and lands back on `/history` signed in.
    let signed_in_again = run_chromium(
        &browser,
        &browser_tmp,
        &[
            "--headless",
            "--disable-gpu",
            "--no-sandbox",
            "--dump-dom",
            host_rules,
            &profile_arg,
            &history_url,
        ],
    )
    .await;
    let final_dom = String::from_utf8_lossy(&signed_in_again.stdout);
    assert!(final_dom.contains("Upgrade history"), "{final_dom}");
    assert_eq!(authorize_calls.load(Ordering::SeqCst), 2);
    assert_eq!(gate.finished.load(Ordering::SeqCst), 2);

    page_server.abort();
    provider_server.abort();
    let _ = std::fs::remove_dir_all(&scratch);
}
