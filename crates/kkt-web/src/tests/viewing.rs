//! Who is viewing: the gate is asked about every request, open page or
//! not, and each request reads the application in its viewer's swarm.

use crate::testing::start_time;
use crate::*;
use axum::body::Body;
use axum::http::Request as HttpRequest;
use futures::future::BoxFuture;
use kkt_api_agent::{Audit, Operator, Permissions, Scope, SwarmId, UserId};
use kkt_api_operator::OperatorApi;
use kkt_api_sim::{PREVIEW_SWARM, Preview, PreviewSettings};
use kkt_clock::testing::FixedClock;
use kkt_entropy::SeededEntropy;
use kkt_entropy::testing::SeqEntropy;
use kkt_shutdown::Shutdown;
use std::sync::Mutex;
use tower::ServiceExt;

/// A gate whose viewer's swarm is named by what the session holds,
/// `default` without a live one; or, with a `refusal`, one that gives that
/// answer to everyone. It counts the requests it is asked about.
struct Named {
    refusal: Option<Admit<Viewer>>,
    asked: Mutex<usize>,
}

impl Named {
    fn open() -> Named {
        Named {
            refusal: None,
            asked: Mutex::new(0),
        }
    }
}

/// The viewer who sees the swarm `name`.
fn viewer(name: &str) -> Viewer {
    Viewer {
        swarm: SwarmId::new(name),
        operator: Operator::new(
            Permissions::of(&[], Scope::Server, UserId::main(), None),
            Audit::WebPage,
        ),
    }
}

impl Gate for Named {
    type SignedIn = String;

    fn admits(&self, session: Session<String>) -> BoxFuture<'_, Admit<Viewer>> {
        *self.asked.lock().expect("count") += 1;
        let admit = match (&self.refusal, session) {
            (Some(refusal), _) => refusal.clone(),
            (None, Session::Live(name)) => Admit::Yes(viewer(&name)),
            (None, Session::Absent | Session::Ended) => Admit::Yes(viewer("default")),
        };
        Box::pin(std::future::ready(admit))
    }

    fn sign_in(&self, _key: &str) -> SignIn<String> {
        SignIn::Refused(crate::SignInRefused::new("no sign-in here"))
    }
}

/// The page's sessions, with `access`, timed by a fixed clock.
fn sessions(access: Access) -> Arc<Sessions<String>> {
    Arc::new(Sessions::new(
        Arc::new(FixedClock::new(start_time())),
        Arc::new(SeqEntropy::new(5)),
        Settings::DEFAULT.session_lifetime,
        access,
    ))
}

/// A preview, which makes a world for each swarm the first time it is
/// asked for.
fn preview() -> Arc<Preview> {
    Arc::new(
        Preview::new(
            Arc::new(FixedClock::new(start_time())),
            Arc::new(SeededEntropy::new(1)),
            PreviewSettings::DEFAULT,
            &Shutdown::new(),
        )
        .expect("the preview's constants are valid"),
    )
}

