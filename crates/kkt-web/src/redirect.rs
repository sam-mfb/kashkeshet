//! Sign-in by redirect: a gate whose viewers leave the page to sign in
//! through a provider and return to a callback on the page. Only built
//! with the `multi_org` feature, for a product built on the shared
//! crates; kkt's own page signs in with a key and never builds this.
//!
//! The page keeps what the gate hands out at the start of a sign-in
//! (`pending`) and the path the viewer asked for together on the server,
//! under a random ID in a short-lived cookie. The callback takes that
//! state back exactly once. Every response, and every notice on the
//! live feed, is checked again through the gate before it is sent: the
//! viewer must still be the viewer the request began with.

use crate::gate::{Admit, Gate, SignIn, SignInRefused, Viewer};
use crate::sessions::{Held, Session, Sessions};
use crate::sign_in::{self, EVENTS_PATH};
use crate::viewing::ViewerApi;
use crate::{ErrorPage, page};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use futures::future::BoxFuture;
use kkt_log::{Field, Level, Log};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// How starting a sign-in by redirect went, as the gate answers it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Redirect {
    /// The gate does not sign in this way.
    NotOffered,
    /// Send the viewer to `location`; keep `pending` until they return.
    To { location: String, pending: Vec<u8> },
    /// It could not start, for this reason.
    Failed(SignInRefused),
}

/// A gate that signs a viewer in by redirect and callback. The page
/// holds the round trip; the gate owns what the trip means: where the
/// viewer goes, what is kept meanwhile, and who the callback admits.
pub trait RedirectGate: Gate {
    /// Where to send a viewer who must sign in, and what to keep until
    /// they return to the callback.
    fn start_redirect(&self) -> BoxFuture<'_, Redirect>;

    /// Who the returning viewer is, from the callback's raw query text
    /// and what [`RedirectGate::start_redirect`] kept. The answer is a
    /// [`SignIn`], as a key's answer is.
    fn finish_redirect<'a>(
        &'a self,
        query: &'a str,
        pending: Vec<u8>,
    ) -> BoxFuture<'a, SignIn<Self::SignedIn>>;
}

/// One listener's sign-in-by-redirect settings: the cookie names and
/// the callback path are the deployer's, so two listeners on one
/// machine need not share them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RedirectSignIn {
    /// The cookie that carries a session ID on this listener.
    pub session_cookie: String,
    /// The cookie that carries the pending sign-in's ID meanwhile.
    pub pending_cookie: String,
    /// Where the provider sends the viewer back, as the deployer
    /// exposes it, such as `/auth/callback`.
    pub callback_path: String,
    /// How long a pending sign-in is kept.
    pub pending_lifetime: Duration,
    /// Whether this listener is reached over HTTPS, from the
    /// configured public address: both of its cookies are marked
    /// `Secure`. It is never read from a request, whose `Host` a
    /// proxy that ends TLS can rewrite.
    pub secure: bool,
}

/// Sessions made with `Access::Open`, handed to
/// [`router_with_redirect`](crate::router_with_redirect), which serves
/// no open page.
#[derive(Debug, thiserror::Error)]
#[error("the page needs sessions that require sign-in")]
pub struct OpenAccess;

/// What one pending sign-in keeps: the gate's state and where the
/// viewer was going.
struct PendingState {
    pending: Vec<u8>,
    return_path: String,
    put_at: kkt_clock::Time,
}

/// Pending sign-ins, taken back exactly once and only within their
/// lifetime.
pub(crate) struct Pending {
    lifetime: Duration,
    states: Mutex<HashMap<String, PendingState>>,
}

impl Pending {
    pub(crate) fn new(lifetime: Duration) -> Pending {
        Pending {
            lifetime,
            states: Mutex::new(HashMap::new()),
        }
    }

    /// Keeps `pending` and its return path under `id`, timed by the
    /// sessions' clock, as `now`.
    pub(crate) fn put(
        &self,
        id: String,
        pending: Vec<u8>,
        return_path: String,
        now: kkt_clock::Time,
    ) {
        let mut states = self.states();
        states.retain(|_, state| self.within_lifetime(state, now));
        states.insert(
            id,
            PendingState {
                pending,
                return_path,
                put_at: now,
            },
        );
    }

