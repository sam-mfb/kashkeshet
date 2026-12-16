//! The product endpoints assembled together and served over loopback HTTP.

#[path = "product_endpoints/support.rs"]
mod support;

use kkt_api_admin::{Ending, Via};
use kkt_api_agent::{Channels, Messages, NewChannel, Scope, SwarmId, UserId};
use kkt_clock::Span;
use kkt_fake_product::{main, other};
use reqwest::header::{CONTENT_TYPE, COOKIE, WWW_AUTHENTICATE};
use reqwest::{Response, StatusCode};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use support::{
    ADMIN, ADMIN_METADATA, AGENT, AGENT_METADATA, Fixture, SWARM_DESCRIPTION, wait_for_signal,
};

const MCP: &str = "/mcp";
const MCP_ADMIN: &str = "/mcp-admin";

async fn result(response: Response) -> Value {
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response.headers()[CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );
    assert!(!response.headers().contains_key(WWW_AUTHENTICATE));
    let raw = response.text().await.unwrap();
    let response: Value = serde_json::from_str(&raw).unwrap();
    assert!(response["result"].is_object(), "{response}");
    response["result"].clone()
}

fn tool_text(result: &Value) -> &str {
    result["content"][0]["text"].as_str().unwrap()
}

async fn refused(response: Response, code: &str, withheld: &str) {
    let tool = result(response).await;
    assert_eq!(tool["isError"], true, "{tool}");
    assert!(
        tool_text(&tool).starts_with(&format!("error: {code}: ")),
        "{tool}"
    );
    assert!(!tool.to_string().contains(withheld), "{tool}");
}

async fn challenged(response: Response, metadata: &str, withheld: &str) {
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.headers()[WWW_AUTHENTICATE],
        format!("Bearer resource_metadata=\"{metadata}\"")
    );
    assert!(!response.text().await.unwrap().contains(withheld));
}

async fn seed(product: &Fixture, swarm: SwarmId, name: &str, body: &str) -> (String, String) {
    let rules = product.rules.in_swarm(swarm);
    let token = rules
        .register_owned(UserId::main(), None, None, None)
        .await
        .unwrap()
        .token;
    let sender = rules.authenticate(Some(&token)).await.unwrap();
    let channel = Channels::create_channel(
        &rules,
        &sender,
        NewChannel {
            name: name.into(),
            open: true,
            purpose: None,
            members: vec![],
        },
    )
    .await
    .unwrap();
    Messages::send(&rules, &sender, channel.id.clone(), body.into())
        .await
        .unwrap();
    (token, channel.id)
}

async fn send(product: &Fixture, swarm: SwarmId, token: &str, channel: &str, body: &str) {
    let rules = product.rules.in_swarm(swarm);
    let sender = rules.authenticate(Some(token)).await.unwrap();
    Messages::send(&rules, &sender, channel.into(), body.into())
        .await
        .unwrap();
}

