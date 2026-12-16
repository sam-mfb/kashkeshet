//! `/mcp-admin` for a product: the admin tools, each acting in the swarm its
//! call names, with the product's tools after them. Hiding avatars is left
//! out, since a product ends an avatar itself.

use super::held::Held;
use super::{
    Capability, CredentialRefused, ProductTool, ProductTools, ToolCaller, ToolRefused, challenging,
    protocol_error, refusal_format, run, set_property, someone_else, take_format,
};
use crate::mcp_admin::{self, AdminServer, MCP_ADMIN_PATH};
use crate::mcp_transport::Transport;
use crate::result_format::{Format, Formatter};
use crate::{principal, tool_text};
use axum::Router;
use kkt_admission::Principal;
use kkt_api_admin::AdminApi;
use kkt_api_agent::{Code, Operator, Permission, RuleError, Scope, SwarmId};
use kkt_identity::{Identified, Identify};
use kkt_log::Log;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, DiscoverResult, InitializeRequestParams,
    InitializeResult, JsonObject, ListToolsResult, PaginatedRequestParams, ServerConfig, Tool,
};
use rmcp::{RoleServer, ServerHandler, service::RequestContext};
use serde_json::{Map, Value, json};
use std::sync::Arc;

/// What admin agents are told of kkt's admin tools on a server with several
/// swarms.
const INSTRUCTIONS: &str = include_str!("../../admin-instructions-product.md");

/// As [`mcp_admin::endpoint`](crate::mcp_admin::endpoint), for a product:
/// kkt's admin tools, then `tools`. Every tool that acts in a swarm takes a
/// required `swarm`, described by `swarm_parameter`. A refused credential is
/// answered with a challenge naming `admin_resource_metadata`, a URL.
#[expect(
    clippy::too_many_arguments,
    reason = "each is a part the endpoint is put together from, as `endpoint` takes them"
)]
pub fn admin_endpoint_for_product(
    rules: Arc<dyn AdminApi>,
    identify: Arc<dyn Identify>,
    log: Arc<dyn Log>,
    fmt: Formatter,
    server_version: &'static str,
    transport: &Transport,
    admin_resource_metadata: Arc<str>,
    swarm_parameter: Arc<str>,
    tools: Vec<ProductTool>,
) -> Result<Router, ToolRefused> {
    let server = AdminForProduct::new(
        rules,
        identify,
        log.clone(),
        fmt,
        server_version,
        &swarm_parameter,
        tools,
    )?;
    let router = transport.serve_json(MCP_ADMIN_PATH, server);
    Ok(challenging(router, &admin_resource_metadata, log.as_ref()))
}

/// What kkt's admin tool `name` needs, at the level its rule asks for; or
/// `None` for a tool a product does not offer.
fn needs(name: &str) -> Option<Capability> {
    let (permission, level, names_swarm) = match name {
        "list_channels" | "get_channel" | "list_members" | "get_note" | "read" | "get_message"
        | "activity" | "new_messages" | "list_agents" | "get_agent" | "list_memories"
        | "recall" | "list_stale_agents" => (Permission::Read, Scope::Swarm, true),
        "create_channel" | "set_purpose" | "set_open" | "add_member" | "remove_member"
        | "set_owner" | "clear_owner" | "hide_channel" => (Permission::Change, Scope::Swarm, true),
        "list_lanes" | "get_lane" => (Permission::Read, Scope::Org, true),
        "set_lane" | "retire_lane" => (Permission::Change, Scope::Org, true),
        // Every avatar is given it, so reading it takes no reach.
        "get_server_announcement" => (Permission::Read, Scope::Swarm, false),
        "set_server_announcement" => (Permission::Change, Scope::Server, false),
        _ => return None,
    };
    Some(Capability {
        permission,
        level,
        names_swarm,
    })
}

/// Adds the required `swarm`, described by `text`, to a tool's schema.
fn name_swarm(schema: &mut JsonObject, text: &str) {
    set_property(
        schema,
        "swarm",
        json!({ "type": "string", "description": text }),
    );
    let required = schema.entry("required").or_insert_with(|| json!([]));
    if let Value::Array(required) = required {
        required.insert(0, "swarm".into());
    }
}

#[derive(Clone)]
struct AdminForProduct {
    identify: Arc<dyn Identify>,
    log: Arc<dyn Log>,
    fmt: Formatter,
    /// kkt's server, for everything but its tools, which are in `kkt`.
    server: AdminServer,
    kkt: Arc<ToolRouter<AdminServer>>,
    product: Arc<ProductTools>,
    listed: Arc<Vec<Tool>>,
}

