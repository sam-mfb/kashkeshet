//! `kkt watch` in a swarm that is not the server's first. Each swarm numbers
//! its messages from 1, so the place a watch keeps is a number in its own
//! swarm: it must resume from there, however far another swarm has gone.

#[expect(
    dead_code,
    reason = "a shared helper: each test binary uses a different subset"
)]
mod client;

use client::Client;
use kkt_agent_client::{Address, Servers, Watched};
use kkt_agent_client_mcp::Mcp;
use kkt_api_agent::SwarmId;
use kkt_clock_system::SystemClock;
use kkt_fake_product::{Bearers, Product, Settings, main, second};
use kkt_watch::{Options, Outcome, Place, PlaceError, Report, ReportError};
use serde_json::json;
use std::cell::Cell;
use std::sync::Arc;
use std::time::Duration;

/// A place kept in memory.
#[derive(Default)]
struct Kept(Cell<Option<i64>>);

impl Place for Kept {
    fn load(&self) -> Result<Option<i64>, PlaceError> {
        Ok(self.0.get())
    }

    fn save(&self, id: i64) -> Result<(), PlaceError> {
        self.0.set(Some(id));
        Ok(())
    }
}

#[derive(Default)]
struct Lines(Vec<String>);

impl Report for Lines {
    fn message(&mut self, line: &str) -> Result<(), ReportError> {
        self.0.push(line.into());
        Ok(())
    }

    fn note(&mut self, _text: &str) {}
}

/// An agent of `swarm`, in a channel of its own.
struct Sender<'a> {
    client: &'a Client,
    swarm: SwarmId,
    token: String,
    channel: String,
}

impl<'a> Sender<'a> {
    async fn new(client: &'a Client, swarm: SwarmId) -> Sender<'a> {
        let token = register(client, &swarm).await;
        let new = json!({ "token": token, "name": "room", "open": true, "format": "json" });
        let channel = client
            .tool(Bearers::agents(&swarm), "create_channel", new)
            .await
            .json();
        Sender {
            client,
            swarm,
            token,
            channel: channel["id"].as_str().expect("a channel").into(),
        }
    }

    /// Sends `body`, and gives the message's ID.
    async fn send(&self, body: &str) -> i64 {
        let message = json!({
            "token": self.token, "channel_id": self.channel, "body": body, "format": "json"
        });
        let sent = self
            .client
            .tool(Bearers::agents(&self.swarm), "send", message)
            .await;
        sent.json()["message_id"].as_i64().expect("an ID")
    }
}

async fn register(client: &Client, swarm: &SwarmId) -> String {
    let registered = client
        .tool(
            Bearers::agents(swarm),
            "register",
            json!({ "format": "json" }),
        )
        .await
        .json();
    registered["token"].as_str().expect("a token").into()
}

/// Watches once from `place`: how it ended, and the lines it printed.
async fn once(server: &dyn Watched, place: &Kept, timeout: Duration) -> (Outcome, Vec<String>) {
    let mut lines = Lines::default();
    let options = Options {
        channels: None,
        channel_names: Vec::new(),
        mentions: false,
        after_id: None,
        once: true,
        timeout: Some(timeout),
        full: true,
    };
    let settings = kkt_watch::Settings::DEFAULT;
    let outcome = kkt_watch::run(
        server,
        &SystemClock,
        settings,
        Some(place),
        &mut lines,
        &options,
    )
    .await
    .expect("the watch");
    (outcome, lines.0)
}

#[tokio::test]
async fn a_watch_in_a_second_swarm_resumes_from_its_own_place() {
    let product = Product::start(
        kkt_rules::testing::database().expect("an in-memory database"),
        Arc::new(SystemClock),
        Arc::new(kkt_entropy_os::OsEntropy),
        Settings::DEFAULT,
    )
    .await;
    let client = Client::new(&product);
    let busy = Sender::new(&client, main()).await;
    let quiet = Sender::new(&client, second()).await;
    let watcher = register(&client, &second()).await;
    let join = json!({ "token": watcher, "channel_id": quiet.channel });
    let joined = client
        .tool(Bearers::agents(&second()), "join_channel", join)
        .await;
    assert!(!joined.is_error, "{}", joined.text);

    let address = Address {
        url: product.url("/mcp"),
        key: Some(Bearers::agents(&second()).into()),
        key_name: None,
    };
    let server = Mcp.agent(address, watcher);
    let (soon, long) = (Duration::from_secs(2), Duration::from_secs(60));
    let place = Kept::default();

    // It starts after what is there, in its own swarm's numbers.
    let before = quiet.send("before").await;
    for i in 0..10 {
        busy.send(&format!("busy {i}")).await;
    }
    let nothing = (Outcome::TimedOut, Vec::new());
    assert_eq!(once(&*server, &place, soon).await, nothing);
    assert_eq!(place.0.get(), Some(before));

    // The other swarm's numbers pass its own, and it misses nothing.
    let first = quiet.send("first").await;
    assert_eq!(first, before + 1, "the swarm counts its own messages");
    let furthest = busy.send("busy again").await;
    assert!(furthest > first, "{furthest} is past {first}");
    let (outcome, lines) = once(&*server, &place, long).await;
    assert_eq!((outcome, lines.len()), (Outcome::Received, 1), "{lines:?}");
    assert!(lines[0].contains("first"), "{lines:?}");
    assert_eq!(place.0.get(), Some(first));

    // Resuming prints only what is new since, once.
    let next = quiet.send("second").await;
    let (outcome, lines) = once(&*server, &place, long).await;
    assert_eq!((outcome, lines.len()), (Outcome::Received, 1), "{lines:?}");
    assert!(lines[0].contains("second"), "{lines:?}");
    assert_eq!(place.0.get(), Some(next));
    busy.send("busy still").await;
    assert_eq!(once(&*server, &place, soon).await, nothing);
    assert_eq!(place.0.get(), Some(next));
}
