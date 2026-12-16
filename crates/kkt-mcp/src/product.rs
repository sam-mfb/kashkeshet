//! The two endpoints as a product built on the shared crates serves them:
//! kkt's tools with the product's own after them, for callers who come with
//! a credential of their own and may act in several swarms.
//!
//! Each endpoint has one question that decides whether a credential is good
//! there ([`Decides`]): `Identify::org` on `/mcp` and `Identify::operator`
//! on `/mcp-admin`. It is asked for every HTTP request before anything of
//! the request is read. A bare `unauthenticated` is answered with HTTP 401
//! and a challenge ([`bearer_challenge`]), so that a client signs in again,
//! and nothing else is. Any other refusal as `unauthenticated` is settled by
//! asking that question again.
//!
//! Each tool call starts from one authority, what `Identify` says of the
//! caller. It is asked again once the result is made, and the result is sent
//! only if the answer still holds; otherwise the refusal is sent in its
//! place. Every answer is one JSON body, so no status goes out before that
//! last check.
//!
//! `agents` is `/mcp` and `admin` is `/mcp-admin`.

mod admin;
mod agents;
mod held;
#[cfg(test)]
mod orgs_tests;
#[cfg(test)]
mod tests;

pub use admin::admin_endpoint_for_product;
pub use agents::endpoint_for_product;

use crate::format_choice::{FormatChoice, chosen};
use crate::principal;
use crate::result_format::{Format, Formatter};
use axum::Router;
use axum::extract::{Request, State};
use axum::http::header::WWW_AUTHENTICATE;
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use kkt_admission::Principal;
use kkt_api_agent::{Agent, Answer, Code, Operator, Permission, RuleError, Scope, SwarmId};
use kkt_identity::{CredentialId, Identified, Identify};
use kkt_log::{Field, Level, Log};
use rmcp::model::{JsonObject, Tool};
use rmcp::{RoleServer, service::RequestContext};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// A tool a product adds to an endpoint.
pub struct ProductTool {
    pub name: String,
    pub description: String,
    /// The JSON Schema properties of the tool's own parameters. The
    /// endpoint adds `format`, and `token` on `/mcp` or, for a tool that
    /// names a swarm, `swarm` on `/mcp-admin`.
    pub parameters: Map<String, Value>,
    /// Which of `parameters` a call must give, as the schema says. A call
    /// without one is refused before the handler runs; the rest are
    /// optional.
    pub required: Vec<String>,
    pub handler: Arc<dyn ToolHandler>,
    /// What an operator must hold to call the tool, and must still hold
    /// when the result is checked before it is sent. On `/mcp` it is not
    /// read: there the avatar itself is the capability.
    pub needs: Capability,
}

/// The operator capability a tool needs: the permission, the level the
/// operator's scope must cover, and whether a call names the swarm it acts
/// in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capability {
    pub permission: Permission,
    pub level: Scope,
    pub names_swarm: bool,
}

/// What a product's tool does.
pub trait ToolHandler: Send + Sync {
    fn call<'a>(&'a self, call: ToolCall<'a>) -> Answer<'a, ToolOutput>;
}

/// One call of a product's tool.
pub struct ToolCall<'a> {
    /// The tool's own arguments, without those the endpoint adds.
    pub arguments: Map<String, Value>,
    pub caller: ToolCaller<'a>,
    /// The credential the caller was admitted with, from
    /// `Identify::credential`.
    pub credential: Option<CredentialId>,
    /// The largest result the endpoint will send. The handler checks it
    /// before it commits a change or makes a value that can be given only
    /// once: a larger result is refused, whatever was done.
    pub limit: ResultLimit,
}

/// Who calls a product's tool, and in which swarm: the only one the tool
/// may act in.
pub enum ToolCaller<'a> {
    Avatar(&'a Identified<Agent>),
    Operator(&'a Identified<Operator>),
}

/// A product tool's result, in both formats.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOutput {
    pub text: String,
    pub json: Value,
    /// The swarms the result lists, if it lists any. Each is checked before
    /// the result is sent, all in one read. On `/mcp` the only one allowed
    /// is the avatar's own.
    pub swarms: Vec<SwarmId>,
}