async fn get_as(site: &Router, path: &str, session: Option<&str>) -> (StatusCode, String) {
    let mut request = HttpRequest::builder().uri(path).header("Host", "localhost");
    if let Some(id) = session {
        request = request.header("Cookie", format!("kkt_session={id}"));
    }
    let request = request.body(Body::empty()).expect("request");
    let response = site.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// The ID of each channel the front page of `swarm`'s world lists.
async fn channel_ids(preview: &Preview, swarm: &str) -> Vec<String> {
    let operator = kkt_api_sim::preview_viewer().operator;
    let overview = preview
        .in_swarm_operator(SwarmId::new(swarm))
        .overview(&operator, WEB_ACTIVITY_WINDOW, WEB_ACTIVITY_BUCKET)
        .await
        .expect("overview");
    overview.channels.into_iter().map(|c| c.info.id).collect()
}

#[tokio::test]
async fn each_request_reads_the_swarm_of_the_viewer_the_gate_names() {
    let gate = Arc::new(Named::open());
    let sources = preview();
    let sessions = sessions(Access::Open);
    let alice = sessions.start("alice".to_string());
    let site = router(
        sources.clone() as Arc<dyn OperatorApi>,
        AllowedHosts::new(&[]).expect("loopback hosts"),
        gate.clone(),
        sessions,
        Arc::new(kkt_log::testing::CapturedLog::default()),
        Settings::DEFAULT,
    );

    let (status, default_page) = get_as(&site, "/", None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, alice_page) = get_as(&site, "/", Some(&alice)).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = get_as(&site, "/history", Some(&alice)).await;
    assert_eq!(status, StatusCode::OK);

    // The gate was asked about every request, though the page is open, and
    // each request read its own viewer's swarm.
    assert_eq!(*gate.asked.lock().expect("count"), 3);
    assert_eq!(
        sources.swarms(),
        [PREVIEW_SWARM, "default", "alice"].map(SwarmId::new)
    );
    let default_ids = channel_ids(&sources, "default").await;
    let alice_ids = channel_ids(&sources, "alice").await;
    assert_ne!(default_ids, alice_ids, "the two worlds differ");
    for id in &default_ids {
        assert!(default_page.contains(id.as_str()), "{id} on default's page");
    }
    for id in alice_ids.iter().filter(|id| !default_ids.contains(id)) {
        assert!(alice_page.contains(id.as_str()), "{id} on alice's page");
        assert!(!default_page.contains(id.as_str()), "{id} not on default's");
    }
}

/// What a refused viewer gets, by whether the site has sign-in and how the
/// gate refused: sent to sign in only when there is sign-in and signing in
/// would help; otherwise `403` with the gate's reason. No swarm is read.
#[tokio::test]
async fn a_refused_viewer_sees_no_page_and_is_told_why_unless_signing_in_helps() {
    let no = || Admit::No("sign in first".to_string());
    let refused = || Admit::Refused("not for you".to_string());
    let forbidden = |reason: &str| (StatusCode::FORBIDDEN, Some(reason.to_string()));
    let cases = [
        (
            false,
            no(),
            forbidden("sign in first"),
            forbidden("sign in first"),
        ),
        (
            false,
            refused(),
            forbidden("not for you"),
            forbidden("not for you"),
        ),
        (
            true,
            no(),
            (StatusCode::SEE_OTHER, None),
            (StatusCode::UNAUTHORIZED, Some("sign in first".to_string())),
        ),
        (
            true,
            refused(),
            forbidden("not for you"),
            forbidden("not for you"),
        ),
    ];
    for (sign_in, refusal, page, feed) in cases {
        let case = format!("sign-in {sign_in}, {refusal:?}");
        let sources = preview();
        let site = router(
            sources.clone() as Arc<dyn OperatorApi>,
            AllowedHosts::new(&[]).expect("loopback hosts"),
            Arc::new(Named {
                refusal: Some(refusal),
                asked: Mutex::new(0),
            }),
            sessions(match sign_in {
                true => Access::SignIn,
                false => Access::Open,
            }),
            Arc::new(kkt_log::testing::CapturedLog::default()),
            Settings::DEFAULT,
        );
        for (path, expected) in [("/", page), ("/events", feed)] {
            let (status, body) = get_as(&site, path, Some("someone")).await;
            assert_eq!(status, expected.0, "{case}: {path}");
            if let Some(reason) = expected.1 {
                assert_eq!(body, reason, "{case}: {path}");
            }
        }
        assert_eq!(sources.swarms(), [SwarmId::new(PREVIEW_SWARM)], "{case}");
    }
}

/// Signing out ends the session of a viewer who was let in, though refused
/// for who they are, not only an admitted one's; one who was never let in
/// has only the cookie cleared.
#[tokio::test]
async fn signing_out_ends_the_session_of_any_viewer_let_in() {
    for (refusal, ended) in [
        (None, true),
        (Some(Admit::Refused("not for you".to_string())), true),
        (Some(Admit::No("sign in first".to_string())), false),
    ] {
        let case = format!("{refusal:?}");
        let sessions = sessions(Access::SignIn);
        let id = sessions.start("someone".to_string());
        let token = sessions
            .form_token(Some(&id))
            .expect("a live session's token");
        let site = router(
            preview(),
            AllowedHosts::new(&[]).expect("loopback hosts"),
            Arc::new(Named {
                refusal,
                asked: Mutex::new(0),
            }),
            sessions.clone(),
            Arc::new(kkt_log::testing::CapturedLog::default()),
            Settings::DEFAULT,
        );
        let request = HttpRequest::builder()
            .method("POST")
            .uri("/logout")
            .header("Host", "localhost")
            .header("Origin", "http://localhost")
            .header("Cookie", format!("kkt_session={id}"))
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("form_token={token}")))
            .expect("request");
        let response = site.oneshot(request).await.expect("response");
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{case}");
        let expected = match ended {
            true => Session::Ended,
            false => Session::Live("someone".to_string()),
        };
        assert_eq!(sessions.session(Some(&id)), expected, "{case}");
    }
}

