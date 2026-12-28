//! `/mcp` for a product: the agents' tools but `unregister`, since a product
//! ends an avatar itself, with the product's tools after them.

use super::held::Held;
use super::{
    Caller, CredentialCheck, Decides, ProductTool, ProductTools, ToolCaller, ToolRefused,
    challenging, refusal_format, run, someone_else, take_format,
};
use crate::mcp_transport::Transport;
use crate::result_format::{Format, Formatter};
use crate::{ChatServer, MCP_PATH, tool_text, tools_with};
use axum::Router;
use kkt_admission::Principal;
use kkt_api_agent::{Agent, Api, Code, OrgId, RuleError, SwarmId, UserId};
use kkt_identity::{ApiTokens, Identified, Identify};
use kkt_log::Log;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CompleteRequestParams, CompleteResult, DiscoverResult,
    InitializeRequestParams, InitializeResult, ListPromptsResult, ListResourceTemplatesResult,
    ListResourcesResult, ListToolsResult, PaginatedRequestParams, ServerConfig, Tool,
};
use rmcp::{RoleServer, ServerHandler, service::RequestContext};
use serde_json::{Map, Value};
use std::sync::Arc;

/// What agents are told of kkt's tools on a server with several swarms. The
/// product's own instructions follow it.
const INSTRUCTIONS: &str = include_str!("../../agent-instructions-product.md");

/// The tools of kkt's a product does not offer: it ends an avatar itself,
/// with what it keeps about it.
const LEFT_OUT: [&str; 1] = ["unregister"];

/// As [`endpoint`](crate::endpoint), for a product: kkt's tools, then
/// `tools`. `instructions`, the product's own, follow kkt's for a server
/// with several swarms. A refused credential is answered with a challenge
/// naming `agent_resource_metadata`, a URL.
#[expect(
    clippy::too_many_arguments,
    reason = "each is a part the endpoint is put together from, as `endpoint` takes them"
)]
pub fn endpoint_for_product(
    api: Arc<dyn Api>,
    identify: Arc<dyn Identify>,
    log: Arc<dyn Log>,
    fmt: Formatter,
    instructions: Arc<str>,
    server_version: &'static str,
    transport: &Transport,
    agent_resource_metadata: Arc<str>,
    tools: Vec<ProductTool>,
) -> Result<Router, ToolRefused> {
    let check = Arc::new(CredentialCheck {
        identify: identify.clone(),
        log: log.clone(),
        decides: Decides::Org,
    });
    let server = AgentsForProduct::new(
        api,
        identify,
        check.clone(),
        log,
        fmt,
        &instructions,
        server_version,
        tools,
    )?;
    let router = transport.serve_json(MCP_PATH, server);
    Ok(challenging(router, &agent_resource_metadata, check))
}

#[derive(Clone)]
struct AgentsForProduct {
    /// kkt's server, whose tools run with the caller already identified.
    /// Its own router is empty: the tools are in `kkt`.
    server: ChatServer,
    check: Arc<CredentialCheck>,
    kkt: Arc<ToolRouter<ChatServer>>,
    product: Arc<ProductTools>,
    listed: Arc<Vec<Tool>>,
}

