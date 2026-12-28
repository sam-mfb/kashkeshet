//! Signing in to the web page when a web key is set: the login form,
//! the session cookie and logout. The check in front of every page is
//! `viewing::admit`. The decisions are made by the gate (`Forms`); this
//! file only reads and writes HTTP.

use super::change::{Change, NoFields};
use super::page;
use super::viewing::Forms;
use askama::Template;
use axum::Form;
use axum::extract::State;
use axum::http::header::{COOKIE, HOST, LOCATION, ORIGIN, SET_COOKIE};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use kkt_hosts as hosts;
use kkt_log::Log;
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;

/// Where the login form lives.
pub(crate) const LOGIN_PATH: &str = "/login";
/// The live-update stream, which gets `401` rather than a redirect.
pub(crate) const EVENTS_PATH: &str = "/events";
/// The cookie that carries a web session ID.
pub(crate) const WEB_SESSION_COOKIE: &str = "kkt_session";

#[derive(Template)]
#[template(path = "login.html")]
struct LoginPage {
    error: Option<String>,
    sign_out: bool,
    /// Signing in needs no form token: there is no session yet to tie one
    /// to. The same-origin check and the key itself guard it.
    form_token: String,
}

#[derive(Deserialize)]
pub struct LoginForm {
    key: String,
}

pub async fn login_form(State(log): State<Arc<dyn Log>>) -> Response {
    page(
        log.as_ref(),
        LoginPage {
            error: None,
            sign_out: false,
            form_token: String::new(),
        },
    )
}

/// Checks the key from the form. On success, sets the session cookie and
/// goes to the front page.
pub async fn login(
    State(log): State<Arc<dyn Log>>,
    State(gate): State<Arc<dyn Forms>>,
    headers: HeaderMap,
    Form(form): Form<LoginForm>,
) -> Response {
    if !same_origin(&headers) {
        return cross_site();
    }
    match gate.sign_in(&form.key) {
        Ok((session_id, lifetime)) => (
            StatusCode::SEE_OTHER,
            [
                (LOCATION, "/".to_string()),
                (SET_COOKIE, cookie(&session_id, lifetime, secure(&headers))),
            ],
        )
            .into_response(),
        Err(reason) => (
            StatusCode::UNAUTHORIZED,
            page(
                log.as_ref(),
                LoginPage {
                    error: Some(reason.to_string()),
                    sign_out: false,
                    form_token: String::new(),
                },
            ),
        )
            .into_response(),
    }
}

/// Ends the session, clears the cookie, and goes to the login form. Ending
/// a live session is a change, so it needs the form token; a session that
/// has already ended only has its cookie cleared.
pub async fn logout(
    State(gate): State<Arc<dyn Forms>>,
    headers: HeaderMap,
    change: Result<Change<NoFields>, Response>,
) -> Response {
    if !same_origin(&headers) {
        return cross_site();
    }
    let session = session_cookie_named(&headers, gate.session_cookie_name());
    if gate.let_in(session.as_deref()).await {
        if let Err(refusal) = change {
            return refusal;
        }
        if let Some(id) = &session {
            gate.sign_out(id);
        }
    }
    (
        StatusCode::SEE_OTHER,
        [
            (LOCATION, LOGIN_PATH.to_string()),
            (SET_COOKIE, clear_cookie(&headers)),
        ],
    )
        .into_response()
}

/// Clears the session cookie, marked `Secure` as [`secure`] decides for
/// this request.
pub(crate) fn clear_cookie(headers: &HeaderMap) -> String {
    cookie("", Duration::ZERO, secure(headers))
}

fn cross_site() -> Response {
    (
        StatusCode::FORBIDDEN,
        "refused: the form was sent from another site",
    )
        .into_response()
}

/// The session cookie, lasting `lifetime`, marked `Secure` if `secure`.
fn cookie(session_id: &str, lifetime: Duration, secure: bool) -> String {
    cookie_with_name(WEB_SESSION_COOKIE, session_id, lifetime, secure)
}

/// A session cookie named `name`, lasting `lifetime`, marked `Secure`
/// if `secure`.
pub(crate) fn cookie_with_name(
    name: &str,
    session_id: &str,
    lifetime: Duration,
    secure: bool,
) -> String {
    let secure = if secure { " Secure;" } else { "" };
    format!(
        "{name}={session_id}; Path=/; HttpOnly; SameSite=Strict;{secure} Max-Age={}",
        lifetime.as_secs()
    )
}