#[tokio::test]
async fn host_refusals_reach_the_injected_log_before_the_gate_is_asked() {
    let gate = Arc::new(Named::open());
    let sources = preview();
    let log = Arc::new(kkt_log::testing::CapturedLog::default());
    let site = router(
        sources.clone() as Arc<dyn OperatorApi>,
        AllowedHosts::new(&[]).expect("loopback hosts"),
        gate.clone(),
        sessions(Access::Open),
        log.clone(),
        Settings::DEFAULT,
    );
    let request = HttpRequest::builder()
        .uri("/")
        .header("Host", "bad.example")
        .body(Body::empty())
        .expect("request");
    let response = site.oneshot(request).await.expect("response");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(*gate.asked.lock().expect("gate count"), 0);
    assert_eq!(sources.swarms(), [SwarmId::new(PREVIEW_SWARM)]);
    assert_eq!(
        log.entries(),
        vec![kkt_log::testing::Entry {
            level: kkt_log::Level::Warn,
            target: "kkt_web",
            message: "refused a web request naming a host that is not allowed".into(),
            fields: vec![("host", "Some(\"bad.example\")".into())],
        }]
    );
}

/// A feed collected to its end: its status and body.
async fn feed_to_end(site: &Router, session: &str) -> (StatusCode, String) {
    let response = site
        .clone()
        .oneshot(
            HttpRequest::builder()
                .uri("/events")
                .header("Host", "localhost")
                .header("Cookie", format!("kkt_session={session}"))
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// A gate that requires a live session, as key sign-in does: a live
/// session views the swarm its holder names, and an absent or ended
/// session gets `Admit::No`.
struct SignedInOnly;

impl Gate for SignedInOnly {
    type SignedIn = String;

    fn admits(&self, session: Session<String>) -> BoxFuture<'_, Admit<Viewer>> {
        let admit = match session {
            Session::Live(name) => Admit::Yes(viewer(&name)),
            Session::Absent | Session::Ended => Admit::No("sign in first".to_string()),
        };
        Box::pin(std::future::ready(admit))
    }

    fn sign_in(&self, _key: &str) -> SignIn<String> {
        SignIn::Refused(crate::SignInRefused::new("no sign-in here"))
    }
}

/// The page behind sign-in, with `sessions`, over a fresh preview.
fn signed_in_site(sessions: Arc<Sessions<String>>, sources: Arc<Preview>) -> Router {
    router(
        sources as Arc<dyn OperatorApi>,
        AllowedHosts::new(&[]).expect("loopback hosts"),
        Arc::new(SignedInOnly),
        sessions,
        Arc::new(kkt_log::testing::CapturedLog::default()),
        Settings::DEFAULT,
    )
}

/// Signs `session` out through the page's own form.
async fn sign_out(site: &Router, sessions: &Arc<Sessions<String>>, session: &str) {
    let token = sessions
        .form_token(Some(session))
        .expect("a live session's token");
    let response = site
        .clone()
        .oneshot(
            HttpRequest::builder()
                .method("POST")
                .uri("/logout")
                .header("Host", "localhost")
                .header("Origin", "http://localhost")
                .header("Content-Type", "application/x-www-form-urlencoded")
                .header("Cookie", format!("kkt_session={session}"))
                .body(Body::from(format!("form_token={token}")))
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(sessions.session(Some(session)), Session::Ended);
}

/// Signing out closes the session's idle feed at once: nothing is
/// coming on it, and still it ends, with nothing more delivered. The
/// browser's one `EventSource` reconnect then receives `401`, which
/// closes the `EventSource` for good instead of retrying in a loop.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "the live feed has no clock; real time only bounds how long the test waits for it to close"
)]
async fn signing_out_closes_an_idle_feed() {
    let live = sessions(Access::SignIn);
    let session = live.start("bob".to_string());
    let site = signed_in_site(live.clone(), preview());
    let feed = {
        let site = site.clone();
        let session = session.clone();
        tokio::spawn(async move { feed_to_end(&site, &session).await })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    sign_out(&site, &live, &session).await;
    let (status, body) = tokio::time::timeout(Duration::from_secs(10), feed)
        .await
        .expect("the feed closes at once")
        .expect("the feed task");
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains("event:"), "{body}");
    for cookie in [Some(session.as_str()), None] {
        let (reconnect_status, reconnect_body) = get_as(&site, "/events", cookie).await;
        assert_eq!(reconnect_status, StatusCode::UNAUTHORIZED);
        assert_eq!(reconnect_body, "sign in first");
    }
}