#[tokio::test]
async fn the_two_mounted_endpoints_check_bearers_and_run_the_right_tools() {
    let product = Fixture::start().await;
    let (token, _) = seed(&product, main(), "main room", "local message").await;

    for (path, metadata, bearer) in [
        (MCP, AGENT_METADATA, AGENT),
        (MCP_ADMIN, ADMIN_METADATA, ADMIN),
    ] {
        for invalid in [None, Some("unknown")] {
            challenged(
                product.rpc(path, invalid, "tools/list", json!({})).await,
                metadata,
                "echo_as_avatar",
            )
            .await;
        }
        let listed = result(
            product
                .rpc(path, Some(bearer), "tools/list", json!({}))
                .await,
        )
        .await;
        let tool = |name| {
            listed["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool["name"] == name)
                .unwrap()
        };
        if path == MCP {
            assert_eq!(
                tool("echo_as_avatar")["inputSchema"]["required"],
                json!(["message"])
            );
        } else {
            for name in ["list_channels", "list_agents", "named_swarm"] {
                let schema = &tool(name)["inputSchema"];
                assert_eq!(
                    schema["properties"]["swarm"]["description"],
                    SWARM_DESCRIPTION
                );
                assert!(
                    schema["required"]
                        .as_array()
                        .unwrap()
                        .contains(&json!("swarm"))
                );
            }
            assert!(
                tool("my_swarms")["inputSchema"]["properties"]
                    .get("swarm")
                    .is_none()
            );
        }
    }

    let initialized = result(
        product
            .rpc(
                MCP,
                Some(AGENT),
                "initialize",
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "fixture", "version": "1"},
                }),
            )
            .await,
    )
    .await;
    assert!(
        initialized["instructions"]
            .as_str()
            .unwrap()
            .contains("Fixture product instructions.")
    );

    refused(
        product
            .call(MCP, AGENT, "echo_as_avatar", json!({"token": token}))
            .await,
        "invalid_argument",
        "sw_main",
    )
    .await;
    assert_eq!(product.agent_runs.load(Ordering::SeqCst), 0);
    let echo = result(
        product
            .call(
                MCP,
                AGENT,
                "echo_as_avatar",
                json!({"token": token, "message": "echo value"}),
            )
            .await,
    )
    .await;
    assert!(tool_text(&echo).contains("echo value"));
    assert_eq!(product.agent_runs.load(Ordering::SeqCst), 1);

    refused(
        product
            .call(MCP_ADMIN, ADMIN, "named_swarm", json!({}))
            .await,
        "invalid_argument",
        "sw_other",
    )
    .await;
    let named = result(
        product
            .call(MCP_ADMIN, ADMIN, "named_swarm", json!({"swarm": other()}))
            .await,
    )
    .await;
    assert_eq!(
        serde_json::from_str::<Value>(tool_text(&named)).unwrap(),
        json!({"swarm": other()})
    );
    refused(
        product
            .call(MCP_ADMIN, ADMIN, "my_swarms", json!({"swarm": main()}))
            .await,
        "invalid_argument",
        "sw_other",
    )
    .await;
}

#[tokio::test]
async fn each_mcp_endpoint_challenges_a_credential_for_the_other() {
    let product = Fixture::start().await;
    for (path, bearer, metadata, tool) in [
        (MCP, ADMIN, AGENT_METADATA, "echo_as_avatar"),
        (MCP_ADMIN, AGENT, ADMIN_METADATA, "named_swarm"),
    ] {
        let response = product
            .rpc(path, Some(bearer), "tools/list", json!({}))
            .await;
        challenged(response, metadata, tool).await;
    }
}

#[tokio::test]
async fn stopping_the_server_ends_pending_requests_at_both_mcp_endpoints() {
    for (path, bearer, read, tool) in [
        (MCP, AGENT, "avatar", "whoami"),
        (MCP_ADMIN, ADMIN, "operator_in", "list_channels"),
    ] {
        let product = Fixture::start().await;
        let (token, _) = seed(&product, main(), "main room", "local message").await;
        let (entered, resume) = product.access.pause_after(read, 0);
        let arguments = if path == MCP {
            json!({"token": token})
        } else {
            json!({"swarm": main()})
        };
        // Hold the identity read until the HTTP request returns. The stopped
        // listener lets requests already in progress finish, so the MCP
        // transport must cancel this request for it to return.
        let stop = async {
            wait_for_signal(entered).await;
            product.stop();
        };
        let (response, ()) = tokio::join!(product.call(path, bearer, tool, arguments), stop);
        assert_eq!(
            response.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "{path}"
        );
        drop(resume);
    }
}

