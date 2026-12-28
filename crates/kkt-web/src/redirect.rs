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
use crate::sessions::{Access, Held, Session, Sessions};
use crate::sign_in::{self, EVENTS_PATH, LOGIN_PATH};
use crate::viewing::ViewerApi;
use crate::{ANNOUNCEMENT_PATH, ErrorPage, lanes, page};
use axum::extract::{Request, State};
use axum::http::uri::PathAndQuery;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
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
///
/// The page ties the browser's pending cookie to the `pending` bytes
/// [`RedirectGate::start_redirect`] returned and hands `pending` back
/// at most once, without reading `query` or `pending` itself. The gate
/// must therefore tie the provider's callback to that same pending
/// sign-in: [`RedirectGate::start_redirect`] puts fresh per-sign-in
/// correlation material drawn from injected randomness into `location`
/// and keeps the matching secrets and expectations in `pending` (such
/// as an unpredictable `state`, a PKCE verifier, and an ID-token
/// `nonce`), and [`RedirectGate::finish_redirect`] checks `query` (and
/// any token exchanged from it) against `pending`, returning
/// [`SignIn::Refused`] on any mismatch so a callback from another
/// sign-in cannot sign this browser in.
///
/// When a sign-in fails, the page tells the browser one fixed
/// sentence and logs only which step failed and a fixed kind of
/// failure. It never logs the gate's text, which can hold a query, a
/// code or a token: a gate that wants its detail in a log logs it
/// itself, from inside these calls.
pub trait RedirectGate: Gate {
    /// Where to send a viewer who must sign in, and what to keep until
    /// they return to the callback. `location` and `pending` must carry
    /// fresh per-sign-in binding material so [`RedirectGate::finish_redirect`]
    /// can verify that the callback belongs to this sign-in.
    fn start_redirect(&self) -> BoxFuture<'_, Redirect>;

    /// Who the returning viewer is, from the callback's raw query text
    /// and what [`RedirectGate::start_redirect`] kept. Must verify that
    /// `query` (and any token exchanged from it) matches `pending`, and
    /// refuse with [`SignIn::Refused`] if it does not. The answer is a
    /// [`SignIn`], as a key's answer is.
    fn finish_redirect<'a>(
        &'a self,
        query: &'a str,
        pending: Vec<u8>,
    ) -> BoxFuture<'a, SignIn<Self::SignedIn>>;
}

/// One listener's sign-in-by-redirect settings: the cookie names and
/// the callback path are the deployer's, so two listeners on one
/// machine need not share them. Checked by
/// [`router_with_redirect`](crate::router_with_redirect).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RedirectSignIn {
    /// The cookie that carries a session ID on this listener.
    pub session_cookie: String,
    /// The cookie that carries the pending sign-in's ID meanwhile.
    pub pending_cookie: String,
    /// Where the provider sends the viewer back, as the deployer
    /// exposes it, such as `/auth/callback`.
    pub callback_path: String,
    /// How long a pending sign-in is kept. Must be greater than zero.
    pub pending_lifetime: Duration,
    /// How many pending sign-ins this listener keeps at once. Must be
    /// at least `1`; when full after expired entries are pruned, new
    /// sign-ins are refused with `503` and `Retry-After` rather than
    /// evicting sign-ins already under way.
    pub max_pending: usize,
    /// Whether this listener is reached over HTTPS, from the
    /// configured public address: both of its cookies are marked
    /// `Secure`. It is never read from a request, whose `Host` a
    /// proxy that ends TLS can rewrite.
    pub secure: bool,
}