/// A tab whose session another tab signed out learns it when its feed
/// drops: the page's script asks `/events` with `HEAD` whether it is
/// still let in, and on `401` says it is signed out and reloads, which
/// lands on `/login`. While the session is live the same question is
/// answered `200`, so the script leaves the feed to reconnect. A drop
/// while a check runs asks again once it is answered, since that answer
/// may be from before the session ended.
#[tokio::test]
async fn a_tab_signed_out_elsewhere_goes_to_sign_in() {
    let live = sessions(Access::SignIn);
    let session = live.start("bob".to_string());
    let site = signed_in_site(live.clone(), preview());

    let (status, page) = get_as(&site, "/", Some(&session)).await;
    assert_eq!(status, StatusCode::OK);
    let (_, on_error) = page
        .split_once("  source.onerror = () => {")
        .expect("the feed's error handler");
    let on_error = on_error.split_once("\n  };").expect("its end").0;
    assert!(on_error.contains("checkSignedIn();"), "{on_error}");
    let check = crate::testing::script_function(&page, "checkSignedIn");
    for part in [
        r#"fetch("/events", { method: "HEAD", cache: "no-store" })"#,
        "if (checking) { checkAgain = true; return; }",
        "if (res.status !== 401) return;",
        "source.close();",
        r#"setStatus("down", "signed out");"#,
        "location.reload();",
        "if (checkAgain) { checkAgain = false; checkSignedIn(); }",
    ] {
        assert!(check.contains(part), "{part} in {check}");
    }

    let head = |session: String| {
        let site = site.clone();
        async move {
            let response = site
                .oneshot(
                    HttpRequest::builder()
                        .method("HEAD")
                        .uri("/events")
                        .header("Host", "localhost")
                        .header("Cookie", format!("kkt_session={session}"))
                        .body(Body::empty())
                        .expect("request"),
                )
                .await
                .expect("response");
            response.status()
        }
    };
    assert_eq!(head(session.clone()).await, StatusCode::OK);
    sign_out(&site, &live, &session).await;
    assert_eq!(head(session.clone()).await, StatusCode::UNAUTHORIZED);
    let response = site
        .clone()
        .oneshot(
            HttpRequest::builder()
                .uri("/")
                .header("Host", "localhost")
                .header("Cookie", format!("kkt_session={session}"))
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert!(response.status().is_redirection(), "{}", response.status());
    assert_eq!(
        response
            .headers()
            .get("Location")
            .and_then(|l| l.to_str().ok()),
        Some("/login")
    );
}

/// A notice ready at the same moment as sign-out is not delivered:
/// once the session has ended, its feed yields nothing more, whether
/// the stream was parked waiting or has not been polled yet.
#[tokio::test]
async fn a_feed_delivers_no_notice_queued_at_sign_out() {
    for parked_first in [false, true] {
        let sources = preview();
        let live = sessions(Access::SignIn);
        let session = live.start("alice".to_string());
        let site = signed_in_site(live.clone(), sources.clone());
        let response = site
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/events")
                    .header("Host", "localhost")
                    .header("Cookie", format!("kkt_session={session}"))
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let mut stream = response.into_body().into_data_stream();
        if parked_first {
            assert!(
                futures::poll!(stream.next()).is_pending(),
                "no notice or sign-out yet"
            );
        }
        let api = sources.in_swarm_operator(SwarmId::new("alice"));
        api.create_channel_as_operator(
            kkt_api_agent::Actor::Operator(kkt_api_sim::preview_viewer().operator),
            kkt_api_agent::NewChannel {
                name: "at-sign-out".to_string(),
                open: true,
                purpose: None,
                members: Vec::new(),
            },
        )
        .await
        .expect("a channel, and its notice");
        sign_out(&site, &live, &session).await;
        let next = stream.next().await;
        assert!(
            next.is_none(),
            "parked_first={parked_first}: expected end of stream with no notice, got {next:?}"
        );
    }
}

/// A second tab's feed on the same session closes too, and another
/// session's feed stays open and keeps receiving.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "the live feed has no clock; real time only bounds how long the test waits"
)]
async fn a_second_tabs_feed_closes_and_another_sessions_stays_open() {
    let sources = preview();
    let live = sessions(Access::SignIn);
    let alice = live.start("alice".to_string());
    let bob = live.start("bob".to_string());
    let site = signed_in_site(live.clone(), sources.clone());
    let spawn_feed = |session: &str| {
        let site = site.clone();
        let session = session.to_string();
        tokio::spawn(async move { feed_to_end(&site, &session).await })
    };
    let tab_one = spawn_feed(&alice);
    let tab_two = spawn_feed(&alice);
    let bobs = spawn_feed(&bob);
    tokio::time::sleep(Duration::from_millis(200)).await;
    sign_out(&site, &live, &alice).await;
    for tab in [tab_one, tab_two] {
        let (status, body) = tokio::time::timeout(Duration::from_secs(10), tab)
            .await
            .expect("both tabs close")
            .expect("the feed task");
        assert_eq!(status, StatusCode::OK);
        assert!(!body.contains("event:"), "{body}");
    }
    // Bob's feed is untouched: a notice reaches it while he is signed
    // in, and only his own signing out ends it.
    let api = sources.in_swarm_operator(SwarmId::new("bob"));
    api.create_channel_as_operator(
        kkt_api_agent::Actor::Operator(kkt_api_sim::preview_viewer().operator),
        kkt_api_agent::NewChannel {
            name: "for-bob".to_string(),
            open: true,
            purpose: None,
            members: Vec::new(),
        },
    )
    .await
    .expect("a channel, and its notice");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!bobs.is_finished(), "bob's feed stays open after receiving");
    sign_out(&site, &live, &bob).await;
    let (status, body) = tokio::time::timeout(Duration::from_secs(10), bobs)
        .await
        .expect("bob's feed ends at his sign-out")
        .expect("the feed task");
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("for-bob"), "{body}");
}