#[tokio::test]
async fn a_list_of_swarms_requires_one_consistent_authorization_read() {
    let product = Fixture::start().await;
    let listed = result(product.call(MCP_ADMIN, ADMIN, "my_swarms", json!({})).await).await;
    assert_eq!(
        serde_json::from_str::<Value>(tool_text(&listed)).unwrap(),
        json!({"listed": [main(), other()]})
    );

    product.access.change(|grant| grant.swarms = vec![main()]);
    product.access.move_after_main();
    let reply = product.call(MCP_ADMIN, ADMIN, "my_swarms", json!({})).await;
    refused(reply, "not_found", "listed").await;
}

#[tokio::test]
async fn a_pending_swarm_read_is_bound_to_the_swarm_and_user_it_started_with() {
    let product = Fixture::start().await;
    let (_, channel) = seed(&product, main(), "private room", "withheld message").await;
    let arguments = json!({"swarm": main(), "channel_id": channel});
    let visible = result(
        product
            .call(MCP_ADMIN, ADMIN, "read", arguments.clone())
            .await,
    )
    .await;
    assert!(tool_text(&visible).contains("withheld message"));

    for change_user in [false, true] {
        let (read, resume) = product.access.pause_after("operator_in", 0);
        let change = async {
            wait_for_signal(read).await;
            product.access.change(|grant| {
                if change_user {
                    grant.user = UserId::new("another-user");
                } else {
                    grant.swarms = vec![other()];
                }
            });
            resume.send(()).unwrap();
        };
        let (reply, ()) = tokio::join!(
            product.call(MCP_ADMIN, ADMIN, "read", arguments.clone()),
            change
        );
        let code = if change_user {
            "unauthenticated"
        } else {
            "not_found"
        };
        refused(reply, code, "withheld message").await;
        product
            .access
            .change(|grant| grant.swarms = vec![main(), other()]);
    }
}

#[tokio::test]
async fn an_org_result_is_discarded_if_the_operator_falls_to_swarm_scope() {
    let product = Fixture::start().await;
    let args = json!({"swarm": main(), "lane": "test", "description": "Test", "text": "withheld lane text"});
    let lane = result(
        product
            .call(MCP_ADMIN, ADMIN, "set_lane", args.clone())
            .await,
    )
    .await;
    assert!(tool_text(&lane).contains("withheld lane text"));
    product.access.change(|grant| grant.scope = Scope::Org);

    let (read, resume) = product.access.pause_after("operator_in", 0);
    let demotion = async {
        wait_for_signal(read).await;
        product.access.change(|grant| grant.scope = Scope::Swarm);
        resume.send(()).unwrap();
    };
    let (reply, ()) = tokio::join!(product.call(MCP_ADMIN, ADMIN, "get_lane", args), demotion);
    refused(reply, "unauthenticated", "withheld lane text").await;
}

#[tokio::test]
async fn the_http_status_of_a_wait_stays_open_until_its_credential_is_rechecked() {
    let product = Fixture::start().await;
    let (token, channel) = seed(&product, main(), "main room", "initial message").await;
    let (read, resume) = product.access.pause_after("avatar", 0);
    let end = async {
        wait_for_signal(read).await;
        product.access.change(|grant| grant.agent_live = false);
        send(&product, main(), &token, &channel, "sent after revocation").await;
        resume.send(()).unwrap();
    };
    let wait = product.call(
        MCP,
        AGENT,
        "wait_for_messages",
        json!({"token": token, "after_id": 1, "timeout_s": 5}),
    );
    let (reply, ()) = tokio::join!(wait, end);
    challenged(reply, AGENT_METADATA, "sent after revocation").await;
}

#[tokio::test]
async fn ending_access_releases_a_parked_http_wait_without_a_message_or_timeout() {
    for end_avatar in [false, true] {
        let product = Fixture::start().await;
        let (token, _) = seed(&product, main(), "main room", "initial message").await;
        let avatar = product.rules.authenticate(Some(&token)).await.unwrap();
        let parked = product.clock.observe_wait();
        let end = async {
            wait_for_signal(parked).await;
            product.access.change(|grant| grant.agent_live = false);
            let target = if end_avatar {
                Ending::Avatar {
                    swarm: main(),
                    handle: avatar.handle,
                }
            } else {
                Ending::User {
                    swarm: main(),
                    user: UserId::main(),
                }
            };
            product
                .endings
                .end(Via("fixture".into()), vec![target])
                .await
                .unwrap();
        };
        let wait = product.call(
            MCP,
            AGENT,
            "wait_for_messages",
            json!({"token": token, "after_id": 1, "timeout_s": 5}),
        );
        let (reply, ()) = tokio::join!(wait, end);
        challenged(reply, AGENT_METADATA, "initial message").await;
    }
}

