//! Assembly of the web page for a product with redirect sign-in.

use crate::{Parts, web};
use axum::Router;
use std::sync::Arc;

fn redirect_page<S: web::Held>(
    parts: &Parts,
    gate: Arc<dyn web::RedirectGate<SignedIn = S>>,
    sessions: Arc<web::Sessions<S>>,
    sign_in: web::RedirectSignIn,
) -> Result<Router, web::OpenAccess> {
    web::router_with_redirect(
        parts.rules.clone(),
        parts.hosts.clone(),
        gate,
        sessions,
        parts.log.clone(),
        parts.settings.web,
        sign_in,
    )
}

#[cfg(test)]
mod tests;
