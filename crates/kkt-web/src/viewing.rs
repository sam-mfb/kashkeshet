//! Who is viewing each request. [`admit`] asks the [`Gate`] about every
//! request to a page or the live feed and puts the application's
//! operations in the admitted viewer's swarm, with the viewer's operator,
//! on the request ([`ViewerApi`]), where [`Pages`] finds them. A viewer who has not signed in goes to the login form, or gets
//! `401` on the live feed; any other refusal gets `403` with the gate's
//! reason, since there is nothing to sign in to. What a session holds is
//! the gate's own type: only this file sees it, so the pages and forms are
//! written once for any gate.
//!
//! [`Forms`] is the rest, which needs no viewer: sign-in, sign-out and form
//! tokens, over the page's own [`Sessions`] and the gate's sign-in check.
//!
//! [`Pages`]: super::Pages

use super::gate::{Admit, Gate, SignIn};
#[cfg(feature = "multi_org")]
use super::sessions::Session;
use super::sessions::{Held, Sessions};
use super::sign_in::{EVENTS_PATH, LOGIN_PATH, clear_cookie, session_cookie};
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use futures::future::BoxFuture;
use kkt_api_agent::Operator;
use kkt_api_operator::OperatorApi;
use kkt_log::Log;
use std::sync::Arc;
use std::time::Duration;

/// The gate, the sessions (which hold `S`) and the application, in any
/// swarm.
pub(crate) struct Viewing<S> {
    pub gate: Arc<dyn Gate<SignedIn = S>>,
    pub sessions: Arc<Sessions<S>>,
    pub api: Arc<dyn OperatorApi>,
    pub log: Arc<dyn Log>,
}

/// The application in the swarm of this request's admitted viewer, and
/// the operator the viewer acts as, put on the request by [`admit`].
#[derive(Clone)]
pub(crate) struct ViewerApi {
    pub api: Arc<dyn OperatorApi>,
    pub operator: Operator,
}

/// Lets a request through only once the gate admits its viewer, with the
/// application in that viewer's swarm on the request. A viewer who must sign in is sent to the
/// login form, or gets `401` on the live feed. A viewer refused otherwise
/// gets `403` and the reason: one the gate refused though they were let
/// in, or any refusal where there is no sign-in.
pub(crate) async fn admit<S: Held>(
    State(viewing): State<Arc<Viewing<S>>>,
    mut request: Request,
    next: Next,
) -> Response {
    let headers = request.headers().clone();
    let session_id = session_cookie(&headers);
    let session = viewing.sessions.session(session_id.as_deref());
    match viewing.gate.admits(session).await {
        Admit::Yes(viewer) => {
            let api = viewing.api.in_swarm_operator(viewer.swarm);
            request.extensions_mut().insert(ViewerApi {
                api,
                operator: viewer.operator,
            });
            next.run(request).await
        }
        Admit::No(reason) if !viewing.sessions.sign_in_required() => {
            (StatusCode::FORBIDDEN, reason).into_response()
        }
        Admit::No(reason) if request.uri().path() == EVENTS_PATH => {
            (StatusCode::UNAUTHORIZED, reason).into_response()
        }
        Admit::No(_) => Redirect::to(LOGIN_PATH).into_response(),
        Admit::SignInAgain(reason) if !viewing.sessions.sign_in_required() => {
            (StatusCode::FORBIDDEN, reason).into_response()
        }
        Admit::SignInAgain(reason)
            if request.uri().path() == EVENTS_PATH || *request.method() == Method::HEAD =>
        {
            (StatusCode::UNAUTHORIZED, reason).into_response()
        }
        Admit::SignInAgain(reason) => {
            if let Some(id) = session_id.as_deref() {
                viewing.sessions.end(id);
            }
            let cleared = clear_cookie(&headers);
            let mut response =
                crate::sign_in_again_page(viewing.log.as_ref(), reason, LOGIN_PATH.to_string());
            crate::append_header(
                &mut response,
                viewing.log.as_ref(),
                header::SET_COOKIE,
                &cleared,
            );
            response
        }
        Admit::Refused(reason) => (StatusCode::FORBIDDEN, reason).into_response(),
    }
}