impl AgentsForProduct {
    #[expect(
        clippy::too_many_arguments,
        reason = "the endpoint's parts, as it is given them"
    )]
    fn new(
        api: Arc<dyn Api>,
        identify: Arc<dyn Identify>,
        check: Arc<CredentialCheck>,
        log: Arc<dyn Log>,
        fmt: Formatter,
        instructions: &str,
        server_version: &'static str,
        product: Vec<ProductTool>,
    ) -> Result<AgentsForProduct, ToolRefused> {
        let mut kkt = tools_with(tool_text::AGENT_PRODUCT, &api.limits());
        let taken = kkt.map.keys().map(ToString::to_string).collect();
        // `whoami` takes a token and a format, and nothing else.
        let schema = kkt
            .get("whoami")
            .map(|tool| tool.input_schema.as_ref().clone())
            .unwrap_or_default();
        let product = ProductTools::new(product, &taken, &["token", "format"], |_| schema.clone())?;
        for name in LEFT_OUT {
            kkt.remove_route(name);
        }
        let mut listed = kkt.list_all();
        listed.extend(product.listed.iter().cloned());
        let instructions = match instructions.trim() {
            "" => INSTRUCTIONS.to_string(),
            _ => format!("{}\n\n{instructions}", INSTRUCTIONS.trim_end()),
        };
        Ok(AgentsForProduct {
            server: ChatServer::new(
                api,
                identify,
                log,
                fmt,
                instructions.into(),
                server_version,
                ToolRouter::new(),
            ),
            check,
            kkt: Arc::new(kkt),
            product: Arc::new(product),
            listed: Arc::new(listed),
        })
    }

    /// Who the caller is now, for a call that starts from `start`. A refusal
    /// marks the request if the credential is to blame.
    async fn authority(&self, start: &Start, caller: &Caller) -> kkt_api_agent::Result<Authority> {
        let answer = self.identified(start, &caller.principal).await;
        self.check.settled(caller, answer).await
    }

    async fn identified(
        &self,
        start: &Start,
        principal: &Principal,
    ) -> kkt_api_agent::Result<Authority> {
        let identify = &self.server.identify;
        Ok(match start {
            Start::Avatar { token } => Authority::Avatar(
                identify
                    .avatar(
                        &ApiTokens(self.server.api.as_ref()),
                        principal,
                        token.as_deref(),
                    )
                    .await?,
            ),
            Start::Register => Authority::Register {
                swarm: identify.newcomer(principal).await?,
                owner: identify.newcomer_owner(principal).await?,
            },
            Start::Reclaim => Authority::Reclaim(identify.newcomer(principal).await?),
            Start::Org => Authority::Org(identify.org(principal).await?),
        })
    }

    async fn call(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
        principal: &Principal,
        authority: &Authority,
    ) -> Result<CallToolResponse, rmcp::ErrorData> {
        let Some(tool) = self.product.by_name.get(request.name.as_ref()) else {
            let mut server = self.server.clone();
            server.identify = Arc::new(authority.held());
            let context = ToolCallContext::new(&server, request, context);
            return self.kkt.call(context).await;
        };
        let mut arguments = request.arguments.unwrap_or_default();
        arguments.remove("token");
        let mut format = Format::Text;
        let out = async {
            format = take_format(&mut arguments)?;
            let Authority::Avatar(me) = authority else {
                return Err(RuleError::new(
                    Code::Internal,
                    format!("{} was called with no avatar", tool.name),
                ));
            };
            let credential = self.server.identify.credential(principal).await?;
            let output = run(
                tool,
                arguments,
                ToolCaller::Avatar(me),
                credential,
                &self.server.fmt,
                format,
            )
            .await?;
            if output.swarms.iter().any(|swarm| *swarm != me.swarm) {
                return Err(RuleError::new(
                    Code::Internal,
                    format!("{} listed a swarm that is not the avatar's", tool.name),
                ));
            }
            Ok(output.shown(format))
        }
        .await;
        Ok(self.server.respond(format, out).into())
    }
}