/// Why [`router_with_redirect`](crate::router_with_redirect) refused to
/// build the redirect page.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RedirectRefused {
    /// Sessions were made with [`Access::Open`], which serves no
    /// sign-in page.
    #[error("the page needs sessions that require sign-in")]
    OpenAccess,
    /// `session_cookie` or `pending_cookie` is empty or holds a byte an
    /// HTTP cookie name (`token`) may not hold.
    #[error("{which} is not a valid HTTP cookie name")]
    InvalidCookieName { which: &'static str },
    /// `session_cookie` or `pending_cookie` uses `__Host-` or
    /// `__Secure-` while `secure` is `false`.
    #[error("{which} uses a __Host- or __Secure- prefix, which requires secure = true")]
    InsecureCookiePrefix { which: &'static str },
    /// `session_cookie` and `pending_cookie` name the same cookie, so
    /// setting or clearing one would overwrite the other.
    #[error("session_cookie and pending_cookie must have different names")]
    DuplicateCookieNames,
    /// `callback_path` is not a plain relative route path, or collides
    /// with a path the page itself serves.
    #[error("callback_path is not a valid, unreserved route path")]
    InvalidCallbackPath,
    /// `pending_lifetime` is zero, so every pending sign-in would
    /// expire before its callback could arrive.
    #[error("pending_lifetime must be greater than zero")]
    ZeroPendingLifetime,
    /// `max_pending` is zero, so no pending sign-in could be kept.
    #[error("max_pending must be at least 1")]
    ZeroMaxPending,
}

impl RedirectSignIn {
    pub(crate) fn check(&self, access: Access) -> Result<(), RedirectRefused> {
        if access == Access::Open {
            return Err(RedirectRefused::OpenAccess);
        }
        check_cookie_name("session_cookie", &self.session_cookie, self.secure)?;
        check_cookie_name("pending_cookie", &self.pending_cookie, self.secure)?;
        if self.session_cookie == self.pending_cookie {
            return Err(RedirectRefused::DuplicateCookieNames);
        }
        check_callback_path(&self.callback_path)?;
        if self.pending_lifetime.is_zero() {
            return Err(RedirectRefused::ZeroPendingLifetime);
        }
        if self.max_pending == 0 {
            return Err(RedirectRefused::ZeroMaxPending);
        }
        Ok(())
    }
}

/// Whether `byte` is an RFC 9110 `tchar`, the alphabet of an HTTP
/// cookie name (`token`).
fn is_cookie_name_byte(byte: u8) -> bool {
    matches!(
        byte,
        b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.'
            | b'^' | b'_' | b'`' | b'|' | b'~' | b'0'..=b'9' | b'A'..=b'Z' | b'a'..=b'z'
    )
}

fn check_cookie_name(which: &'static str, name: &str, secure: bool) -> Result<(), RedirectRefused> {
    if name.is_empty() || !name.bytes().all(is_cookie_name_byte) {
        return Err(RedirectRefused::InvalidCookieName { which });
    }
    if !secure {
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("__host-") || lower.starts_with("__secure-") {
            return Err(RedirectRefused::InsecureCookiePrefix { which });
        }
    }
    Ok(())
}

fn check_callback_path(path: &str) -> Result<(), RedirectRefused> {
    if !path.starts_with('/')
        || path.len() <= 1
        || path.ends_with('/')
        || path.contains("//")
        || !path
            .bytes()
            .all(|b| (0x21..=0x7e).contains(&b) && !matches!(b, b'?' | b'#' | b'\\' | b'{' | b'}'))
    {
        return Err(RedirectRefused::InvalidCallbackPath);
    }
    let Ok(parsed) = path.parse::<PathAndQuery>() else {
        return Err(RedirectRefused::InvalidCallbackPath);
    };
    if parsed.query().is_some() || parsed.as_str() != path {
        return Err(RedirectRefused::InvalidCallbackPath);
    }
    let reserved = matches!(
        path,
        "/" | LOGIN_PATH
            | LOGOUT_PATH
            | EVENTS_PATH
            | "/history"
            | ANNOUNCEMENT_PATH
            | "/instructions"
            | lanes::LANES_PATH
            | "/stale-agents"
            | "/stale-agents/hide"
            | "/channels/create"
    ) || path.starts_with("/channels/")
        || path.starts_with("/agents/")
        || path.starts_with("/lanes/");
    if reserved {
        return Err(RedirectRefused::InvalidCallbackPath);
    }
    Ok(())
}

/// What one pending sign-in keeps: the gate's state and where the
/// viewer was going.
struct PendingState {
    pending: Vec<u8>,
    return_path: String,
    put_at: kkt_clock::Time,
}

/// Pending sign-ins, capped at `max`, taken back exactly once and only
/// within their lifetime. When full after expired entries are pruned,
/// new entries are refused rather than evicting live ones.
pub(crate) struct Pending {
    lifetime: Duration,
    max: usize,
    states: Mutex<HashMap<String, PendingState>>,
}

impl Pending {
    pub(crate) fn new(lifetime: Duration, max: usize) -> Pending {
        Pending {
            lifetime,
            max,
            states: Mutex::new(HashMap::new()),
        }
    }

    /// Prunes expired entries and checks whether there is room for a
    /// new pending sign-in at `now`. Returns `Err(retry_after_secs)`
    /// when `max` live entries are already held.
    pub(crate) fn has_room(&self, now: kkt_clock::Time) -> Result<(), u64> {
        let mut states = self.states();
        states.retain(|_, state| self.within_lifetime(state, now));
        if states.len() >= self.max {
            return Err(self.retry_after(&states, now));
        }
        Ok(())
    }

    /// Keeps `pending` and its return path under `id`, timed by the
    /// sessions' clock, as `now`, unless `max` live entries are already
    /// held after pruning expired ones. Never evicts a live entry.
    pub(crate) fn try_put(
        &self,
        id: String,
        pending: Vec<u8>,
        return_path: String,
        now: kkt_clock::Time,
    ) -> Result<(), u64> {
        let mut states = self.states();
        states.retain(|_, state| self.within_lifetime(state, now));
        if states.len() >= self.max && !states.contains_key(&id) {
            return Err(self.retry_after(&states, now));
        }
        states.insert(
            id,
            PendingState {
                pending,
                return_path,
                put_at: now,
            },
        );
        Ok(())
    }

    /// Whole seconds (at least `1`) until the earliest-expiring live
    /// entry leaves `states`.
    fn retry_after(&self, states: &HashMap<String, PendingState>, now: kkt_clock::Time) -> u64 {
        let remaining = states
            .values()
            .map(|state| {
                let age = (now - state.put_at).to_std().unwrap_or(Duration::ZERO);
                self.lifetime.saturating_sub(age)
            })
            .min()
            .unwrap_or(self.lifetime);
        let secs = remaining
            .as_secs()
            .saturating_add(u64::from(remaining.subsec_nanos() > 0));
        secs.max(1)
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

/// What a delivery-time [`Recheck`] found.
pub(crate) enum RecheckOutcome {
    /// The same viewer is still admitted at the required level.
    Pass,
    /// The session ended or is no longer admitted as that viewer.
    Fail,
    /// The gate turned the session away with a reason and offered sign-in.
    SignInAgain(String),
}

/// A check that the viewer a request began with is still admitted, for
/// the same session. Put on the request by the redirect page's
/// admission, and asked again before each answer is sent.
#[derive(Clone)]
pub(crate) struct Recheck {
    check: Arc<dyn Fn() -> BoxFuture<'static, RecheckOutcome> + Send + Sync>,
    watch: Arc<dyn Fn() -> Option<crate::SessionEnd> + Send + Sync>,
}

impl Recheck {
    pub(crate) async fn outcome(&self) -> RecheckOutcome {
        (self.check)().await
    }

    pub(crate) async fn passes(&self) -> bool {
        matches!(self.outcome().await, RecheckOutcome::Pass)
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

/// What a viewer is told when `max_pending` sign-ins are already in
/// flight.
const SIGN_IN_BUSY: &str =
    "Too many sign-ins are already under way. Please wait a moment and try again.";

/// Records that a sign-in failed: which step, and a fixed kind. The
/// gate's own text is never logged — it can hold a query, a code or a
/// token — so the product's gate logs its own detail.
fn log_failure(log: &Arc<dyn Log>, step: &'static str, kind: &'static str) {
    log.record(
        Level::Error,
        module_path!(),
        format_args!("sign-in by redirect failed"),
        &[Field::display("step", &step), Field::display("kind", &kind)],
    );
}

fn append_header(response: &mut Response, log: &dyn Log, name: HeaderName, value: &str) {
    match HeaderValue::from_str(value) {
        Ok(value) => {
            response.headers_mut().append(name, value);
        }
        Err(error) => {
            log.record(
                Level::Error,
                module_path!(),
                format_args!("could not encode response header"),
                &[
                    Field::display("header", &name),
                    Field::display("error", &error),
                ],
            );
        }
    }
}

fn too_many_pending(log: &Arc<dyn Log>, retry_after_secs: u64) -> Response {
    log.record(
        Level::Warn,
        module_path!(),
        format_args!("refused to start a redirect sign-in: pending sign-ins are at the limit"),
        &[Field::display("retry_after_s", &retry_after_secs)],
    );
    let mut response = redirect_error(log, StatusCode::SERVICE_UNAVAILABLE, SIGN_IN_BUSY);
    append_header(
        &mut response,
        log.as_ref(),
        header::RETRY_AFTER,
        &retry_after_secs.to_string(),
    );
    response
}

/// Sends a viewer who must sign in on the redirect round trip, or
/// shows why that cannot start. Never a key form: this page has none.
pub(crate) async fn begin_redirect<S: Held>(
    site: &RedirectSite<S>,
    return_path: String,
    _headers: &HeaderMap,
) -> Response {
    if let Err(retry_after) = site.pending.has_room(site.sessions.now()) {
        return too_many_pending(&site.log, retry_after);
    }
    match site.gate.start_redirect().await {
        Redirect::To { location, pending } => {
            let Ok(location) = HeaderValue::from_str(&location) else {
                log_failure(&site.log, "start", "invalid_location");
                return redirect_error(
                    &site.log,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    SIGN_IN_FAILED,
                );
            };
            let id = site.sessions.new_id();
            let Ok(cookie) = HeaderValue::from_str(&pending_cookie(
                &site.sign_in,
                &id,
                site.sign_in.pending_lifetime,
                site.sign_in.secure,
            )) else {
                log_failure(&site.log, "start", "invalid_cookie");
                return redirect_error(
                    &site.log,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    SIGN_IN_FAILED,
                );
            };
            if let Err(retry_after) =
                site.pending
                    .try_put(id, pending, return_path, site.sessions.now())
            {
                return too_many_pending(&site.log, retry_after);
            }
            let mut response = StatusCode::SEE_OTHER.into_response();
            response.headers_mut().insert(header::LOCATION, location);
            response.headers_mut().append(header::SET_COOKIE, cookie);
            response
        }
        Redirect::NotOffered => {
            log_failure(&site.log, "start", "not_offered");
            redirect_error(&site.log, StatusCode::INTERNAL_SERVER_ERROR, SIGN_IN_FAILED)
        }
        Redirect::Failed(_reason) => {
            log_failure(&site.log, "start", "failed");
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
    let max_age = lifetime
        .as_secs()
        .saturating_add(u64::from(lifetime.subsec_nanos() > 0));
    format!(
        "{}={id}; Path=/; HttpOnly; SameSite=Lax;{secure} Max-Age={max_age}",
        sign_in.pending_cookie,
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

/// Clears the pending cookie, with the `Secure` it was set with: a
/// cookie set `Secure` (or under a `__Host-` or `__Secure-` name) is
/// only deleted by a clearing cookie that matches it.
fn clear_pending_cookie(sign_in: &RedirectSignIn) -> String {
    let secure = if sign_in.secure { " Secure;" } else { "" };
    format!(
        "{}=; Path=/; HttpOnly; SameSite=Lax;{secure} Max-Age=0",
        sign_in.pending_cookie
    )
}

/// Whether `request` can begin a browser sign-in round trip: only a
/// `GET` for a page other than the live event feed. Non-`GET` requests
/// and the live feed get `401` and store no pending state.
fn can_redirect_to_sign_in(request: &Request) -> bool {
    *request.method() == Method::GET && request.uri().path() != EVENTS_PATH
}

/// Ends the viewer's session, clears its cookie, and shows the gate's
/// reason with a link that starts sign-in. Feed and `HEAD` probes get
/// `401` without ending the session yet, so an open tab's reload still
/// reaches this notice.
fn sign_in_again_response<S: Held>(
    site: &RedirectSite<S>,
    is_probe: bool,
    sign_in_path: String,
    session_id: Option<&str>,
    reason: String,
) -> Response {
    if is_probe {
        return (StatusCode::UNAUTHORIZED, reason).into_response();
    }
    if let Some(id) = session_id {
        site.sessions.end(id);
    }
    let cleared = clear_session_cookie(&site.sign_in.session_cookie, site.sign_in.secure);
    let mut response = crate::sign_in_again_page(site.log.as_ref(), reason, sign_in_path);
    append_header(
        &mut response,
        site.log.as_ref(),
        header::SET_COOKIE,
        &cleared,
    );
    response
}

/// Lets a request through only once the gate admits its viewer, with
/// the application in that viewer's swarm on the request, as
/// `viewing::admit` does for the key page. A viewer who must sign in
/// on a `GET` page request goes on the redirect round trip instead of
/// to a key form; non-`GET` requests and the live feed get `401` and
/// store no pending sign-in. A viewer turned away with
/// [`Admit::SignInAgain`] has their session ended, sees the gate's
/// reason, and is offered sign-in. A refused viewer gets `403` and the
/// reason.
///
/// Before the answer is sent, the same session is asked about again:
/// it must still admit the same viewer the request began with, or the
/// answer is discarded and the viewer sees the [`Admit::SignInAgain`]
/// notice, goes on the round trip (on `GET`), or gets `401`
/// (otherwise). The live feed checks before each of its notices
/// instead.
pub(crate) async fn admit_redirect<S: Held>(
    State(site): State<Arc<RedirectSite<S>>>,
    mut request: Request,
    next: Next,
) -> Response {
    let headers = request.headers().clone();
    let is_feed = request.uri().path() == EVENTS_PATH;
    let is_probe = is_feed || *request.method() == Method::HEAD;
    let can_redirect = can_redirect_to_sign_in(&request);
    let session_id = sign_in::session_cookie_named(&headers, &site.sign_in.session_cookie);
    // Admission on this page requires a live session of its own: a
    // gate that would admit a request with none is never asked.
    let session = site.sessions.session(session_id.as_deref());
    if !matches!(session, Session::Live(_)) {
        if !can_redirect {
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
                required,
            );
            request.extensions_mut().insert(recheck.clone());
            let wanted = if can_redirect {
                return_path(request.uri(), &site.sign_in.callback_path)
            } else {
                "/".to_string()
            };
            let response = next.run(request).await;
            if is_feed {
                return response;
            }
            match recheck.outcome().await {
                RecheckOutcome::Pass => response,
                RecheckOutcome::SignInAgain(reason) => {
                    sign_in_again_response(&site, is_probe, wanted, session_id.as_deref(), reason)
                }
                RecheckOutcome::Fail if can_redirect => {
                    begin_redirect(&site, wanted, &headers).await
                }
                RecheckOutcome::Fail => (StatusCode::UNAUTHORIZED, "sign in first").into_response(),
            }
        }
        Admit::No(reason) if !can_redirect => (StatusCode::UNAUTHORIZED, reason).into_response(),
        Admit::No(_) => {
            let path = return_path(request.uri(), &site.sign_in.callback_path);
            begin_redirect(&site, path, &headers).await
        }
        Admit::SignInAgain(reason) => {
            let path = if can_redirect {
                return_path(request.uri(), &site.sign_in.callback_path)
            } else {
                "/".to_string()
            };
            sign_in_again_response(&site, is_probe, path, session_id.as_deref(), reason)
        }
        Admit::Refused(reason) => (StatusCode::FORBIDDEN, reason).into_response(),
    }
}

/// The recheck for the viewer a request began with: the same session,
/// asked again, must admit the same viewer — the same swarm, the same
/// user — who may still `Read` at the highest level the answer
/// read at, recorded where it was read. A viewer admitted in another swarm, as another user,
/// or with a scope that no longer covers the page, fails it, however
/// much access they still hold elsewhere.
pub(crate) fn recheck_for<S: Held>(
    gate: Arc<dyn RedirectGate<SignedIn = S>>,
    sessions: Arc<Sessions<S>>,
    session_id: Option<String>,
    expected: Viewer,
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
                    return RecheckOutcome::Fail;
                }
                match gate.admits(session).await {
                    Admit::Yes(viewer)
                        if viewer.swarm == expected.swarm
                            && viewer.operator.user() == expected.operator.user()
                            && viewer
                                .operator
                                .may_at(kkt_api_agent::Permission::Read, required.get())
                                .is_ok() =>
                    {
                        RecheckOutcome::Pass
                    }
                    Admit::SignInAgain(reason) => RecheckOutcome::SignInAgain(reason),
                    Admit::Yes(_) | Admit::No(_) | Admit::Refused(_) => RecheckOutcome::Fail,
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
    let clear = clear_pending_cookie(&site.sign_in);
    let Some((pending, return_path)) = taken else {
        let mut response = redirect_error(
            &site.log,
            StatusCode::BAD_REQUEST,
            "this sign-in link has expired or was already used; \
             go back to the page you wanted and sign in again",
        );
        append_header(&mut response, site.log.as_ref(), header::SET_COOKIE, &clear);
        return response;
    };
    match site.gate.finish_redirect(&query, pending).await {
        SignIn::Admitted(holder) => {
            let session_id = site.sessions.start(holder);
            let mut response = StatusCode::SEE_OTHER.into_response();
            append_header(
                &mut response,
                site.log.as_ref(),
                header::LOCATION,
                &return_path,
            );
            for cookie in [
                session_cookie(&site.sign_in, &session_id, site.sessions.lifetime()),
                clear,
            ] {
                append_header(
                    &mut response,
                    site.log.as_ref(),
                    header::SET_COOKIE,
                    &cookie,
                );
            }
            response
        }
        SignIn::Refused(_reason) => {
            log_failure(&site.log, "callback", "refused");
            let mut response = redirect_error(&site.log, StatusCode::UNAUTHORIZED, SIGN_IN_FAILED);
            append_header(&mut response, site.log.as_ref(), header::SET_COOKIE, &clear);
            response
        }
    }
}

/// Ends the viewer's session and sends them to the front page, which
/// sends them on the round trip at once. A change, so it needs the
/// form token, as signing out on the key page does.
pub(crate) async fn logout_redirect(
    State(log): State<Arc<dyn Log>>,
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
    let cleared = clear_session_cookie(forms.session_cookie_name(), forms.cookie_secure());
    let mut response = StatusCode::SEE_OTHER.into_response();
    append_header(&mut response, log.as_ref(), header::LOCATION, "/");
    append_header(&mut response, log.as_ref(), header::SET_COOKIE, &cleared);
    response
}
