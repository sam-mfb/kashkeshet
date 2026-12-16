//! Every tool and web form, aimed at another swarm's things by name. Each
//! is asked twice: once naming what another swarm has, and once naming what
//! nobody has. The two answers must be the same but for the names, so no
//! refusal says that the other swarm's thing exists; and the server's change
//! log must have gained nothing, so no call changed anything.
//!
//! The tools come from the server's own lists, and a tool this file does not
//! know fails the test, so a new one cannot be left out.

#[expect(
    dead_code,
    reason = "a shared helper: each test binary uses a different subset"
)]
mod client;

use client::Client;
use kkt_api_agent::{Scope, SwarmId};
use kkt_api_operator::{ChangeLog, ChangeRecord};
use kkt_fake_product::{Bearers, Product, Settings, main, operator, org_of, other, second};
use serde_json::{Value, json};

/// What a call can name of a swarm, or of no swarm.
#[derive(Clone, Debug)]
struct Names {
    handle: String,
    token: String,
    recovery_code: String,
    /// An open channel, which any avatar of its swarm could find.
    channel: String,
    /// A message's number that the caller's own swarm has not reached.
    message: i64,
    lane: String,
}

impl Names {
    /// Names nobody has.
    fn nobodys() -> Names {
        Names {
            handle: "nobody-here".into(),
            token: "act_00000000000000000000000000".into(),
            recovery_code: "acr_00000000000000000000000000".into(),
            channel: "ch_00000000".into(),
            message: 900_000,
            lane: "nobodys-lane".into(),
        }
    }

    /// As [`Names::hide`], for a tool's answer, with the message's number
    /// too. A page names no message, and its styles are full of numbers.
    fn hide_in_answer(&self, text: &str) -> String {
        self.hide(text)
            .replace(&self.message.to_string(), "<message>")
    }

    /// `text` with every name in it replaced by what kind of name it is.
    fn hide(&self, text: &str) -> String {
        text.replace(&self.handle, "<handle>")
            .replace(&self.token, "<token>")
            .replace(&self.recovery_code, "<code>")
            .replace(&self.channel, "<channel>")
            .replace(&self.lane, "<lane>")
    }
}

/// One swarm, with an avatar in an open channel of its own.
struct Swarm {
    id: SwarmId,
    names: Names,
}

/// Seeds `id` with one avatar, one channel and `messages` messages.
async fn swarm(client: &Client, id: SwarmId, messages: usize) -> Swarm {
    let bearer = Bearers::agents(&id);
    let lane = format!("lane-of-{}", org_of(&id).as_str().replace('_', "-"));
    let save = json!({ "lane": lane, "description": "what it is for", "text": "what to do" });
    let saved = client.admin(Bearers::admin(&id), "set_lane", save).await;
    assert!(!saved.is_error, "{}", saved.text);

    let handle = format!("avatar-of-{}", id.as_str().replace('_', "-"));
    let new = json!({ "handle": handle, "format": "json" });
    let made = client.tool(bearer, "register", new).await;
    assert!(!made.is_error, "{}", made.text);
    let text = |value: &Value| value.as_str().expect("text").to_string();
    let (token, code) = (
        text(&made.json()["token"]),
        text(&made.json()["recovery_code"]),
    );
    let new = json!({ "token": token, "name": "room", "open": true, "format": "json" });
    let channel = client.tool(bearer, "create_channel", new).await;
    assert!(!channel.is_error, "{}", channel.text);
    let channel = text(&channel.json()["id"]);
    let mut message = 0;
    for _ in 0..messages {
        let body =
            json!({ "token": token, "channel_id": channel, "body": "words", "format": "json" });
        let sent = client.tool(bearer, "send", body).await;
        message = sent.json()["message_id"].as_i64().expect("a number");
    }
    Swarm {
        id,
        names: Names {
            handle,
            token,
            recovery_code: code,
            channel,
            message,
            lane,
        },
    }
}