impl ToolOutput {
    fn shown(&self, format: Format) -> String {
        match format {
            Format::Text => self.text.clone(),
            Format::Json => self.json.to_string(),
        }
    }
}

/// The largest result an endpoint sends, for one call.
#[derive(Clone, Copy, Debug)]
pub struct ResultLimit {
    max_bytes: usize,
    format: Format,
}

impl ResultLimit {
    /// Whether `output` fits, in the format the call asked for.
    pub fn fits(&self, output: &ToolOutput) -> bool {
        match self.format {
            Format::Text => output.text.len() <= self.max_bytes,
            Format::Json => output.json.to_string().len() <= self.max_bytes,
        }
    }
}

/// Why a product's tools were not taken.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ToolRefused {
    /// Two of them have one name, or one has the name of a tool of kkt's,
    /// offered here or not.
    #[error("tool {0} is named twice")]
    Duplicate(String),
    /// One declares a parameter the endpoint adds or keeps for itself.
    #[error("tool {tool} declares {parameter}, which kkt-mcp adds")]
    Reserved { tool: String, parameter: String },
    /// One requires a parameter it does not declare.
    #[error("tool {tool} requires {parameter}, which it does not declare")]
    Undeclared { tool: String, parameter: String },
}

/// The value of the `WWW-Authenticate` header that asks a caller to sign
/// in, naming the endpoint's resource metadata by its URL. A character that
/// may not stand in a quoted URL is percent-encoded.
pub fn bearer_challenge(resource_metadata: &str) -> String {
    let url: String = resource_metadata
        .bytes()
        .map(|byte| match byte {
            b'"' | b'\\' => format!("%{byte:02X}"),
            0x21..=0x7e => char::from(byte).to_string(),
            _ => format!("%{byte:02X}"),
        })
        .collect();
    format!("Bearer resource_metadata=\"{url}\"")
}

/// A product's tools by name, each checked, and the tools as they are
/// listed.
struct ProductTools {
    by_name: HashMap<String, ProductTool>,
    listed: Vec<Tool>,
}

impl ProductTools {
    /// `tools`, unless one has a name in `taken` or another's name, or
    /// declares a parameter in `reserved`, or requires one it does not
    /// declare. `schema` is the input schema a
    /// tool starts from, with the endpoint's own parameters in it.
    fn new(
        tools: Vec<ProductTool>,
        taken: &HashSet<String>,
        reserved: &[&str],
        schema: impl Fn(&ProductTool) -> JsonObject,
    ) -> Result<ProductTools, ToolRefused> {
        let mut by_name = HashMap::new();
        let mut listed = Vec::new();
        for tool in tools {
            if taken.contains(&tool.name) || by_name.contains_key(&tool.name) {
                return Err(ToolRefused::Duplicate(tool.name));
            }
            if let Some(parameter) = reserved.iter().find(|p| tool.parameters.contains_key(**p)) {
                return Err(ToolRefused::Reserved {
                    tool: tool.name,
                    parameter: (*parameter).to_string(),
                });
            }
            let undeclared = |p: &&String| !tool.parameters.contains_key(*p);
            if let Some(parameter) = tool.required.iter().find(undeclared) {
                return Err(ToolRefused::Undeclared {
                    parameter: parameter.clone(),
                    tool: tool.name,
                });
            }
            let mut schema = schema(&tool);
            for (name, property) in &tool.parameters {
                set_property(&mut schema, name, property.clone());
            }
            for name in &tool.required {
                set_required(&mut schema, name);
            }
            listed.push(Tool::new(
                tool.name.clone(),
                tool.description.clone(),
                Arc::new(schema),
            ));
            by_name.insert(tool.name.clone(), tool);
        }
        Ok(ProductTools { by_name, listed })
    }
}

/// Adds the property `name` to a tool's input schema.
fn set_property(schema: &mut JsonObject, name: &str, property: Value) {
    let properties = schema
        .entry("properties")
        .or_insert_with(|| Value::Object(Map::new()));
    if let Value::Object(properties) = properties {
        properties.insert(name.to_string(), property);
    }
}