/// Whether the cookie for this request is marked `Secure`. It is, unless the
/// request was sent to a loopback name: some browsers (Safari) drop `Secure`
/// cookies on `http://localhost`, and loopback traffic never leaves the
/// machine. Other names, such as a tailnet name behind `tailscale serve`'s
/// HTTPS, keep it. A request without a `Host` header keeps it too.
pub(crate) fn secure(headers: &HeaderMap) -> bool {
    !headers
        .get(HOST)
        .and_then(|h| h.to_str().ok())
        .is_some_and(hosts::is_loopback)
}

/// The session ID from the request's cookies, if it sent one.
pub(super) fn session_cookie(headers: &HeaderMap) -> Option<String> {
    session_cookie_named(headers, WEB_SESSION_COOKIE)
}

/// The value of the cookie named `name` in the request, if it sent one.
pub(crate) fn session_cookie_named(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(cookie_name, _)| *cookie_name == name)
        .map(|(_, value)| value.to_string())
}

/// Whether a form post came from this site. A browser sends `Origin` with
/// every form post; it must name the host the request was sent to. A
/// request without `Origin` is not from a browser form and is let through.
pub(super) fn same_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(ORIGIN) else {
        return true;
    };
    let host = headers.get(HOST).and_then(|h| h.to_str().ok());
    let origin_host = origin.to_str().ok().and_then(|o| {
        o.strip_prefix("http://")
            .or_else(|| o.strip_prefix("https://"))
    });
    match (origin_host, host) {
        (Some(o), Some(h)) => o.eq_ignore_ascii_case(h),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(axum::http::HeaderName, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(name.clone(), HeaderValue::from_static(value));
        }
        map
    }

    #[test]
    fn the_session_cookie_is_found_among_others() {
        let h = headers(&[(COOKIE, "a=1; kkt_session=abc ; b=2")]);
        assert_eq!(session_cookie(&h).as_deref(), Some("abc"));
        let h = headers(&[(COOKIE, "a=1"), (COOKIE, "kkt_session=xyz")]);
        assert_eq!(session_cookie(&h).as_deref(), Some("xyz"));
        let h = headers(&[(COOKIE, "kkt_sessionx=1; xkkt_session=2")]);
        assert_eq!(session_cookie(&h), None);
        assert_eq!(session_cookie(&HeaderMap::new()), None);
    }

    #[test]
    fn form_posts_must_come_from_this_host() {
        assert!(same_origin(&HeaderMap::new()));
        assert!(same_origin(&headers(&[
            (ORIGIN, "http://localhost:7420"),
            (HOST, "localhost:7420"),
        ])));
        assert!(same_origin(&headers(&[
            (ORIGIN, "https://Mac.tail1234.ts.net"),
            (HOST, "mac.tail1234.ts.net"),
        ])));
        for (origin, host) in [
            ("http://evil.example", "localhost:7420"),
            ("http://localhost:7421", "localhost:7420"),
            ("null", "localhost:7420"),
        ] {
            assert!(
                !same_origin(&headers(&[(ORIGIN, origin), (HOST, host)])),
                "{origin}"
            );
        }
        assert!(!same_origin(&headers(&[(ORIGIN, "http://localhost:7420")])));
    }

    #[test]
    fn the_cookie_is_locked_down() {
        assert_eq!(
            cookie("abc", Duration::from_secs(60), true),
            "kkt_session=abc; Path=/; HttpOnly; SameSite=Strict; Secure; Max-Age=60"
        );
        assert_eq!(
            cookie("abc", Duration::from_secs(60), false),
            "kkt_session=abc; Path=/; HttpOnly; SameSite=Strict; Max-Age=60"
        );
    }

    #[test]
    fn only_loopback_hosts_drop_secure() {
        assert!(!secure(&headers(&[(HOST, "localhost:7420")])));
        assert!(!secure(&headers(&[(HOST, "127.0.0.1:7420")])));
        assert!(secure(&headers(&[(HOST, "mac.tail1234.ts.net")])));
        assert!(secure(&headers(&[(HOST, "host.docker.internal:7420")])));
        assert!(secure(&HeaderMap::new()));
    }
}