    /// Takes the state under `id` back, once. An unknown or expired ID
    /// gives nothing, and an expired state is dropped either way.
    pub(crate) fn take(&self, id: &str, now: kkt_clock::Time) -> Option<(Vec<u8>, String)> {
        let state = self.states().remove(id)?;
        if self.within_lifetime(&state, now) {
            Some((state.pending, state.return_path))
        } else {
            None
        }
    }

    fn within_lifetime(&self, state: &PendingState, now: kkt_clock::Time) -> bool {
        // A clock that moved backwards gives a negative age, counted
        // as zero, as a session's age is.
        let age = (now - state.put_at).to_std().unwrap_or(Duration::ZERO);
        age < self.lifetime
    }

    fn states(&self) -> std::sync::MutexGuard<'_, HashMap<String, PendingState>> {
        self.states.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The highest level a response has read at, as it was read. Put on
/// the request by the redirect page's admission, raised by a page
/// that reads a higher level's record (the front page and the history
/// read this server run), and read by the recheck before the answer
/// is sent: a page is checked at the level of what it actually read,
/// not only at its route's level.
#[derive(Clone)]
pub(crate) struct RequiredLevel(pub Arc<Mutex<kkt_api_agent::Scope>>);

impl RequiredLevel {
    pub(crate) fn new() -> RequiredLevel {
        RequiredLevel(Arc::new(Mutex::new(kkt_api_agent::Scope::Swarm)))
    }

    /// Records a read at `level`, when it is higher than so far.
    pub(crate) fn raise(&self, level: kkt_api_agent::Scope) {
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if level > *held {
            *held = level;
        }
    }