/// The calls of `tool` at `/mcp` that name something of `names`, made by
/// `own`'s avatar. Empty for a tool that can name nothing.
fn agent_calls(tool: &str, own: &Names, names: &Names) -> Vec<Value> {
    let channel = json!({ "channel_id": names.channel });
    match tool {
        "read" => vec![
            channel,
            json!({ "channel_id": own.channel, "from_agent": names.handle }),
        ],
        "get_note" | "hide_channel" | "join_channel" | "leave_channel" | "list_members" => {
            vec![channel]
        }
        "set_note" => vec![json!({ "channel_id": names.channel, "text": "new" })],
        "set_purpose" => vec![json!({ "channel_id": names.channel, "purpose": "new" })],
        "send" => vec![json!({ "channel_id": names.channel, "body": "new" })],
        "add_to_channel" => vec![
            json!({ "channel_id": names.channel, "agents": [own.handle] }),
            json!({ "channel_id": own.channel, "agents": [names.handle] }),
        ],
        "remove_from_channel" | "transfer_owner" => vec![
            json!({ "channel_id": names.channel, "agent": own.handle }),
            json!({ "channel_id": own.channel, "agent": names.handle }),
        ],
        "create_channel" => {
            vec![json!({ "name": "new", "open": false, "members": [names.handle] })]
        }
        "get_message" => vec![json!({ "message_id": names.message })],
        "wait_for_messages" => vec![
            json!({ "after_id": 0, "channel_ids": [names.channel], "timeout_s": 1 }),
            json!({ "after_id": 0, "channel_ids": [own.channel, names.channel], "timeout_s": 1 }),
        ],
        "search_messages" => vec![
            json!({ "query": "words", "channel_id": names.channel }),
            json!({ "query": "words", "from_agent": names.handle }),
        ],
        "list_agents" => vec![
            json!({ "query": names.handle }),
            json!({ "lane": names.lane }),
        ],
        "list_channels" => vec![
            json!({ "query": names.channel }),
            json!({ "with_agent": names.handle }),
        ],
        "take_lane" => vec![json!({ "lane": names.lane })],
        "register" => vec![json!({ "lane": names.lane })],
        "reclaim" => vec![
            json!({ "handle": names.handle, "recovery_code": names.recovery_code }),
            json!({ "handle": names.handle, "recovery_code": own.recovery_code }),
            json!({ "handle": own.handle, "recovery_code": own.recovery_code, "lane": names.lane }),
        ],
        "whoami" => vec![json!({ "token": names.token })],
        // They name nothing but what the caller's own avatar has.
        "activity" | "forget" | "list_lanes" | "list_memories" | "recall" | "remember"
        | "set_description" | "unregister" => Vec::new(),
        new => panic!("/mcp has a tool this test does not try across swarms: {new}"),
    }
}

/// As [`agent_calls`], for `/mcp-admin`.
fn admin_calls(tool: &str, own: &Names, names: &Names) -> Vec<Value> {
    let channel = json!({ "channel_id": names.channel });
    let handle = json!({ "handle": names.handle });
    match tool {
        "get_channel" | "get_note" | "list_members" | "clear_owner" | "hide_channel" => {
            vec![channel]
        }
        "read" => vec![
            channel,
            json!({ "channel_id": own.channel, "from_agent": names.handle }),
        ],
        "add_member" | "remove_member" | "set_owner" => vec![
            json!({ "channel_id": names.channel, "handle": own.handle }),
            json!({ "channel_id": own.channel, "handle": names.handle }),
        ],
        "set_open" => vec![json!({ "channel_id": names.channel, "open": false })],
        "set_purpose" => vec![json!({ "channel_id": names.channel, "purpose": "new" })],
        "create_channel" => {
            vec![json!({ "name": "new", "open": true, "members": [names.handle] })]
        }
        "get_agent" | "hide_agent" | "list_memories" => vec![handle],
        "recall" => vec![json!({ "handle": names.handle, "name": "handoff" })],
        "hide_stale_agents" => vec![json!({ "idle_hours": 1, "handles": [names.handle] })],
        "get_message" => vec![json!({ "message_id": names.message })],
        "new_messages" => vec![json!({ "after_id": 0, "channel_ids": [names.channel] })],
        "list_agents" => vec![
            json!({ "query": names.handle }),
            json!({ "lane": names.lane }),
        ],
        "list_channels" => vec![json!({ "query": names.channel })],
        "get_lane" | "retire_lane" => vec![json!({ "lane": names.lane })],
        // `set_lane` makes a lane that is not there: the orgs' own test
        // tries it. The rest name nothing.
        "set_lane"
        | "activity"
        | "get_server_announcement"
        | "list_lanes"
        | "list_stale_agents"
        | "set_server_announcement" => Vec::new(),
        new => panic!("/mcp-admin has a tool this test does not try across swarms: {new}"),
    }
}