/// What the pages, the forms and signing in and out need, with no viewer:
/// the gate's sign-in check over the page's sessions.
pub(crate) trait Forms: Send + Sync {
    /// The name of the cookie that carries a session ID for this page.
    fn session_cookie_name(&self) -> &str;

    /// A watch that finishes when the session with this ID ends, for
    /// its open live feed, which closes at once rather than at its
    /// next notice. `None` on an open page, or when the request
    /// carried no session, so that feed runs on.
    fn session_end(&self, session_id: Option<&str>) -> Option<crate::SessionEnd>;

    /// Whether this page's session cookie is marked `Secure` by
    /// configuration. Only sign-in by redirect reads it (from its
    /// listener's configured address); the key page works its own out
    /// from each request, as it always has.
    #[cfg(feature = "multi_org")]
    fn cookie_secure(&self) -> bool;

    /// Whether the session with this ID is live, whatever the gate
    /// would say of it now. Signing out ends a live session even when
    /// the gate no longer admits its holder.
    #[cfg(feature = "multi_org")]
    fn session_live(&self, session_id: Option<&str>) -> bool;

    /// Whether the viewer with this session (if any) was let in: admitted,
    /// asked to sign in again ([`Admit::SignInAgain`]), or refused for who
    /// they are ([`Admit::Refused`]). Either way their session is live, and
    /// signing out ends it.
    fn let_in<'a>(&'a self, session_id: Option<&'a str>) -> BoxFuture<'a, bool>;

    /// Checks the key a viewer typed and, if the gate lets them in, starts
    /// a session: its ID and how long it lasts, or the gate's reason.
    fn sign_in(&self, key: &str) -> Result<(String, Duration), crate::SignInRefused>;

    /// Ends a session.
    fn sign_out(&self, session_id: &str);

    /// The token the page puts in its forms for the viewer with this
    /// session (if any). `None` when the viewer has no live session and
    /// needs one.
    fn form_token(&self, session_id: Option<&str>) -> Option<String>;

    /// Whether `presented` is that viewer's form token. A change is made
    /// only when it is: another site can send a form here, but cannot read a
    /// page to learn the token.
    fn form_token_matches(&self, session_id: Option<&str>, presented: &str) -> bool;
}

/// A gate's [`Forms`], over the page's sessions.
pub(crate) struct GateForms<S> {
    pub gate: Arc<dyn Gate<SignedIn = S>>,
    pub sessions: Arc<Sessions<S>>,
    /// The name of the cookie that carries a session ID.
    pub session_cookie: String,
    /// Whether the session cookie is marked `Secure` by configuration.
    #[cfg(feature = "multi_org")]
    pub cookie_secure: bool,
}

impl<S: Held> Forms for GateForms<S> {
    fn session_cookie_name(&self) -> &str {
        &self.session_cookie
    }

    fn session_end(&self, session_id: Option<&str>) -> Option<crate::SessionEnd> {
        if !self.sessions.sign_in_required() {
            return None;
        }
        session_id.map(|id| self.sessions.session_end(id))
    }

    #[cfg(feature = "multi_org")]
    fn cookie_secure(&self) -> bool {
        self.cookie_secure
    }

    #[cfg(feature = "multi_org")]
    fn session_live(&self, session_id: Option<&str>) -> bool {
        matches!(self.sessions.session(session_id), Session::Live(_))
    }

    fn let_in<'a>(&'a self, session_id: Option<&'a str>) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            let session = self.sessions.session(session_id);
            matches!(
                self.gate.admits(session).await,
                Admit::Yes(_) | Admit::SignInAgain(_) | Admit::Refused(_)
            )
        })
    }

    fn sign_in(&self, key: &str) -> Result<(String, Duration), crate::SignInRefused> {
        match self.gate.sign_in(key) {
            SignIn::Admitted(holder) => Ok((self.sessions.start(holder), self.sessions.lifetime())),
            SignIn::Refused(reason) => Err(reason),
        }
    }

    fn sign_out(&self, session_id: &str) {
        self.sessions.end(session_id)
    }

    fn form_token(&self, session_id: Option<&str>) -> Option<String> {
        self.sessions.form_token(session_id)
    }

    fn form_token_matches(&self, session_id: Option<&str>, presented: &str) -> bool {
        self.sessions.form_token_matches(session_id, presented)
    }
}