/// Lists the property `name` as one a call must give, once.
fn set_required(schema: &mut JsonObject, name: &str) {
    let required = schema
        .entry("required")
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Value::Array(required) = required
        && !required.iter().any(|listed| listed == name)
    {
        required.push(name.into());
    }
}

/// Runs `tool` for `caller`, refusing a call without a parameter it
/// requires, and a result too large to send.
async fn run(
    tool: &ProductTool,
    arguments: Map<String, Value>,
    caller: ToolCaller<'_>,
    credential: Option<CredentialId>,
    fmt: &Formatter,
    format: Format,
) -> kkt_api_agent::Result<ToolOutput> {
    if let Some(missing) = tool.required.iter().find(|p| !arguments.contains_key(*p)) {
        return Err(RuleError::invalid(format!("`{missing}` is required")));
    }
    let limit = ResultLimit {
        max_bytes: fmt.max_bytes(),
        format,
    };
    let call = ToolCall {
        arguments,
        caller,
        credential,
        limit,
    };
    let output = tool.handler.call(call).await?;
    if limit.fits(&output) {
        Ok(output)
    } else {
        Err(RuleError::new(
            Code::Internal,
            format!(
                "the result of {} is larger than this server sends",
                tool.name
            ),
        ))
    }
}

/// The format a call asks for, taken out of `arguments`.
fn take_format(arguments: &mut Map<String, Value>) -> kkt_api_agent::Result<Format> {
    let asked = arguments.remove("format").unwrap_or(Value::Null);
    Option::<FormatChoice>::deserialize(asked)
        .map(chosen)
        .map_err(|_| RuleError::invalid("`format` is `text` or `json`"))
}

/// The format to refuse a call in, before its arguments are read: the one
/// it asks for, or text.
fn refusal_format(arguments: &Map<String, Value>) -> Format {
    take_format(&mut arguments.clone()).unwrap_or(Format::Text)
}

/// Refuses a caller whose credential now names someone else.
fn someone_else() -> RuleError {
    RuleError::new(
        Code::Unauthenticated,
        "this credential no longer acts for the caller that asked",
    )
}

/// The mark a request carries through an endpoint, set when its credential
/// was found to be no good after the request was let in.
#[derive(Clone, Default)]
struct CredentialRefused(Arc<AtomicBool>);

/// Who sent a request, as admission let them in, and the request's mark.
struct Caller {
    principal: Principal,
    refused: CredentialRefused,
}

impl Caller {
    fn of(context: &RequestContext<RoleServer>, log: &dyn Log) -> kkt_api_agent::Result<Caller> {
        let refused = context
            .extensions
            .get::<axum::http::request::Parts>()
            .and_then(|parts| parts.extensions.get::<CredentialRefused>())
            .cloned()
            .unwrap_or_default();
        Ok(Caller {
            principal: principal(context, log)?,
            refused,
        })
    }
}

/// The question that decides whether a credential is good at an endpoint.
#[derive(Clone, Copy)]
enum Decides {
    /// `Identify::org`, at `/mcp`.
    Org,
    /// `Identify::operator`, at `/mcp-admin`.
    Operator,
}

/// What an endpoint finds out of a credential by its one question.
struct CredentialCheck {
    identify: Arc<dyn Identify>,
    log: Arc<dyn Log>,
    decides: Decides,
}

impl CredentialCheck {
    /// Asks the question. A failure to answer it is logged.
    async fn ask(&self, principal: &Principal) -> kkt_api_agent::Result<()> {
        let answer = match self.decides {
            Decides::Org => self.identify.org(principal).await.map(drop),
            Decides::Operator => self.identify.operator(principal).await.map(drop),
        };
        answer.inspect_err(|e| {
            if e.code == Code::Internal {
                self.log.record(
                    Level::Error,
                    module_path!(),
                    format_args!("could not check a caller's credential"),
                    &[Field::display("error", e)],
                );
            }
        })
    }