impl ServerHandler for AgentsForProduct {
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, rmcp::ErrorData> {
        let none = Map::new();
        let arguments = request.arguments.as_ref().unwrap_or(&none);
        let format = refusal_format(arguments);
        let refuse = |e: RuleError| Ok(self.server.respond(format, Err(e)).into());
        let start = match Start::of(&request.name, arguments) {
            Ok(start) => start,
            Err(e) => return refuse(e),
        };
        let caller = match Caller::of(&context, self.server.log.as_ref()) {
            Ok(caller) => caller,
            Err(e) => return refuse(e),
        };
        let authority = match self.authority(&start, &caller).await {
            Ok(authority) => authority,
            Err(e) => return refuse(e),
        };
        let response = self
            .call(request, context, &caller.principal, &authority)
            .await;
        let now = match self.authority(&start, &caller).await {
            Ok(now) => now,
            Err(e) => return refuse(e),
        };
        match authority.check_still(&now) {
            Ok(()) => response,
            // The credential is good, only not for this result any more.
            Err(e) => refuse(e),
        }
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, rmcp::ErrorData> {
        let mut list = self.server.list_tools(request, context.clone()).await?;
        list.tools = self.listed.as_ref().clone();
        self.check.before_reply(&context).await?;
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
        self.check.before_reply(&context).await?;
        Ok(reply)
    }

    async fn discover(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<DiscoverResult, rmcp::ErrorData> {
        let reply = self.server.discover(context.clone()).await?;
        self.check.before_reply(&context).await?;
        Ok(reply)
    }

    async fn ping(&self, context: RequestContext<RoleServer>) -> Result<(), rmcp::ErrorData> {
        self.check.before_reply(&context).await
    }

    async fn complete(
        &self,
        _request: CompleteRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CompleteResult, rmcp::ErrorData> {
        self.check.before_reply(&context).await?;
        Ok(CompleteResult::default())
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, rmcp::ErrorData> {
        self.check.before_reply(&context).await?;
        Ok(ListPromptsResult::default())
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, rmcp::ErrorData> {
        self.check.before_reply(&context).await?;
        Ok(ListResourcesResult::default())
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, rmcp::ErrorData> {
        self.check.before_reply(&context).await?;
        Ok(ListResourceTemplatesResult::default())
    }

    fn get_info(&self) -> ServerConfig {
        self.server.get_info()
    }
}

/// Which question a call's authority comes from.
enum Start {
    Avatar { token: Option<String> },
    Register,
    Reclaim,
    Org,
}

impl Start {
    /// For the tool `name`, called with `arguments`.
    fn of(name: &str, arguments: &Map<String, Value>) -> kkt_api_agent::Result<Start> {
        Ok(match name {
            "register" => Start::Register,
            "reclaim" => Start::Reclaim,
            "list_lanes" => Start::Org,
            _ => Start::Avatar {
                token: match arguments.get("token") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(token)) => Some(token.clone()),
                    Some(_) => return Err(RuleError::invalid("`token` must be a string")),
                },
            },
        })
    }
}

/// What `Identify` said of a call's caller.
#[derive(Clone)]
enum Authority {
    Avatar(Identified<Agent>),
    Register { swarm: SwarmId, owner: UserId },
    Reclaim(SwarmId),
    Org(OrgId),
}

impl Authority {
    /// These answers, for kkt's own tools to find.
    fn held(&self) -> Held {
        let none = Held::default();
        match self.clone() {
            Authority::Avatar(me) => Held {
                avatar: Some(me),
                ..none
            },
            Authority::Register { swarm, owner } => Held {
                newcomer: Some(swarm),
                owner: Some(owner),
                ..none
            },
            Authority::Reclaim(swarm) => Held {
                newcomer: Some(swarm),
                ..none
            },
            Authority::Org(org) => Held {
                org: Some(org),
                ..none
            },
        }
    }

    /// Refuses unless `now`, the same question asked again, has the same
    /// answer.
    fn check_still(&self, now: &Authority) -> kkt_api_agent::Result<()> {
        let no_swarm = || RuleError::new(Code::NotFound, "no such swarm");
        match (self, now) {
            (Authority::Avatar(then), Authority::Avatar(now)) => {
                if then.swarm != now.swarm {
                    Err(no_swarm())
                } else if then.actor != now.actor {
                    Err(someone_else())
                } else {
                    Ok(())
                }
            }
            (
                Authority::Register { swarm, owner },
                Authority::Register {
                    swarm: swarm_now,
                    owner: owner_now,
                },
            ) => {
                if swarm != swarm_now {
                    Err(no_swarm())
                } else if owner != owner_now {
                    Err(someone_else())
                } else {
                    Ok(())
                }
            }
            (Authority::Reclaim(then), Authority::Reclaim(now)) if then == now => Ok(()),
            (Authority::Reclaim(_), Authority::Reclaim(_)) => Err(no_swarm()),
            (Authority::Org(then), Authority::Org(now)) if then == now => Ok(()),
            _ => Err(someone_else()),
        }
    }
}