#[tokio::test]
async fn a_payload_checked_before_revocation_can_finish_and_the_next_one_is_refused() {
    let product = Fixture::start().await;
    let (token, channel) = seed(&product, main(), "main room", "before revocation").await;
    let arguments = json!({"token": token, "channel_id": channel});
    let (read, resume) = product.access.pause_after("avatar", 1);
    let end = async {
        wait_for_signal(read).await;
        product.access.change(|grant| grant.agent_live = false);
        send(&product, main(), &token, &channel, "after revocation").await;
        resume.send(()).unwrap();
    };
    let (reply, ()) = tokio::join!(product.call(MCP, AGENT, "read", arguments.clone()), end);
    let prior = result(reply).await;
    assert!(tool_text(&prior).contains("before revocation"));
    assert!(!tool_text(&prior).contains("after revocation"));
    challenged(
        product.call(MCP, AGENT, "read", arguments).await,
        AGENT_METADATA,
        "after revocation",
    )
    .await;
}

#[tokio::test]
async fn an_admin_payload_already_checked_can_finish_after_swarm_access_ends() {
    let product = Fixture::start().await;
    let (token, channel) = seed(&product, main(), "main room", "before access ended").await;
    let args = json!({"swarm": main(), "channel_id": channel});
    let (read, resume) = product.access.pause_after("operator_in", 1);
    let revoke = async {
        wait_for_signal(read).await;
        product.access.change(|grant| grant.swarms = vec![other()]);
        send(&product, main(), &token, &channel, "after access ended").await;
        resume.send(()).unwrap();
    };
    let (response, ()) = tokio::join!(product.call(MCP_ADMIN, ADMIN, "read", args.clone()), revoke);
    let prior = result(response).await;
    assert!(tool_text(&prior).contains("before access ended"));
    assert!(!tool_text(&prior).contains("after access ended"));
    refused(
        product.call(MCP_ADMIN, ADMIN, "read", args).await,
        "not_found",
        "after access ended",
    )
    .await;
}