impl AdminForProduct {
    fn new(
        rules: Arc<dyn AdminApi>,
        identify: Arc<dyn Identify>,
        log: Arc<dyn Log>,
        fmt: Formatter,
        server_version: &'static str,
        swarm_parameter: &str,
        product: Vec<ProductTool>,
    ) -> Result<AdminForProduct, ToolRefused> {
        let mut kkt = mcp_admin::tools_with(tool_text::ADMIN_PRODUCT, &rules.limits());
        let taken = kkt.map.keys().map(ToString::to_string).collect();
        // `get_server_announcement` takes a format, and nothing else.
        let schema = kkt
            .get("get_server_announcement")
            .map(|tool| tool.input_schema.as_ref().clone())
            .unwrap_or_default();
        let product = ProductTools::new(product, &taken, &["token", "format", "swarm"], |tool| {
            let mut schema = schema.clone();
            if tool.needs.names_swarm {
                name_swarm(&mut schema, swarm_parameter);
            }
            schema
        })?;
        kkt.map.retain(|name, _| needs(name).is_some());
        for (name, route) in &mut kkt.map {
            if needs(name).is_some_and(|needs| needs.names_swarm) {
                name_swarm(Arc::make_mut(&mut route.attr.input_schema), swarm_parameter);
            }
        }
        let mut listed = kkt.list_all();
        listed.extend(product.listed.iter().cloned());
        let server = AdminServer::for_product(
            rules,
            identify.clone(),
            log.clone(),
            fmt.clone(),
            server_version,
            INSTRUCTIONS,
        );
        Ok(AdminForProduct {
            identify,
            log,
            fmt,
            server,
            kkt: Arc::new(kkt),
            product: Arc::new(product),
            listed: Arc::new(listed),
        })
    }

    /// The operator the caller is now: in `swarm`, for a call that names
    /// one.
    async fn authority(
        &self,
        swarm: Option<&SwarmId>,
        principal: &Principal,
    ) -> kkt_api_agent::Result<Identified<Operator>> {
        match swarm {
            Some(swarm) => self.identify.operator_in(principal, swarm.clone()).await,
            None => self.identify.operator(principal).await,
        }
    }

    /// Refuses unless `then`, the operator a call was made as, may still be
    /// given its result: the same question has an answer for the same user,
    /// in the same swarm if the call named one, with what the tool `needs`;
    /// and so has each of `swarms`, the swarms the result lists, all in one
    /// read. `refused` is marked if the credential itself is refused, and not
    /// if it is good, only not for this result any more.
    async fn check_still(
        &self,
        then: &Identified<Operator>,
        swarm: Option<&SwarmId>,
        swarms: &[SwarmId],
        needs: Capability,
        principal: &Principal,
        refused: &CredentialRefused,
    ) -> kkt_api_agent::Result<()> {
        let no_swarm = || RuleError::new(Code::NotFound, "no such swarm");
        let holds = |now: &Identified<Operator>| {
            if now.actor.user() != then.actor.user() {
                return Err(someone_else());
            }
            now.actor.may_at(needs.permission, needs.level)
        };
        let noted = |e: RuleError| {
            refused.note(&e);
            e
        };
        let now = self.authority(swarm, principal).await.map_err(noted)?;
        if swarm.is_some() && now.swarm != then.swarm {
            return Err(no_swarm());
        }
        holds(&now)?;
        if swarms.is_empty() {
            return Ok(());
        }
        let listed = self
            .identify
            .operators_in(principal, swarms)
            .await
            .map_err(noted)?;
        if !listed.iter().map(|now| &now.swarm).eq(swarms) {
            return Err(no_swarm());
        }
        listed.iter().try_for_each(holds)
    }

