//! Assembly of the shared endpoints and redirect page for a product.

use crate::{App, AppConfig, Parts, admitted_endpoint, mcp, mount, web};
use axum::http::HeaderValue;
use kkt_mcp::mcp_transport::Transport;
use kkt_provenance::Build;
use kkt_shutdown::Shutdown;
use std::sync::Arc;

/// The page's sign-in and the tools and metadata for a product's MCP endpoints.
pub struct Product<S: web::Held> {
    pub gate: Arc<dyn web::RedirectGate<SignedIn = S>>,
    pub sessions: Arc<web::Sessions<S>>,
    pub sign_in: web::RedirectSignIn,
    pub agent_tools: Vec<mcp::ProductTool>,
    pub admin_tools: Vec<mcp::ProductTool>,
    /// The description of the required swarm parameter on swarm admin tools.
    pub swarm_parameter: String,
    /// Protected resource metadata URL to name in challenges at `/mcp`.
    pub agent_resource_metadata: String,
    /// Protected resource metadata URL to name in challenges at `/mcp-admin`.
    pub admin_resource_metadata: String,
}

/// Why the product's shared server could not be assembled.
#[derive(Debug, thiserror::Error)]
pub enum ProductRefused {
    #[error(transparent)]
    Tool(#[from] mcp::ToolRefused),
    #[error(transparent)]
    Page(#[from] web::RedirectRefused),
}

/// Mounts the redirect page and the product MCP endpoints.
///
/// The redirect page uses `product.gate` and ignores `config.web_admission`.
/// The agent endpoint appends any nonblank `config.instructions` to the
/// shared product instructions. `config.admin_admission` controls whether
/// `/mcp-admin` is mounted.
///
/// With [`Admission::Open`](kkt_admission::Admission::Open), the product's
/// [`Identify`](kkt_identity::Identify) is the only credential check on
/// `/mcp` and must refuse callers without a credential.
/// The product must supply valid protected resource metadata URLs. The
/// builder uses them in the challenges without validating them.
pub fn build_product<S: web::Held>(
    parts: Parts,
    config: AppConfig,
    product: Product<S>,
    shutdown: Shutdown,
) -> Result<App, ProductRefused> {
    let page = web::router_with_redirect(
        parts.rules.clone(),
        parts.hosts.clone(),
        product.gate,
        product.sessions,
        parts.log.clone(),
        parts.settings.web,
        product.sign_in,
    )?;
    let transport = Transport::new(
        parts.settings.allowed_origins,
        &parts.hosts,
        parts.settings.mcp,
        &shutdown,
    );
    let agent = mcp::endpoint_for_product(
        parts.rules.clone(),
        parts.identify.clone(),
        parts.log.clone(),
        parts.fmt.clone(),
        config.instructions.unwrap_or_default().into(),
        Build::CURRENT.version,
        &transport,
        product.agent_resource_metadata.as_str().into(),
        product.agent_tools,
    )?;
    let agent = admitted_endpoint(
        agent,
        config.admission,
        challenge(&product.agent_resource_metadata),
    );
    let admin = if let Some(admission) = config.admin_admission {
        let admin = mcp::admin_endpoint_for_product(
            parts.rules,
            parts.identify,
            parts.log,
            parts.fmt,
            Build::CURRENT.version,
            &transport,
            product.admin_resource_metadata.as_str().into(),
            product.swarm_parameter.into(),
            product.admin_tools,
        )?;
        Some(admitted_endpoint(
            admin,
            admission.into_admission(),
            challenge(&product.admin_resource_metadata),
        ))
    } else {
        None
    };
    Ok(App {
        router: mount(page, agent, admin),
    })
}

fn challenge(resource_metadata: &str) -> HeaderValue {
    HeaderValue::try_from(mcp::bearer_challenge(resource_metadata))
        .expect("the challenge formatter encodes invalid header characters")
}

#[cfg(test)]
mod tests;