    fn get(&self) -> kkt_api_agent::Scope {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A check that the viewer a request began with is still admitted, for
/// the same session. Put on the request by the redirect page's
/// admission, and asked again before each answer is sent.
#[derive(Clone)]
pub(crate) struct Recheck {
    check: Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>,
    watch: Arc<dyn Fn() -> Option<crate::SessionEnd> + Send + Sync>,
}

impl Recheck {
    pub(crate) async fn passes(&self) -> bool {
        (self.check)().await
    }

    /// A watch that finishes when the request's session is ended, for
    /// a live feed, which closes at once rather than at its next
    /// notice. `None` when the request carried no session.
    pub(crate) fn session_end(&self) -> Option<crate::SessionEnd> {
        (self.watch)()
    }
}

/// The redirect page's parts, as its admission and callback share them.
pub(crate) struct RedirectSite<S> {
    pub gate: Arc<dyn RedirectGate<SignedIn = S>>,
    pub sessions: Arc<Sessions<S>>,
    pub api: Arc<dyn kkt_api_operator::OperatorApi>,
    pub pending: Arc<Pending>,
    pub sign_in: RedirectSignIn,
    pub log: Arc<dyn Log>,
}

/// Where signing out lives, which a return path may not name either:
/// it would end the session the callback just started.
const LOGOUT_PATH: &str = "/logout";

/// The path a viewer asked for, kept as the return path. It is kept
/// only if it starts with a single `/`, has no backslash and no
/// control character, and is not the callback or the logout; the
/// saved text is the path with its query. Anything else — an
/// absolute-form target, a protocol-relative path, a backslash a
/// browser would read as a separator — becomes `/`, so a saved path
/// can never send a signed-in viewer to another origin, back into
/// sign-in, or straight back out.
pub(crate) fn return_path(uri: &axum::http::Uri, callback_path: &str) -> String {
    if uri.scheme().is_some() || uri.authority().is_some() {
        return "/".to_string();
    }
    let Some(path_and_query) = uri.path_and_query() else {
        return "/".to_string();
    };
    let text = path_and_query.as_str();
    let path = path_and_query.path();
    if !text.starts_with('/')
        || text.starts_with("//")
        || text.bytes().any(|b| b == b'\\' || b.is_ascii_control())
        || path == callback_path
        || path == LOGOUT_PATH
    {
        return "/".to_string();
    }
    text.to_string()
}

/// What a viewer is told when sign-in cannot start or finish: one
/// fixed sentence. The gate's reason is the provider's text, which
/// can hold anything; it goes to the log, never to the browser. No
/// query text, code or token is logged with it.
pub(crate) const SIGN_IN_FAILED: &str =
    "Signing in did not work. Please go back to the page you wanted and try again.";

/// Records why a sign-in failed, for the operator to find.
fn log_failure(log: &Arc<dyn Log>, reason: &str) {
    log.record(
        Level::Error,
        module_path!(),
        format_args!("sign-in by redirect failed"),
        &[Field::display("reason", &reason)],
    );
}

/// Sends a viewer who must sign in on the redirect round trip, or
/// shows why that cannot start. Never a key form: this page has none.
pub(crate) async fn begin_redirect<S: Held>(
    site: &RedirectSite<S>,
    return_path: String,
    _headers: &HeaderMap,
) -> Response {
    match site.gate.start_redirect().await {
        Redirect::To { location, pending } => {
            let id = site.sessions.new_id();
            site.pending
                .put(id.clone(), pending, return_path, site.sessions.now());
            (
                StatusCode::SEE_OTHER,
                [
                    (header::LOCATION, location),
                    (
                        header::SET_COOKIE,
                        pending_cookie(
                            &site.sign_in,
                            &id,
                            site.sign_in.pending_lifetime,
                            site.sign_in.secure,
                        ),
                    ),
                ],
            )
                .into_response()
        }
        Redirect::NotOffered => {
            log_failure(&site.log, "sign-in by redirect is not offered");
            redirect_error(&site.log, StatusCode::INTERNAL_SERVER_ERROR, SIGN_IN_FAILED)
        }
        Redirect::Failed(reason) => {
            log_failure(&site.log, &reason.to_string());
            redirect_error(&site.log, StatusCode::INTERNAL_SERVER_ERROR, SIGN_IN_FAILED)
        }
    }
}

/// An error page for a sign-in that cannot start or finish. There is
/// no key form on it: signing in again by redirect is the only way in,
/// from a page that needs it.
pub(crate) fn redirect_error(log: &Arc<dyn Log>, status: StatusCode, message: &str) -> Response {
    let body = ErrorPage {
        status: status.as_u16(),
        message: message.to_string(),
        sign_out: false,
        form_token: String::new(),
    };
    let rendered = page(log.as_ref(), body);
    (status, rendered.into_body()).into_response()
}

/// The pending sign-in's cookie: host-only (no `Domain`), short-lived
/// and `SameSite=Lax`, so the provider's top-level return to the
/// callback carries it while other sites' requests do not.
fn pending_cookie(sign_in: &RedirectSignIn, id: &str, lifetime: Duration, secure: bool) -> String {
    let secure = if secure { " Secure;" } else { "" };
    format!(
        "{}={id}; Path=/; HttpOnly; SameSite=Lax;{secure} Max-Age={}",
        sign_in.pending_cookie,
        lifetime.as_secs()
    )
}

/// The redirect page's session cookie: host-only, `HttpOnly` and
/// `SameSite=Lax`, so it survives the cross-site return from the
/// provider, which `Strict` would not. `Lax` is safe here because no
/// `GET` on this page changes anything and every `POST`, signing out
/// included, checks its form token. `Secure` comes from the
/// listener's configured address, never from a request.
fn session_cookie(sign_in: &RedirectSignIn, id: &str, lifetime: Duration) -> String {
    let secure = if sign_in.secure { " Secure;" } else { "" };
    format!(
        "{}={id}; Path=/; HttpOnly; SameSite=Lax;{secure} Max-Age={}",
        sign_in.session_cookie,
        lifetime.as_secs()
    )
}

/// Clears the redirect page's session cookie.
fn clear_session_cookie(name: &str, secure: bool) -> String {
    let secure = if secure { " Secure;" } else { "" };
    format!("{name}=; Path=/; HttpOnly; SameSite=Lax;{secure} Max-Age=0")
}

/// Clears the pending cookie.
fn clear_pending_cookie(sign_in: &RedirectSignIn) -> String {
    format!(
        "{}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0",
        sign_in.pending_cookie
    )
}

/// Lets a request through only once the gate admits its viewer, with
/// the application in that viewer's swarm on the request, as
/// `viewing::admit` does for the key page. A viewer who must sign in
/// goes on the redirect round trip instead of to a key form, or gets
/// `401` on the live feed, which cannot redirect. A refused viewer
/// gets `403` and the reason.
///
/// Before the answer is sent, the same session is asked about again:
/// it must still admit the same viewer the request began with, or the
/// answer is discarded and the viewer goes on the round trip instead.
/// The live feed checks before each of its notices instead.
pub(crate) async fn admit_redirect<S: Held>(
    State(site): State<Arc<RedirectSite<S>>>,
    mut request: Request,
    next: Next,
) -> Response {
    let headers = request.headers().clone();
    let session_id = sign_in::session_cookie_named(&headers, &site.sign_in.session_cookie);
    // Admission on this page requires a live session of its own: a
    // gate that would admit a request with none is never asked.
    let session = site.sessions.session(session_id.as_deref());
    if !matches!(session, Session::Live(_)) {
        if request.uri().path() == EVENTS_PATH {
            return (StatusCode::UNAUTHORIZED, "sign in first").into_response();
        }
        let path = return_path(request.uri(), &site.sign_in.callback_path);
        return begin_redirect(&site, path, &headers).await;
    }
    match site.gate.admits(session).await {
        Admit::Yes(viewer) => {
            let in_swarm = site.api.in_swarm_operator(viewer.swarm.clone());
            request.extensions_mut().insert(ViewerApi {
                api: in_swarm,
                operator: viewer.operator.clone(),
            });
            let required = RequiredLevel::new();
            request.extensions_mut().insert(required.clone());
            let recheck = recheck_for(
                site.gate.clone(),
                site.sessions.clone(),
                session_id.clone(),
                viewer,
                page_level(request.uri().path()),
                required,
            );
            request.extensions_mut().insert(recheck.clone());
            let is_feed = request.uri().path() == EVENTS_PATH;
            let wanted = return_path(request.uri(), &site.sign_in.callback_path);
            let response = next.run(request).await;
            if is_feed || recheck.passes().await {
                response
            } else {
                begin_redirect(&site, wanted, &headers).await
            }
        }
        Admit::No(reason) if request.uri().path() == EVENTS_PATH => {
            (StatusCode::UNAUTHORIZED, reason).into_response()
        }
        Admit::No(_) => {
            let path = return_path(request.uri(), &site.sign_in.callback_path);
            begin_redirect(&site, path, &headers).await
        }
        Admit::Refused(reason) => (StatusCode::FORBIDDEN, reason).into_response(),
    }
}

/// The level of a page, which a recheck's scope must cover: the
/// lanes are the org's, the server announcement is the server's, and
/// every other page, the live feed included, is its swarm's. This is
/// the page's part of the levels the application's operations are
/// checked at; a page that shows another level's record (the front
/// page shows this run) is gated by that record's own rule as well.
pub(crate) fn page_level(path: &str) -> kkt_api_agent::Scope {
    use kkt_api_agent::Scope;
    if path == crate::ANNOUNCEMENT_PATH {
        Scope::Server
    } else if path == crate::lanes::LANES_PATH || path.starts_with("/lanes/") {
        Scope::Org
    } else {
        Scope::Swarm
    }
}

/// The recheck for the viewer a request began with: the same session,
/// asked again, must admit the same viewer — the same swarm, the same
/// user — who may still `Read` at the level of the page the answer
/// belongs to. A viewer admitted in another swarm, as another user,
/// or with a scope that no longer covers the page, fails it, however
/// much access they still hold elsewhere.
pub(crate) fn recheck_for<S: Held>(
    gate: Arc<dyn RedirectGate<SignedIn = S>>,
    sessions: Arc<Sessions<S>>,
    session_id: Option<String>,
    expected: Viewer,
    level: kkt_api_agent::Scope,
    required: RequiredLevel,
) -> Recheck {
    let watch_sessions = sessions.clone();
    let watch_id = session_id.clone();
    Recheck {
        watch: Arc::new(move || watch_id.as_deref().map(|id| watch_sessions.session_end(id))),
        check: Arc::new(move || {
            let gate = gate.clone();
            let sessions = sessions.clone();
            let session_id = session_id.clone();
            let expected = expected.clone();
            let required = required.clone();
            Box::pin(async move {
                // A recheck, like admission, requires the session
                // itself to be live, whatever the gate would say.
                let session = sessions.session(session_id.as_deref());
                if !matches!(session, Session::Live(_)) {
                    return false;
                }
                match gate.admits(session).await {
                    Admit::Yes(viewer) => {
                        viewer.swarm == expected.swarm
                            && viewer.operator.user() == expected.operator.user()
                            && viewer
                                .operator
                                .may_at(kkt_api_agent::Permission::Read, level.max(required.get()))
                                .is_ok()
                    }
                    Admit::No(_) | Admit::Refused(_) => false,
                }
            })
        }),
    }
}

/// The provider's return. Takes the pending state back exactly once,
/// asks the gate who the returning viewer is, and on admission starts
/// their session and sends them to the path they first asked for.
pub(crate) async fn callback<S: Held>(
    State(site): State<Arc<RedirectSite<S>>>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    let query = request.uri().query().unwrap_or("").to_string();
    let pending_id = sign_in::session_cookie_named(&headers, &site.sign_in.pending_cookie);
    let taken = pending_id
        .as_deref()
        .and_then(|id| site.pending.take(id, site.sessions.now()));
    let Some((pending, return_path)) = taken else {
        let mut response = redirect_error(
            &site.log,
            StatusCode::BAD_REQUEST,
            "this sign-in link has expired or was already used; \
             go back to the page you wanted and sign in again",
        );
        response.headers_mut().append(
            header::SET_COOKIE,
            clear_pending_cookie(&site.sign_in)
                .parse()
                .expect("a cookie this page made"),
        );
        return response;
    };
    match site.gate.finish_redirect(&query, pending).await {
        SignIn::Admitted(holder) => {
            let session_id = site.sessions.start(holder);
            let mut response =
                (StatusCode::SEE_OTHER, [(header::LOCATION, return_path)]).into_response();
            for cookie in [
                session_cookie(&site.sign_in, &session_id, site.sessions.lifetime()),
                clear_pending_cookie(&site.sign_in),
            ] {
                response.headers_mut().append(
                    header::SET_COOKIE,
                    cookie.parse().expect("a cookie this page made"),
                );
            }
            response
        }
        SignIn::Refused(reason) => {
            log_failure(&site.log, &reason.to_string());
            let mut response = redirect_error(&site.log, StatusCode::UNAUTHORIZED, SIGN_IN_FAILED);
            response.headers_mut().append(
                header::SET_COOKIE,
                clear_pending_cookie(&site.sign_in)
                    .parse()
                    .expect("a cookie this page made"),
            );
            response
        }
    }
}

/// Ends the viewer's session and sends them to the front page, which
/// sends them on the round trip at once. A change, so it needs the
/// form token, as signing out on the key page does.
pub(crate) async fn logout_redirect(
    State(forms): State<Arc<dyn crate::viewing::Forms>>,
    headers: HeaderMap,
    change: Result<crate::change::Change<crate::change::NoFields>, Response>,
) -> Response {
    if !sign_in::same_origin(&headers) {
        return (
            StatusCode::FORBIDDEN,
            "refused: the form was sent from another site",
        )
            .into_response();
    }
    let session = sign_in::session_cookie_named(&headers, forms.session_cookie_name());
    // A live session ends, whatever the gate would say of it now: a
    // viewer the gate no longer admits can still sign out, and doing
    // so closes their feeds. The form token is still required.
    if forms.session_live(session.as_deref()) {
        if let Err(refusal) = change {
            return refusal;
        }
        if let Some(id) = &session {
            forms.sign_out(id);
        }
    }
    (
        StatusCode::SEE_OTHER,
        [
            (header::LOCATION, "/".to_string()),
            (
                header::SET_COOKIE,
                clear_session_cookie(forms.session_cookie_name(), forms.cookie_secure()),
            ),
        ],
    )
        .into_response()
}