    /// Makes the call as `me`, and gives the swarms its result lists.
    async fn call(
        &self,
        mut request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
        principal: &Principal,
        me: &Identified<Operator>,
    ) -> (Result<CallToolResponse, rmcp::ErrorData>, Vec<SwarmId>) {
        let Some(tool) = self.product.by_name.get(request.name.as_ref()) else {
            if let Some(arguments) = &mut request.arguments {
                arguments.remove("swarm");
            }
            let server = self.server.identified_by(Arc::new(Held {
                operator: Some(me.clone()),
                ..Held::default()
            }));
            let context = ToolCallContext::new(&server, request, context);
            return (self.kkt.call(context).await, Vec::new());
        };
        let mut arguments = request.arguments.unwrap_or_default();
        arguments.remove("swarm");
        let mut format = Format::Text;
        let mut swarms = Vec::new();
        let out = async {
            format = take_format(&mut arguments)?;
            me.actor.may_at(tool.needs.permission, tool.needs.level)?;
            let credential = self.identify.credential(principal).await?;
            let caller = ToolCaller::Operator(me);
            let output = run(tool, arguments, caller, credential, &self.fmt, format).await?;
            let shown = output.shown(format);
            swarms = output.swarms;
            Ok(shown)
        }
        .await;
        (Ok(self.server.refuse_or(format, out).into()), swarms)
    }

    /// Refuses a request that is not a tool call from a caller who is no
    /// operator.
    async fn check_caller(
        &self,
        context: &RequestContext<RoleServer>,
    ) -> Result<(), rmcp::ErrorData> {
        let refused = CredentialRefused::of(context);
        let known = async {
            let principal = principal(context, self.log.as_ref())?;
            self.authority(None, &principal).await
        }
        .await;
        known.map(drop).map_err(|e| {
            refused.note(&e);
            protocol_error(&e)
        })
    }
}

/// The swarm a call of a tool that `needs` this names, or `None` for a tool
/// that names none.
fn swarm_named(
    needs: Capability,
    arguments: &Map<String, Value>,
) -> kkt_api_agent::Result<Option<SwarmId>> {
    match (needs.names_swarm, arguments.get("swarm")) {
        (true, Some(Value::String(swarm))) => Ok(Some(SwarmId::new(swarm.clone()))),
        (true, _) => Err(RuleError::invalid(
            "`swarm` is required: the swarm this call acts in",
        )),
        (false, None) => Ok(None),
        (false, Some(_)) => Err(RuleError::invalid(
            "this tool takes no `swarm`: it does not act in one",
        )),
    }
}

impl ServerHandler for AdminForProduct {
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, rmcp::ErrorData> {
        let product = self.product.by_name.get(request.name.as_ref());
        let Some(needs) = product
            .map(|tool| tool.needs)
            .or_else(|| needs(&request.name))
        else {
            // The router's own refusal of a tool it does not have.
            let context = ToolCallContext::new(&self.server, request, context);
            return self.kkt.call(context).await;
        };
        let empty = Map::new();
        let arguments = request.arguments.as_ref().unwrap_or(&empty);
        let format = refusal_format(arguments);
        let refused = CredentialRefused::of(&context);
        let refuse = |e: RuleError| {
            refused.note(&e);
            Ok(self.server.refuse_or(format, Err(e)).into())
        };
        let swarm = match swarm_named(needs, arguments) {
            Ok(swarm) => swarm,
            Err(e) => return refuse(e),
        };
        let principal = match principal(&context, self.log.as_ref()) {
            Ok(principal) => principal,
            Err(e) => return refuse(e),
        };
        let me = match self.authority(swarm.as_ref(), &principal).await {
            Ok(me) => me,
            Err(e) => return refuse(e),
        };
        let (response, swarms) = self.call(request, context, &principal, &me).await;
        match self
            .check_still(&me, swarm.as_ref(), &swarms, needs, &principal, &refused)
            .await
        {
            Ok(()) => response,
            Err(e) => Ok(self.server.refuse_or(format, Err(e)).into()),
        }
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, rmcp::ErrorData> {
        self.check_caller(&context).await?;
        let mut list = self.server.list_tools(request, context).await?;
        list.tools = self.listed.as_ref().clone();
        Ok(list)
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.listed.iter().find(|tool| tool.name == name).cloned()
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, rmcp::ErrorData> {
        let reply = self.server.initialize(request, context.clone()).await?;
        self.check_caller(&context).await?;
        Ok(reply)
    }

    async fn discover(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<DiscoverResult, rmcp::ErrorData> {
        let reply = self.server.discover(context.clone()).await?;
        self.check_caller(&context).await?;
        Ok(reply)
    }

    fn get_info(&self) -> ServerConfig {
        self.server.get_info()
    }
}

#[cfg(test)]
pub(super) mod testing {
    /// Whether a product offers kkt's admin tool `name`.
    pub fn offered(name: &str) -> bool {
        super::needs(name).is_some()
    }
}