/// An open page's feed has no session to end and runs on, even when the
/// request carries a stale session cookie: a notice still reaches a
/// viewer on an open page.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "the live feed has no clock; real time only bounds how long the test waits"
)]
async fn an_open_pages_feed_runs_on() {
    let shutdown = Shutdown::new();
    let sources = Arc::new(
        Preview::new(
            Arc::new(FixedClock::new(start_time())),
            Arc::new(SeededEntropy::new(1)),
            PreviewSettings::DEFAULT,
            &shutdown,
        )
        .expect("the preview's constants are valid"),
    );
    let open_sessions = sessions(Access::Open);
    open_sessions.end("stale-cookie");
    let site = router(
        sources.clone() as Arc<dyn OperatorApi>,
        AllowedHosts::new(&[]).expect("loopback hosts"),
        Arc::new(Named::open()),
        open_sessions,
        Arc::new(kkt_log::testing::CapturedLog::default()),
        Settings::DEFAULT,
    );
    let spawn_open_feed = |cookie: Option<&'static str>| {
        let site = site.clone();
        tokio::spawn(async move {
            let mut request = HttpRequest::builder()
                .uri("/events")
                .header("Host", "localhost");
            if let Some(id) = cookie {
                request = request.header("Cookie", format!("kkt_session={id}"));
            }
            let response = site
                .oneshot(request.body(Body::empty()).expect("request"))
                .await
                .expect("response");
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("body");
            String::from_utf8_lossy(&bytes).into_owned()
        })
    };
    let feed = spawn_open_feed(None);
    let feed_with_stale_cookie = spawn_open_feed(Some("stale-cookie"));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let api = sources.in_swarm_operator(SwarmId::new("default"));
    api.create_channel_as_operator(
        kkt_api_agent::Actor::Operator(kkt_api_sim::preview_viewer().operator),
        kkt_api_agent::NewChannel {
            name: "open-news".to_string(),
            open: true,
            purpose: None,
            members: Vec::new(),
        },
    )
    .await
    .expect("a channel, and its notice");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!feed.is_finished(), "the open feed runs on");
    assert!(
        !feed_with_stale_cookie.is_finished(),
        "a stale cookie does not close an open page's feed"
    );
    // Only the server stopping ends them, and the notice is in both.
    shutdown.stop();
    for task in [feed, feed_with_stale_cookie] {
        let body = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("the feed ends when the server stops")
            .expect("the feed task");
        assert!(body.contains("open-news"), "{body}");
    }
}