async fn page(product: &Fixture, path: &str, session: &str) -> Response {
    product
        .client
        .get(format!("{}{path}", product.base))
        .header(COOKIE, format!("fake_session={session}"))
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_page_response_and_feed_remain_bound_to_the_original_swarm() {
    let product = Fixture::start().await;
    let (token, channel) = seed(&product, main(), "main room", "withheld page message").await;
    let session = product.sessions.start(main());
    let path = format!("/channels/{channel}");
    let visible = page(&product, &path, &session).await;
    assert!(
        visible
            .text()
            .await
            .unwrap()
            .contains("withheld page message")
    );
    let mut feed = page(&product, "/events", &session).await;
    assert_eq!(feed.status(), StatusCode::OK);

    let (read, resume) = product.access.pause_after("page", 0);
    let move_swarm = async {
        wait_for_signal(read).await;
        product.access.change(|grant| grant.swarms = vec![other()]);
        resume.send(()).unwrap();
    };
    let (response, ()) = tokio::join!(page(&product, &path, &session), move_swarm);
    assert!(response.status().is_redirection());
    assert!(
        !response
            .text()
            .await
            .unwrap()
            .contains("withheld page message")
    );
    // The same session still has a valid page in the other swarm.
    assert_eq!(page(&product, "/", &session).await.status(), StatusCode::OK);

    send(&product, main(), &token, &channel, "after loss of swarm").await;
    assert!(feed.chunk().await.unwrap().is_none());
}

#[tokio::test]
async fn a_feed_checks_access_again_before_its_first_http_response() {
    let product = Fixture::start().await;
    let session = product.sessions.start(main());
    let (read, resume) = product.access.pause_after("page", 0);
    let revoke = async {
        wait_for_signal(read).await;
        product.access.change(|grant| grant.swarms = vec![other()]);
        resume.send(()).unwrap();
    };
    let (response, ()) = tokio::join!(page(&product, "/events", &session), revoke);
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(response.text().await.unwrap(), "unauthenticated");
}

#[tokio::test]
async fn a_page_and_notice_checked_before_access_ends_can_finish() {
    for notice in [false, true] {
        let product = Fixture::start().await;
        let (token, channel) = seed(&product, main(), "main room", "before access ended").await;
        let session = product.sessions.start(main());
        let path = format!("/channels/{channel}");
        let mut feed = page(&product, "/events", &session).await;
        assert_eq!(feed.status(), StatusCode::OK);
        let (read, resume) = product.access.pause_after("page", usize::from(!notice));
        if notice {
            send(&product, main(), &token, &channel, "before access ended").await;
        }
        let revoke = async {
            wait_for_signal(read).await;
            product.access.change(|grant| grant.swarms = vec![other()]);
            send(&product, main(), &token, &channel, "after access ended").await;
            resume.send(()).unwrap();
        };
        let delivery = async {
            if notice {
                let mut frame = Vec::new();
                while !frame.ends_with(b"\n\n") {
                    let chunk = feed
                        .chunk()
                        .await
                        .unwrap()
                        .expect("notice checked before ending");
                    frame.extend_from_slice(&chunk);
                }
                String::from_utf8(frame).unwrap()
            } else {
                let response = page(&product, &path, &session).await;
                assert_eq!(response.status(), StatusCode::OK);
                response.text().await.unwrap()
            }
        };
        let (body, ()) = tokio::join!(delivery, revoke);
        assert!(body.contains("before access ended"), "{body}");
        assert!(!body.contains("after access ended"), "{body}");
        // The next notice in the original swarm fails its authorization read.
        assert!(feed.chunk().await.unwrap().is_none());
    }
}

#[tokio::test]
async fn an_idle_feed_ends_for_its_user_in_one_swarm_and_the_other_feed_continues() {
    let product = Fixture::start().await;
    let (token, channel) = seed(&product, other(), "other room", "other initial").await;
    let session_a = product.sessions.start(main());
    let session_b = product.sessions.start(other());
    let mut a = page(&product, "/events", &session_a).await;
    let mut b = page(&product, "/events", &session_b).await;
    assert_eq!(a.status(), StatusCode::OK);
    assert_eq!(b.status(), StatusCode::OK);
    product
        .endings
        .end(
            Via("fixture".into()),
            vec![Ending::User {
                swarm: main(),
                user: UserId::main(),
            }],
        )
        .await
        .unwrap();
    assert!(a.chunk().await.unwrap().is_none());

    send(&product, other(), &token, &channel, "still allowed").await;
    let notice = b.chunk().await.unwrap().expect("notice in the other swarm");
    assert!(String::from_utf8_lossy(&notice).contains("event:"));
    product.sessions.end(&session_b);
    assert!(b.chunk().await.unwrap().is_none());
}

#[tokio::test]
async fn a_feed_stops_at_the_first_notice_after_session_expiry() {
    let product = Fixture::start().await;
    let (token, channel) = seed(&product, main(), "main room", "initial message").await;
    let session = product.sessions.start(main());
    let mut feed = page(&product, "/events", &session).await;
    assert_eq!(feed.status(), StatusCode::OK);
    product.clock.advance(Span::seconds(11));
    send(&product, main(), &token, &channel, "after expiry").await;
    assert!(feed.chunk().await.unwrap().is_none());
}