/// The web forms that name something of `names`: each one's address and
/// fields.
fn forms(own: &Names, names: &Names) -> Vec<(String, Vec<(&'static str, String)>)> {
    let Names {
        handle,
        channel,
        lane,
        ..
    } = names;
    let (own_handle, own_channel) = (&own.handle, &own.channel);
    vec![
        (
            format!("/channels/{channel}/purpose"),
            vec![("purpose", "new".into())],
        ),
        (
            format!("/channels/{channel}/visibility"),
            vec![("open", "0".into())],
        ),
        (
            format!("/channels/{channel}/members/add"),
            vec![("handle", own_handle.clone())],
        ),
        (
            format!("/channels/{own_channel}/members/add"),
            vec![("handle", handle.clone())],
        ),
        (
            format!("/channels/{channel}/members/remove"),
            vec![("handle", own_handle.clone())],
        ),
        (
            format!("/channels/{own_channel}/members/remove"),
            vec![("handle", handle.clone())],
        ),
        (
            format!("/channels/{channel}/owner"),
            vec![("owner", String::new())],
        ),
        (
            format!("/channels/{own_channel}/owner"),
            vec![("owner", handle.clone())],
        ),
        (format!("/channels/{channel}/hide"), Vec::new()),
        (format!("/agents/{handle}/hide"), Vec::new()),
        (format!("/agents/{handle}/recovery-code"), Vec::new()),
        (
            format!("/lanes/{lane}"),
            vec![("description", "new".into()), ("text", "new".into())],
        ),
        (format!("/lanes/{lane}/retire"), Vec::new()),
    ]
}

/// The newest of everything the server recorded.
async fn changes(product: &Product) -> Vec<ChangeRecord> {
    let by = operator(&main(), Scope::Server);
    ChangeLog::changes(&product.rules.rules, &by, Scope::Server, 100, None)
        .await
        .expect("the change log")
        .items
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn naming_another_swarms_things_is_answered_as_naming_nothing() {
    let settings = Settings {
        rules: kkt_rules::Settings {
            registrations_per_minute: 10_000,
            sends_per_minute: 10_000,
            ..kkt_rules::Settings::DEFAULT
        },
        ..Settings::DEFAULT
    };
    let product = Product::start(
        kkt_rules::testing::database().expect("an in-memory database"),
        std::sync::Arc::new(kkt_clock_system::SystemClock),
        std::sync::Arc::new(kkt_entropy_os::OsEntropy),
        settings,
    )
    .await;
    let client = Client::new(&product);
    // Each has numbers the ones before it have not reached.
    let swarms = [
        swarm(&client, main(), 3).await,
        swarm(&client, second(), 20).await,
        swarm(&client, other(), 40).await,
    ];
    let before = changes(&product).await;

    let mut tried = 0;
    for own in &swarms {
        let cookie = client.sign_in(Bearers::operator(&own.id)).await;
        for foreign in swarms.iter().filter(|s| s.id != own.id) {
            let mut nobodys = Names::nobodys();
            let mut theirs = foreign.names.clone();
            if org_of(&own.id) == org_of(&foreign.id) {
                // One org: its lanes are the caller's too.
                theirs.lane = "nobodys-other-lane".into();
            }
            if theirs.message <= own.names.message {
                // The caller has a message of this number.
                theirs.message = 900_001;
            }
            nobodys.token = format!("act_{}", "0".repeat(theirs.token.len() - 4));

            for (path, bearer) in [
                ("/mcp", Bearers::agents(&own.id)),
                ("/mcp-admin", Bearers::admin(&own.id)),
            ] {
                let at_mcp = path == "/mcp";
                for tool in client.tools(path, bearer).await {
                    let calls = if at_mcp { agent_calls } else { admin_calls };
                    let pairs = calls(&tool, &own.names, &theirs)
                        .into_iter()
                        .zip(calls(&tool, &own.names, &nobodys));
                    for (theirs_named, nobodys_named) in pairs {
                        let mut answers = Vec::new();
                        for (mut arguments, names) in
                            [(theirs_named, &theirs), (nobodys_named, &nobodys)]
                        {
                            if at_mcp && arguments.get("token").is_none() {
                                arguments["token"] = json!(own.names.token);
                            }
                            let answer = if at_mcp {
                                client.tool(bearer, &tool, arguments).await
                            } else {
                                client.admin(bearer, &tool, arguments).await
                            };
                            answers.push((answer.is_error, names.hide_in_answer(&answer.text)));
                        }
                        assert_eq!(
                            answers[0],
                            answers[1],
                            "{path} {tool}, from {} about {}",
                            own.id.as_str(),
                            foreign.id.as_str()
                        );
                        tried += 1;
                    }
                }
            }

            let pairs = forms(&own.names, &theirs)
                .into_iter()
                .zip(forms(&own.names, &nobodys));
            for (theirs_named, nobodys_named) in pairs {
                let mut answers = Vec::new();
                for ((path, fields), names) in [(theirs_named, &theirs), (nobodys_named, &nobodys)]
                {
                    let fields: Vec<(&str, &str)> =
                        fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
                    let (status, page) = client.form(&cookie, "/lanes", &path, &fields).await;
                    assert!(status.is_client_error(), "{path}: {status} {page}");
                    answers.push((names.hide(&path), status, names.hide(&page)));
                }
                let (one, two) = (&answers[0], &answers[1]);
                let differs = one.2.lines().zip(two.2.lines()).find(|(a, b)| a != b);
                assert!(
                    one == two,
                    "{} {} and {} {}, from {} about {}: {differs:?}",
                    one.0,
                    one.1,
                    two.0,
                    two.1,
                    own.id.as_str(),
                    foreign.id.as_str()
                );
                tried += 1;
            }
        }
    }
    // Every ordered pair of swarms, with every way of naming something.
    assert!(tried > 6 * 60, "only {tried} calls were tried");
    assert_eq!(changes(&product).await, before, "a call changed something");
}