    /// Whether `e`, the answer to the question, refuses the credential
    /// itself. A live user who lacks a permission is refused with the same
    /// code, and with the reason.
    fn refuses_credential(e: &RuleError) -> bool {
        e.code == Code::Unauthenticated && e.refusal.is_none()
    }

    /// `answer`, which `Identify` gave of `caller`. If it is a refusal as
    /// `unauthenticated`, the question decides whether the credential is to
    /// blame, and the request is marked if so.
    async fn settled<T>(
        &self,
        caller: &Caller,
        answer: kkt_api_agent::Result<T>,
    ) -> kkt_api_agent::Result<T> {
        if matches!(&answer, Err(e) if e.code == Code::Unauthenticated)
            && let Err(e) = self.ask(&caller.principal).await
        {
            CredentialCheck::note(caller, &e);
        }
        answer
    }

    /// Marks the request if `e`, the answer to the question, refuses the
    /// credential.
    fn note(caller: &Caller, e: &RuleError) {
        if CredentialCheck::refuses_credential(e) {
            caller.refused.0.store(true, Ordering::Release);
        }
    }

    /// Asks again before a reply that is not a tool's result is sent: it is
    /// not, if the caller is refused.
    async fn before_reply(
        &self,
        context: &RequestContext<RoleServer>,
    ) -> Result<(), rmcp::ErrorData> {
        let caller = Caller::of(context, self.log.as_ref()).map_err(|e| protocol_error(&e))?;
        self.ask(&caller.principal).await.map_err(|e| {
            CredentialCheck::note(&caller, &e);
            protocol_error(&e)
        })
    }
}

const UNCHECKED: &str = "could not check who is calling";

/// `e`, from `Identify`, as the answer to a request that is not a tool call.
fn protocol_error(e: &RuleError) -> rmcp::ErrorData {
    if e.code == Code::Internal {
        rmcp::ErrorData::internal_error(UNCHECKED, None)
    } else {
        rmcp::ErrorData::invalid_request(e.message.clone(), None)
    }
}

/// `router`, which answers a request only once `check` has been asked of its
/// credential. A refused credential, then or later, is a 401 that names
/// `resource_metadata`.
fn challenging(router: Router, resource_metadata: &str, check: Arc<CredentialCheck>) -> Router {
    let challenge =
        HeaderValue::from_str(&bearer_challenge(resource_metadata)).unwrap_or_else(|e| {
            check.log.record(
                Level::Error,
                module_path!(),
                format_args!("the sign-in challenge cannot name the resource metadata"),
                &[Field::display("error", &e)],
            );
            HeaderValue::from_static("Bearer")
        });
    // Only the endpoint's own path: no other is asked about.
    router.route_layer(axum::middleware::from_fn_with_state(
        (check, challenge),
        answer,
    ))
}

async fn answer(
    State((check, challenge)): State<(Arc<CredentialCheck>, HeaderValue)>,
    mut request: Request,
    next: Next,
) -> Response {
    let unchecked = || (StatusCode::INTERNAL_SERVER_ERROR, UNCHECKED).into_response();
    let refuse = || {
        (
            StatusCode::UNAUTHORIZED,
            [(WWW_AUTHENTICATE, challenge.clone())],
            "this credential is not valid; sign in again",
        )
            .into_response()
    };
    let Some(principal) = request.extensions().get::<Principal>().cloned() else {
        check.log.record(
            Level::Error,
            module_path!(),
            format_args!("a request reached the endpoint without admission's principal"),
            &[],
        );
        return unchecked();
    };
    match check.ask(&principal).await {
        Err(e) if CredentialCheck::refuses_credential(&e) => return refuse(),
        Err(e) if e.code == Code::Internal => return unchecked(),
        // Any other refusal is for what the request asks to answer.
        Ok(()) | Err(_) => {}
    }
    let refused = CredentialRefused::default();
    request.extensions_mut().insert(refused.clone());
    let response = next.run(request).await;
    if refused.0.load(Ordering::Acquire) {
        refuse()
    } else {
        response
    }
}