#[tokio::test]
async fn sign_in_again_on_the_key_page_shows_the_reason_ends_the_session_and_links_to_login() {
    // Without sign-in, SignInAgain is a 403 refusal with the gate's reason.
    let open_sources = preview();
    let open_site = router(
        open_sources.clone() as Arc<dyn OperatorApi>,
        AllowedHosts::new(&[]).expect("loopback hosts"),
        Arc::new(Named {
            refusal: Some(Admit::SignInAgain("open refusal".to_string())),
            asked: Mutex::new(0),
        }),
        sessions(Access::Open),
        Arc::new(kkt_log::testing::CapturedLog::default()),
        Settings::DEFAULT,
    );
    for path in ["/", "/events"] {
        let (status, body) = get_as(&open_site, path, Some("someone")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
        assert_eq!(body, "open refusal", "{path}");
    }
    assert_eq!(open_sources.swarms(), [SwarmId::new(PREVIEW_SWARM)]);

    // With sign-in, feed and HEAD probes get 401 without ending the session,
    // a page request gets 403 HTML with the reason, ends the session, clears
    // the cookie, and links Sign in to `/login`, and `/logout` ends a live
    // session before it has visited a page.
    let sources = preview();
    let sessions_store = sessions(Access::SignIn);
    let first = sessions_store.start("alice".to_string());
    let second = sessions_store.start("bob".to_string());
    let second_token = sessions_store
        .form_token(Some(&second))
        .expect("a live session's token");
    let site = router(
        sources.clone() as Arc<dyn OperatorApi>,
        AllowedHosts::new(&[]).expect("loopback hosts"),
        Arc::new(Named {
            refusal: Some(Admit::SignInAgain("Sign in with the new key.".to_string())),
            asked: Mutex::new(0),
        }),
        sessions_store.clone(),
        Arc::new(kkt_log::testing::CapturedLog::default()),
        Settings::DEFAULT,
    );

    let (feed_status, feed_body) = get_as(&site, "/events", Some(&first)).await;
    assert_eq!(feed_status, StatusCode::UNAUTHORIZED);
    assert_eq!(feed_body, "Sign in with the new key.");
    let head = site
        .clone()
        .oneshot(
            HttpRequest::builder()
                .method("HEAD")
                .uri("/events")
                .header("Host", "localhost")
                .header("Cookie", format!("kkt_session={first}"))
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(head.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        sessions_store.session(Some(&first)),
        Session::Live("alice".to_string())
    );

    let page_response = site
        .clone()
        .oneshot(
            HttpRequest::builder()
                .uri("/")
                .header("Host", "localhost")
                .header("Cookie", format!("kkt_session={first}"))
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(page_response.status(), StatusCode::FORBIDDEN);
    let set_cookie = page_response
        .headers()
        .get("Set-Cookie")
        .and_then(|v| v.to_str().ok())
        .expect("clearing Set-Cookie")
        .to_string();
    assert!(set_cookie.starts_with("kkt_session=;"), "{set_cookie}");
    assert!(set_cookie.contains("Max-Age=0"), "{set_cookie}");
    let bytes = axum::body::to_bytes(page_response.into_body(), usize::MAX)
        .await
        .expect("body");
    let html = String::from_utf8_lossy(&bytes);
    assert!(html.contains("Sign in with the new key."), "{html}");
    assert!(
        html.contains("<a class=\"button\" href=\"/login\">Sign in</a>"),
        "{html}"
    );
    assert!(!html.contains("EventSource"), "{html}");
    assert_eq!(sessions_store.session(Some(&first)), Session::Ended);
    assert_eq!(sources.swarms(), [SwarmId::new(PREVIEW_SWARM)]);

    let logout_response = site
        .oneshot(
            HttpRequest::builder()
                .method("POST")
                .uri("/logout")
                .header("Host", "localhost")
                .header("Origin", "http://localhost")
                .header("Cookie", format!("kkt_session={second}"))
                .header("Content-Type", "application/x-www-form-urlencoded")
                .body(Body::from(format!("form_token={second_token}")))
                .expect("request"),
        )
        .await
        .expect("response");
    assert_eq!(logout_response.status(), StatusCode::SEE_OTHER);
    assert_eq!(sessions_store.session(Some(&second)), Session::Ended);
}
