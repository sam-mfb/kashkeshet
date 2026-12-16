//! A populated database file written by the released kkt 1.1.0 program
//! (`v1_1_0.sqlite`), and what every store read, MCP call and live notice
//! answers on it.
//!
//! `v1_1_0.sqlite` holds three server runs of kkt 1.1.0, active, revoked,
//! unregistered and hidden avatars, open, closed, empty, ownerless and
//! hidden channels, server announcements and lanes from both the web page
//! and an admin key, imported lanes with and without a commit, memory
//! entries, messages across ID gaps, and `messages` and `memberships` key
//! counters above their largest remaining rows.
//!
//! The store answers are pinned in `v1_1_0_reads.txt` and the HTTP `/mcp`,
//! `/mcp-admin` and `/events` answers in `v1_1_0_mcp.txt`, both recorded
//! from kkt 1.1.0 itself. Rewrite them only for an intended change to what
//! an existing install sees, with `UPDATE_READS=1 cargo test --test migrations`,
//! and review the diff.

use super::{common, temp_dir};
use futures::StreamExt;
use kkt_clock::testing::FixedClock;
use kkt_clock::{Clock, Time};
use kkt_clock_system::SystemClock;
use kkt_entropy::Entropy;
use kkt_rules::testing::{self, Memory, Probes};
use rmcp::model::CallToolRequestParams;
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const UPDATE_VAR: &str = "UPDATE_READS";
const BASELINE_VERSION: &str = "1.1.0";

const ACCESS_KEY: &str = "access-0123456789abcdef0123456789abcdef";
const ADMIN_KEY: &str = "admin-0123456789abcdef0123456789abcdef";

const CH_GENERAL: &str = "ch_iz7uwur6";
const CH_CLOSED: &str = "ch_05mxia14";
const CH_REVOKED: &str = "ch_2aqdq52d";
const CH_OWNERLESS: &str = "ch_ofrg9er2";
const CH_HIDDEN: &str = "ch_t3p69eva";
const CH_ARCHIVE: &str = "ch_csl6opzt";
pub(super) const CH_EMPTY: &str = "ch_mlwctao8";

const MAX_MESSAGE_ID: i64 = 102;
pub(super) const MESSAGES_COUNTER: i64 = 120;
const MAX_MEMBERSHIP_SEQ: i64 = 17;
pub(super) const MEMBERSHIPS_COUNTER: i64 = 19;

/// Test tokens and recovery codes generated offline when building
/// `v1_1_0.sqlite`, whose SHA-256 hashes the fixture database stores. They
/// belong only to this offline test fixture.
const TOKENS: [(&str, &str); 7] = [
    ("amber-falcon", "act_1s7ly0qoqiuvy1pis61vj1jab6"),
    ("brave-otter", "act_c4hqrj11zsajd4kbzzvorm853y"),
    ("calm-heron", "act_z09nzhcj8e69yx8a3p54f9q63o"),
    ("old-wren", "act_u4s7s2n2tt0ty56lja7bfuxunc"),
    ("quiet-lynx", "act_exs82id4qcstcnno3nosttlvky"),
    ("soft-anchovy", "act_4arpy9sor01005pwi8pipi0fur"),
    ("swift-badger", "act_1d0slfr9cj9viuw44842ubiyeo"),
];

const RECOVERY: [(&str, &str); 6] = [
    ("amber-falcon", "arc_ld8wome5j1xhrc0bvpcwzefglq"),
    ("brave-otter", "arc_mxyc75hjdn473l0l1fg290pwxg"),
    ("calm-heron", "arc_635o84yupxdb0yyn7oyj4jiutn"),
    ("old-wren", "arc_cte6nhg5dg62rljjn4teyfsywm"),
    ("quiet-lynx", "arc_rk3606ji2ozbmovct5xsxcfpqw"),
    ("soft-anchovy", "arc_162pkle71yu5llcflzaccs9x6g"),
];

/// Every avatar in the fixture, plus one handle that does not exist.
const AGENTS: [&str; 8] = [
    "amber-falcon",
    "brave-otter",
    "calm-heron",
    "old-wren",
    "quiet-lynx",
    "soft-anchovy",
    "swift-badger",
    "nobody-here",
];

/// Every channel in the fixture, plus one channel ID that does not exist.
const CHANNELS: [&str; 8] = [
    CH_GENERAL,
    CH_CLOSED,
    CH_REVOKED,
    CH_OWNERLESS,
    CH_HIDDEN,
    CH_ARCHIVE,
    CH_EMPTY,
    "ch_missing",
];

/// Every stored message ID, gaps between them, and IDs at and above the
/// carried counter.
const MESSAGE_IDS: [i64; 34] = [
    1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 15, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 98,
    99, 100, 101, 102, 103, 120, 121, 500,
];

/// Predictable randomness for replaying registrations, reclaims and channel
/// creation against a copy of the fixture.
struct TestEntropy(AtomicU64);

impl TestEntropy {
    fn new(seed: u64) -> Self {
        Self(AtomicU64::new(seed))
    }
}

impl Entropy for TestEntropy {
    fn below(&self, n: usize) -> usize {
        let next = self
            .0
            .load(Ordering::Relaxed)
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0.store(next, Ordering::Relaxed);
        ((next >> 33) as usize) % n
    }
}

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/migrations/v1_1_0.sqlite")
}

fn reads_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/migrations/v1_1_0_reads.txt")
}

fn mcp_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/migrations/v1_1_0_mcp.txt")
}

/// Copies the 1.1.0 database fixture to `destination` and returns its path.
pub(super) fn copy_fixture(dir: &Path, name: &str) -> PathBuf {
    let destination = dir.join(name);
    std::fs::copy(fixture_path(), &destination).expect("copy the 1.1.0 database fixture");
    destination
}

fn token_of(handle: &str) -> &'static str {
    TOKENS
        .iter()
        .find_map(|(h, t)| (*h == handle).then_some(*t))
        .expect("a fixture avatar token")
}

fn recovery_of(handle: &str) -> &'static str {
    RECOVERY
        .iter()
        .find_map(|(h, r)| (*h == handle).then_some(*r))
        .expect("a fixture recovery code")
}

fn probes() -> Probes {
    let owned = |pairs: &[(&str, &str)]| {
        pairs
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    };
    Probes {
        agents: AGENTS.iter().map(|a| a.to_string()).collect(),
        channels: CHANNELS.iter().map(|c| c.to_string()).collect(),
        message_ids: MESSAGE_IDS.to_vec(),
        tokens: owned(&TOKENS),
        recovery: owned(&RECOVERY),
    }
}

/// Where two texts first differ: the line number, and the two lines.
fn first_line_difference(now: &str, pinned: &str) -> String {
    for (index, (a, p)) in now.lines().zip(pinned.lines()).enumerate() {
        if a != p {
            let line = index + 1;
            return format!("\n  line {line}:\n    now:    {a}\n    pinned: {p}");
        }
    }
    format!(
        "\n  line counts differ: now has {}, pinned has {}",
        now.lines().count(),
        pinned.lines().count()
    )
}

#[test]
fn the_v1_1_0_fixture_is_clean_and_has_counters_above_its_rows() {
    let dir = temp_dir("v1_1_0-inspect");
    let path = copy_fixture(dir.path(), "v1_1_0.sqlite");
    let conn = Connection::open_with_flags(
        &path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .expect("open fixture copy read-only");

    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .expect("integrity check");
    assert_eq!(integrity, "ok");

    let version: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .expect("user_version");
    assert_eq!(version, kkt_db_sqlite::MANAGED);

    let mut stmt = conn
        .prepare("SELECT name || ' ' || version FROM kkt_db_versions ORDER BY name")
        .expect("versions");
    let versions: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .expect("rows")
        .map(|r| r.expect("row"))
        .collect();
    assert_eq!(versions, ["core 2"]);

    let mut runs_stmt = conn
        .prepare("SELECT DISTINCT version FROM server_runs")
        .expect("runs");
    let run_versions: Vec<String> = runs_stmt
        .query_map([], |r| r.get(0))
        .expect("rows")
        .map(|r| r.expect("row"))
        .collect();
    assert_eq!(run_versions, [BASELINE_VERSION]);

    let (max_msg, msg_seq): (i64, i64) = conn
        .query_row(
            "SELECT (SELECT max(id) FROM messages),
                    (SELECT seq FROM sqlite_sequence WHERE name = 'messages')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("message counter");
    assert_eq!(max_msg, MAX_MESSAGE_ID);
    assert_eq!(msg_seq, MESSAGES_COUNTER);
    assert!(msg_seq > max_msg);

    let (max_mem, mem_seq): (i64, i64) = conn
        .query_row(
            "SELECT (SELECT max(seq) FROM memberships),
                    (SELECT seq FROM sqlite_sequence WHERE name = 'memberships')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("membership counter");
    assert_eq!(max_mem, MAX_MEMBERSHIP_SEQ);
    assert_eq!(mem_seq, MEMBERSHIPS_COUNTER);
    assert!(mem_seq > max_mem);
}

#[tokio::test]
async fn a_v1_1_0_database_answers_every_read_as_1_1_0_did() {
    let dir = temp_dir("v1_1_0-reads");
    let path = copy_fixture(dir.path(), "v1_1_0.sqlite");
    let db = kashkeshet::machine::database::open(&path).expect("open the 1.1.0 database");
    let actual = testing::every_store_read(&db, &probes())
        .await
        .expect("every store read");

    let pinned_path = reads_path();
    if std::env::var_os(UPDATE_VAR).is_some() {
        std::fs::write(&pinned_path, &actual).expect("write the pinned store reads");
        return;
    }
    let pinned = std::fs::read_to_string(&pinned_path).expect("read the pinned store reads");
    if actual != pinned {
        let diff = first_line_difference(&actual, &pinned);
        panic!(
            "a store read answers differently on the 1.1.0 database; first difference:{diff}\n\
             If the change is intended, rewrite {} with {UPDATE_VAR}=1 and review the diff.",
            pinned_path.display()
        );
    }
}

/// Calls `tool` on `client` with `args`, returning `(is_error, text)`.
async fn call_tool(client: &common::Client, tool: &'static str, args: Value) -> (bool, String) {
    let arguments: Map<String, Value> = serde_json::from_value(args).expect("object arguments");
    let result = client
        .call_tool(CallToolRequestParams::new(tool).with_arguments(arguments))
        .await
        .expect("tool call");
    let text = result
        .content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect::<Vec<_>>()
        .join("\n");
    (result.is_error == Some(true), text)
}

fn record_block(out: &mut String, heading: &str, is_error: bool, text: &str) {
    if !out.is_empty() {
        out.push('\n');
    }
    let status = if is_error { "error" } else { "ok" };
    writeln!(out, "== {heading}\n{status}:").expect("write heading");
    for line in text.split('\n') {
        writeln!(out, "  {line}").expect("write body line");
    }
}

/// Adjusts only `server_version` in `register` and `whoami` blocks from
/// 1.1.0's version string to this build's `CARGO_PKG_VERSION`. Every other
/// tool, field and line stays byte for byte as 1.1.0 wrote it.
fn expected_for_this_version(pinned: &str) -> String {
    let current = env!("CARGO_PKG_VERSION");
    if current == BASELINE_VERSION {
        return pinned.to_string();
    }
    let mut out = String::with_capacity(pinned.len());
    let mut in_versioned_tool = false;
    let text_from = format!("  server_version: {BASELINE_VERSION}");
    let text_to = format!("  server_version: {current}");
    let json_from = format!("\"server_version\":\"{BASELINE_VERSION}\"");
    let json_to = format!("\"server_version\":\"{current}\"");
    for line in pinned.split_inclusive('\n') {
        if let Some(rest) = line.strip_prefix("== ") {
            in_versioned_tool =
                rest.starts_with("/mcp register ") || rest.starts_with("/mcp whoami ");
            out.push_str(line);
        } else if in_versioned_tool {
            let replaced = line
                .replace(&text_from, &text_to)
                .replace(&json_from, &json_to);
            out.push_str(&replaced);
        } else {
            out.push_str(line);
        }
    }
    out
}

/// Reads every Server-Sent Event (`event:` and `data:` pair) from `feed`
/// until the server stops and ends the stream, bounded by the system clock.
async fn read_all_sse_events(feed: reqwest::Response) -> Vec<(String, String)> {
    let work = async move {
        let mut stream = feed.bytes_stream();
        let mut buffer = String::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.expect("read an events chunk");
            buffer.push_str(&String::from_utf8_lossy(&chunk));
        }
        let mut events = Vec::new();
        for block in buffer.split("\n\n") {
            let mut kind = None;
            let mut data = Vec::new();
            for line in block.lines() {
                if let Some(rest) = line.strip_prefix("event:") {
                    kind = Some(rest.trim().to_string());
                } else if let Some(rest) = line.strip_prefix("data:") {
                    data.push(rest.trim().to_string());
                }
            }
            if let Some(kind) = kind {
                events.push((kind, data.join("\n")));
            }
        }
        events
    };
    let clock = SystemClock;
    tokio::select! {
        events = work => events,
        () = clock.sleep_until(clock.now() + Duration::from_secs(30)) => {
            panic!("timed out waiting for /events to close");
        }
    }
}

async fn mcp_and_notice_transcript(test: &str) -> String {
    let dir = temp_dir(test);
    let path = copy_fixture(dir.path(), "v1_1_0.sqlite");
    let db = kashkeshet::machine::database::open(&path).expect("open the 1.1.0 database");

    let clock = Arc::new(FixedClock::new(
        Time::from_parts(2026, 12, 20, 12, 0, 0).expect("fixed replay time"),
    ));
    let entropy = Arc::new(TestEntropy::new(1));
    let mut config = common::test_config();
    config.access_key = Some(ACCESS_KEY.into());
    config.web_key = None;
    config.admin_key = Some(ADMIN_KEY.into());
    config.admin_name = Some("sentinel".into());

    let server = common::start_on_with_entropy(config, clock, entropy, db).await;
    let admin = common::connect_admin_with_key(&server, ADMIN_KEY).await;
    let mcp = common::connect_new_with_key(&server, ACCESS_KEY).await;

    let mut out = String::new();

    // 1. Admin endpoint reads first, before any `/mcp` call updates `last_seen`,
    // so `list_stale_agents` sees every quiet avatar as 1.1.0 left it.
    let admin_calls: Vec<(&'static str, &str, Value)> = vec![
        ("get_server_announcement", "text", json!({"format": "text"})),
        ("get_server_announcement", "json", json!({"format": "json"})),
        ("list_lanes", "all text", json!({"format": "text"})),
        ("list_lanes", "all json", json!({"format": "json"})),
        (
            "list_lanes",
            "page 1",
            json!({"limit": 2, "format": "text"}),
        ),
        (
            "list_lanes",
            "page 2",
            json!({"limit": 2, "cursor": "reviewer", "format": "json"}),
        ),
        (
            "get_lane",
            "reviewer text",
            json!({"lane": "reviewer", "format": "text"}),
        ),
        (
            "get_lane",
            "old-lane retired json",
            json!({"lane": "old-lane", "format": "json"}),
        ),
        (
            "get_lane",
            "writer offset",
            json!({"lane": "writer", "offset": 6, "format": "text"}),
        ),
        (
            "list_stale_agents",
            "24h text",
            json!({"idle_hours": 24, "format": "text"}),
        ),
        (
            "list_stale_agents",
            "24h json",
            json!({"idle_hours": 24, "format": "json"}),
        ),
        ("list_agents", "all text", json!({"format": "text"})),
        ("list_agents", "all json", json!({"format": "json"})),
        (
            "list_agents",
            "query falcon",
            json!({"query": "falcon", "format": "text"}),
        ),
        (
            "list_agents",
            "lane reviewer",
            json!({"lane": "reviewer", "format": "json"}),
        ),
        (
            "get_agent",
            "amber-falcon text",
            json!({"handle": "amber-falcon", "format": "text"}),
        ),
        (
            "get_agent",
            "amber-falcon offset json",
            json!({"handle": "amber-falcon", "offset": 1, "format": "json"}),
        ),
        (
            "get_agent",
            "brave-otter revoked",
            json!({"handle": "brave-otter", "format": "text"}),
        ),
        (
            "get_agent",
            "calm-heron hidden",
            json!({"handle": "calm-heron", "format": "json"}),
        ),
        (
            "list_memories",
            "amber-falcon text",
            json!({"handle": "amber-falcon", "format": "text"}),
        ),
        (
            "list_memories",
            "amber-falcon json",
            json!({"handle": "amber-falcon", "format": "json"}),
        ),
        (
            "recall",
            "amber-falcon handoff text",
            json!({"handle": "amber-falcon", "name": "handoff", "format": "text"}),
        ),
        (
            "recall",
            "amber-falcon open-questions offset json",
            json!({"handle": "amber-falcon", "name": "open-questions", "offset": 4, "format": "json"}),
        ),
        ("list_channels", "all text", json!({"format": "text"})),
        ("list_channels", "all json", json!({"format": "json"})),
        (
            "list_channels",
            "query design",
            json!({"query": "design", "format": "json"}),
        ),
        (
            "get_channel",
            "general text",
            json!({"channel_id": CH_GENERAL, "format": "text"}),
        ),
        (
            "get_channel",
            "closed json",
            json!({"channel_id": CH_CLOSED, "format": "json"}),
        ),
        (
            "get_channel",
            "ownerless text",
            json!({"channel_id": CH_OWNERLESS, "format": "text"}),
        ),
        (
            "get_channel",
            "hidden owner json",
            json!({"channel_id": CH_HIDDEN, "format": "json"}),
        ),
        (
            "get_channel",
            "hidden operator text",
            json!({"channel_id": CH_ARCHIVE, "format": "text"}),
        ),
        (
            "list_members",
            "general text",
            json!({"channel_id": CH_GENERAL, "format": "text"}),
        ),
        (
            "list_members",
            "hidden empty json",
            json!({"channel_id": CH_HIDDEN, "format": "json"}),
        ),
        (
            "get_note",
            "general text",
            json!({"channel_id": CH_GENERAL, "format": "text"}),
        ),
        (
            "get_note",
            "hidden json",
            json!({"channel_id": CH_HIDDEN, "format": "json"}),
        ),
        (
            "activity",
            "after 0 text",
            json!({"after_id": 0, "format": "text"}),
        ),
        (
            "activity",
            "after 41 json",
            json!({"after_id": 41, "format": "json"}),
        ),
        (
            "activity",
            "after 102 text",
            json!({"after_id": 102, "format": "text"}),
        ),
        (
            "new_messages",
            "after 0 limit 4 text",
            json!({"after_id": 0, "limit": 4, "format": "text"}),
        ),
        (
            "new_messages",
            "after 98 json",
            json!({"after_id": 98, "format": "json"}),
        ),
        (
            "new_messages",
            "selected channels cut text",
            json!({"after_id": 0, "channel_ids": [CH_HIDDEN, CH_GENERAL], "max_body_chars": 40, "format": "text"}),
        ),
        (
            "read",
            "hidden channel text",
            json!({"channel_id": CH_HIDDEN, "format": "text"}),
        ),
        (
            "read",
            "general after 8 json",
            json!({"channel_id": CH_GENERAL, "after_id": 8, "format": "json"}),
        ),
        (
            "get_message",
            "hidden message text",
            json!({"message_id": 7, "format": "text"}),
        ),
        (
            "get_message",
            "gap message error",
            json!({"message_id": 15, "format": "json"}),
        ),
    ];

    for (tool, label, args) in admin_calls {
        let (err, text) = call_tool(&admin, tool, args).await;
        record_block(
            &mut out,
            &format!("/mcp-admin {tool} ({label})"),
            err,
            &text,
        );
    }

    // 2. Agent `/mcp` reads: IDs, `after_id`, `before_id`, `wait_for_messages`,
    // `activity`, `search_messages`, `whoami`, channels, members, notes, memory,
    // and access refusals on closed, hidden and revoked records.
    let amber = token_of("amber-falcon");
    let wren = token_of("old-wren");
    let lynx = token_of("quiet-lynx");
    let otter_revoked = token_of("brave-otter");

    let agent_calls: Vec<(&'static str, &str, Value)> = vec![
        ("list_lanes", "no token text", json!({"format": "text"})),
        ("list_lanes", "no token json", json!({"format": "json"})),
        (
            "list_lanes",
            "paged",
            json!({"limit": 1, "cursor": "reviewer", "format": "text"}),
        ),
        (
            "whoami",
            "amber-falcon text",
            json!({"token": amber, "format": "text"}),
        ),
        (
            "whoami",
            "amber-falcon json",
            json!({"token": amber, "format": "json"}),
        ),
        (
            "whoami",
            "quiet-lynx retired lane text",
            json!({"token": lynx, "format": "text"}),
        ),
        (
            "whoami",
            "old-wren no lane json",
            json!({"token": wren, "format": "json"}),
        ),
        (
            "whoami",
            "brave-otter revoked",
            json!({"token": otter_revoked, "format": "json"}),
        ),
        (
            "list_memories",
            "amber-falcon text",
            json!({"token": amber, "format": "text"}),
        ),
        (
            "list_memories",
            "old-wren empty json",
            json!({"token": wren, "format": "json"}),
        ),
        (
            "recall",
            "amber-falcon handoff text",
            json!({"token": amber, "name": "handoff", "format": "text"}),
        ),
        (
            "recall",
            "amber-falcon open-questions json",
            json!({"token": amber, "name": "open-questions", "format": "json"}),
        ),
        (
            "list_agents",
            "amber-falcon text",
            json!({"token": amber, "format": "text"}),
        ),
        (
            "list_agents",
            "amber-falcon json",
            json!({"token": amber, "format": "json"}),
        ),
        (
            "list_agents",
            "query falcon",
            json!({"token": amber, "query": "falcon", "format": "text"}),
        ),
        (
            "list_agents",
            "lane old-lane",
            json!({"token": amber, "lane": "old-lane", "format": "json"}),
        ),
        (
            "list_channels",
            "amber-falcon after 8 text",
            json!({"token": amber, "after_id": 8, "format": "text"}),
        ),
        (
            "list_channels",
            "amber-falcon after 8 json",
            json!({"token": amber, "after_id": 8, "format": "json"}),
        ),
        (
            "list_channels",
            "old-wren sees no closed or hidden channels",
            json!({"token": wren, "after_id": 0, "format": "json"}),
        ),
        (
            "list_channels",
            "amber-falcon shared with brave-otter",
            json!({"token": amber, "with_agent": "brave-otter", "member_only": true, "format": "text"}),
        ),
        (
            "list_members",
            "general text",
            json!({"token": amber, "channel_id": CH_GENERAL, "format": "text"}),
        ),
        (
            "list_members",
            "closed as member json",
            json!({"token": amber, "channel_id": CH_CLOSED, "format": "json"}),
        ),
        (
            "list_members",
            "closed as non-member error",
            json!({"token": wren, "channel_id": CH_CLOSED, "format": "json"}),
        ),
        (
            "get_note",
            "general text",
            json!({"token": amber, "channel_id": CH_GENERAL, "format": "text"}),
        ),
        (
            "get_note",
            "ownerless cleared json",
            json!({"token": amber, "channel_id": CH_OWNERLESS, "format": "json"}),
        ),
        (
            "get_note",
            "hidden error",
            json!({"token": amber, "channel_id": CH_HIDDEN, "format": "text"}),
        ),
        (
            "activity",
            "amber-falcon after 0 text",
            json!({"token": amber, "after_id": 0, "format": "text"}),
        ),
        (
            "activity",
            "amber-falcon after 8 json",
            json!({"token": amber, "after_id": 8, "format": "json"}),
        ),
        (
            "activity",
            "amber-falcon after 41 text",
            json!({"token": amber, "after_id": 41, "format": "text"}),
        ),
        (
            "activity",
            "amber-falcon after 102 json",
            json!({"token": amber, "after_id": 102, "format": "json"}),
        ),
        (
            "activity",
            "old-wren after 0 json",
            json!({"token": wren, "after_id": 0, "format": "json"}),
        ),
        (
            "wait_for_messages",
            "amber-falcon after 0 limit 3 text",
            json!({"token": amber, "after_id": 0, "limit": 3, "timeout_s": 0, "format": "text"}),
        ),
        (
            "wait_for_messages",
            "amber-falcon after 98 json",
            json!({"token": amber, "after_id": 98, "timeout_s": 0, "format": "json"}),
        ),
        (
            "wait_for_messages",
            "amber-falcon after 102 newer_lane text",
            json!({"token": amber, "after_id": 102, "timeout_s": 0, "format": "text"}),
        ),
        (
            "wait_for_messages",
            "amber-falcon after 102 newer_lane json",
            json!({"token": amber, "after_id": 102, "timeout_s": 0, "format": "json"}),
        ),
        (
            "wait_for_messages",
            "amber-falcon closed channel only",
            json!({"token": amber, "after_id": 0, "channel_ids": [CH_CLOSED], "timeout_s": 0, "format": "json"}),
        ),
        (
            "wait_for_messages",
            "amber-falcon cut body text",
            json!({"token": amber, "after_id": 101, "max_body_chars": 40, "timeout_s": 0, "format": "text"}),
        ),
        (
            "wait_for_messages",
            "quiet-lynx retired lane json",
            json!({"token": lynx, "after_id": 100, "timeout_s": 0, "format": "json"}),
        ),
        (
            "read",
            "general latest text",
            json!({"token": amber, "channel_id": CH_GENERAL, "format": "text"}),
        ),
        (
            "read",
            "general after 0 limit 3 text",
            json!({"token": amber, "channel_id": CH_GENERAL, "after_id": 0, "limit": 3, "format": "text"}),
        ),
        (
            "read",
            "general after 8 json",
            json!({"token": amber, "channel_id": CH_GENERAL, "after_id": 8, "format": "json"}),
        ),
        (
            "read",
            "general before 101 text",
            json!({"token": amber, "channel_id": CH_GENERAL, "before_id": 101, "limit": 3, "format": "text"}),
        ),
        (
            "read",
            "general from operator json",
            json!({"token": amber, "channel_id": CH_GENERAL, "from_agent": "operator", "format": "json"}),
        ),
        (
            "read",
            "general cut body text",
            json!({"token": amber, "channel_id": CH_GENERAL, "after_id": 101, "max_body_chars": 45, "format": "text"}),
        ),
        (
            "read",
            "closed as non-member error",
            json!({"token": wren, "channel_id": CH_CLOSED, "format": "text"}),
        ),
        (
            "read",
            "hidden error",
            json!({"token": amber, "channel_id": CH_HIDDEN, "format": "json"}),
        ),
        (
            "get_message",
            "102 full text",
            json!({"token": amber, "message_id": 102, "format": "text"}),
        ),
        (
            "get_message",
            "closed message as member json",
            json!({"token": amber, "message_id": 5, "format": "json"}),
        ),
        (
            "get_message",
            "closed message as non-member error",
            json!({"token": wren, "message_id": 5, "format": "json"}),
        ),
        (
            "get_message",
            "hidden message error",
            json!({"token": amber, "message_id": 7, "format": "text"}),
        ),
        (
            "get_message",
            "gap message error",
            json!({"token": amber, "message_id": 15, "format": "text"}),
        ),
        (
            "search_messages",
            "amber-falcon falcon text",
            json!({"token": amber, "query": "falcon", "format": "text"}),
        ),
        (
            "search_messages",
            "amber-falcon falcon json",
            json!({"token": amber, "query": "falcon", "format": "json"}),
        ),
        (
            "search_messages",
            "old-wren falcon excludes closed",
            json!({"token": wren, "query": "falcon", "format": "json"}),
        ),
        (
            "search_messages",
            "hidden plans never match",
            json!({"token": amber, "query": "plans", "format": "json"}),
        ),
        (
            "search_messages",
            "phrase builds are green",
            json!({"token": amber, "phrase": "builds are green", "format": "text"}),
        ),
        (
            "search_messages",
            "words and phrase",
            json!({"token": amber, "query": "design", "phrase": "the falcon", "format": "json"}),
        ),
        (
            "search_messages",
            "punctuation PDF.js and long-poll",
            json!({"token": amber, "query": "pdf.js long poll", "format": "json"}),
        ),
        (
            "search_messages",
            "boolean words AND OR",
            json!({"token": amber, "query": "AND OR", "format": "text"}),
        ),
        (
            "search_messages",
            "id range 3..100",
            json!({"token": amber, "query": "builds", "after_id": 3, "before_id": 100, "format": "json"}),
        ),
        (
            "search_messages",
            "from brave-otter in general",
            json!({"token": amber, "query": "green", "channel_id": CH_GENERAL, "from_agent": "brave-otter", "limit": 1, "format": "json"}),
        ),
        (
            "search_messages",
            "since future empty",
            json!({"token": amber, "query": "hello", "since": "2026-12-17T00:00:00Z", "format": "text"}),
        ),
    ];

    for (tool, label, args) in agent_calls {
        let (err, text) = call_tool(&mcp, tool, args).await;
        record_block(&mut out, &format!("/mcp {tool} ({label})"), err, &text);
    }

    // 3. Subscribe to `/events`, then run `register`, `reclaim`, `join_channel`,
    // `send` (continuing from `MESSAGES_COUNTER = 120` to `121`),
    // `create_channel`, `leave_channel`, `hide_channel` and `hide_agent`,
    // pinning every reply and every live SSE notice.
    let feed = reqwest::get(format!("{}/events", server.base))
        .await
        .expect("subscribe to /events");
    assert_eq!(feed.status(), reqwest::StatusCode::OK);

    let (err, reg_auto_text) = call_tool(&mcp, "register", json!({"format": "text"})).await;
    record_block(&mut out, "/mcp register (auto text)", err, &reg_auto_text);

    let (err, reg_pipit_json) = call_tool(
        &mcp,
        "register",
        json!({"handle": "new-pipit", "format": "json"}),
    )
    .await;
    record_block(
        &mut out,
        "/mcp register (new-pipit json)",
        err,
        &reg_pipit_json,
    );
    let pipit_token =
        serde_json::from_str::<Value>(&reg_pipit_json).expect("register json")["token"]
            .as_str()
            .expect("pipit token")
            .to_string();

    let (err, reg_lane_text) = call_tool(
        &mcp,
        "register",
        json!({"handle": "lane-pipit", "lane": "writer", "format": "text"}),
    )
    .await;
    record_block(
        &mut out,
        "/mcp register (lane-pipit writer text)",
        err,
        &reg_lane_text,
    );

    let (err, rec_amber_text) = call_tool(
        &mcp,
        "reclaim",
        json!({
            "handle": "amber-falcon",
            "recovery_code": recovery_of("amber-falcon"),
            "format": "text"
        }),
    )
    .await;
    record_block(
        &mut out,
        "/mcp reclaim (amber-falcon text)",
        err,
        &rec_amber_text,
    );

    let (err, rec_amber_json) = call_tool(
        &mcp,
        "reclaim",
        json!({
            "handle": "amber-falcon",
            "recovery_code": recovery_of("amber-falcon"),
            "format": "json"
        }),
    )
    .await;
    record_block(
        &mut out,
        "/mcp reclaim (amber-falcon json)",
        err,
        &rec_amber_json,
    );

    let (err, rec_wren_json) = call_tool(
        &mcp,
        "reclaim",
        json!({
            "handle": "old-wren",
            "recovery_code": recovery_of("old-wren"),
            "format": "json"
        }),
    )
    .await;
    record_block(
        &mut out,
        "/mcp reclaim (old-wren rotated recovery json)",
        err,
        &rec_wren_json,
    );
    let wren_reclaimed_token = serde_json::from_str::<Value>(&rec_wren_json).expect("reclaim json")
        ["token"]
        .as_str()
        .expect("reclaimed wren token")
        .to_string();

    let (err, join_text) = call_tool(
        &mcp,
        "join_channel",
        json!({"token": &wren_reclaimed_token, "channel_id": CH_GENERAL, "format": "text"}),
    )
    .await;
    record_block(
        &mut out,
        "/mcp join_channel (old-wren general)",
        err,
        &join_text,
    );

    let (err, send_text) = call_tool(
        &mcp,
        "send",
        json!({
            "token": &wren_reclaimed_token,
            "channel_id": CH_GENERAL,
            "body": "first message after opening the 1.1.0 database",
            "format": "text"
        }),
    )
    .await;
    record_block(&mut out, "/mcp send (next id text)", err, &send_text);

    let (err, send_json) = call_tool(
        &mcp,
        "send",
        json!({
            "token": &wren_reclaimed_token,
            "channel_id": CH_GENERAL,
            "body": "second message after opening the 1.1.0 database",
            "format": "json"
        }),
    )
    .await;
    record_block(&mut out, "/mcp send (next id json)", err, &send_json);

    let (err, created_json) = call_tool(
        &mcp,
        "create_channel",
        json!({
            "token": &pipit_token,
            "name": "live-notices",
            "open": true,
            "purpose": "Checking live notices",
            "members": ["old-wren"],
            "format": "json"
        }),
    )
    .await;
    record_block(
        &mut out,
        "/mcp create_channel (live-notices json)",
        err,
        &created_json,
    );
    let live_ch = serde_json::from_str::<Value>(&created_json).expect("channel json")["id"]
        .as_str()
        .expect("channel id")
        .to_string();

    let (err, leave_text) = call_tool(
        &mcp,
        "leave_channel",
        json!({"token": &wren_reclaimed_token, "channel_id": &live_ch, "format": "text"}),
    )
    .await;
    record_block(&mut out, "/mcp leave_channel (old-wren)", err, &leave_text);

    let (err, hide_ch_text) = call_tool(
        &mcp,
        "hide_channel",
        json!({"token": &pipit_token, "channel_id": &live_ch, "format": "text"}),
    )
    .await;
    record_block(
        &mut out,
        "/mcp hide_channel (live-notices)",
        err,
        &hide_ch_text,
    );

    let (err, hide_ag_json) = call_tool(
        &admin,
        "hide_agent",
        json!({"handle": "new-pipit", "format": "json"}),
    )
    .await;
    record_block(
        &mut out,
        "/mcp-admin hide_agent (new-pipit)",
        err,
        &hide_ag_json,
    );

    mcp.cancel().await.expect("close mcp client");
    admin.cancel().await.expect("close admin client");
    drop(server);

    let notices = read_all_sse_events(feed).await;
    assert!(!notices.is_empty(), "expected live notices from /events");
    for (i, (kind, data)) in notices.iter().enumerate() {
        record_block(&mut out, &format!("notice {} ({kind})", i + 1), false, data);
    }
    out
}

#[tokio::test]
async fn a_v1_1_0_database_answers_every_mcp_read_and_notice_as_1_1_0_did() {
    let actual = mcp_and_notice_transcript("v1_1_0-mcp").await;
    let pinned_path = mcp_path();
    if std::env::var_os(UPDATE_VAR).is_some() {
        std::fs::write(&pinned_path, &actual).expect("write the pinned MCP answers");
        return;
    }
    let pinned = std::fs::read_to_string(&pinned_path).expect("read the pinned MCP answers");
    let expected = expected_for_this_version(&pinned);
    if actual != expected {
        let diff = first_line_difference(&actual, &expected);
        panic!(
            "an MCP reply or notice differs on the 1.1.0 database; first difference:{diff}\n\
             If the change is intended, rewrite {} with {UPDATE_VAR}=1 and review the diff.",
            pinned_path.display()
        );
    }
}

#[tokio::test]
async fn counters_above_the_largest_remaining_rows_carry_over() {
    let dir = temp_dir("v1_1_0-counters");
    let path = copy_fixture(dir.path(), "v1_1_0.sqlite");

    let (old_messages_seq, old_memberships_seq) = {
        let conn = Connection::open(&path).expect("open fixture copy");
        let messages_seq: i64 = conn
            .query_row(
                "SELECT seq FROM sqlite_sequence WHERE name = 'messages'",
                [],
                |r| r.get(0),
            )
            .expect("messages counter");
        let memberships_seq: i64 = conn
            .query_row(
                "SELECT seq FROM sqlite_sequence WHERE name = 'memberships'",
                [],
                |r| r.get(0),
            )
            .expect("memberships counter");
        (messages_seq, memberships_seq)
    };
    assert_eq!(old_messages_seq, MESSAGES_COUNTER);
    assert_eq!(old_memberships_seq, MEMBERSHIPS_COUNTER);

    let db = kashkeshet::machine::database::open(&path).expect("open the 1.1.0 database");
    let rules = testing::rules_on(
        db,
        Memory::new(Arc::new(SystemClock), Arc::new(kkt_entropy_os::OsEntropy)),
    )
    .await
    .expect("start rules");

    let wren = rules
        .authenticate(Some(token_of("old-wren")))
        .await
        .expect("old-wren token");
    rules
        .join_channel(&wren, CH_GENERAL.into())
        .await
        .expect("old-wren joins general");
    let sent = rules
        .send(&wren, CH_GENERAL.into(), "checking carried counters".into())
        .await
        .expect("send message");
    assert_eq!(sent.id, old_messages_seq + 1);
    drop(rules);

    let conn = Connection::open(&path).expect("reopen after writes");
    let has_v2: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'memberships_v2')",
            [],
            |r| r.get(0),
        )
        .expect("check memberships table");
    let memberships_table = if has_v2 {
        "memberships_v2"
    } else {
        "memberships"
    };
    let newest_membership_seq: i64 = conn
        .query_row(
            &format!("SELECT max(seq) FROM {memberships_table}"),
            [],
            |r| r.get(0),
        )
        .expect("newest membership seq");
    assert_eq!(newest_membership_seq, old_memberships_seq + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn highest_message_id_reads_a_v1_1_0_file_and_an_opened_file_unchanged() {
    let dir = temp_dir("v1_1_0-highest");
    let unopened = copy_fixture(dir.path(), "unopened.sqlite");
    let before = std::fs::read(&unopened).expect("read unopened bytes");
    assert_eq!(
        kashkeshet::machine::database::highest_message_id(&unopened).expect("highest on 1.1.0"),
        Some(MAX_MESSAGE_ID)
    );
    assert_eq!(
        std::fs::read(&unopened).expect("read after highest"),
        before
    );
    assert!(!PathBuf::from(format!("{}-wal", unopened.display())).exists());
    assert!(!PathBuf::from(format!("{}-shm", unopened.display())).exists());

    let opened = copy_fixture(dir.path(), "opened.sqlite");
    drop(kashkeshet::machine::database::open(&opened).expect("open"));
    let opened_before = std::fs::read(&opened).expect("read opened bytes");
    assert_eq!(
        kashkeshet::machine::database::highest_message_id(&opened).expect("highest after open"),
        Some(MAX_MESSAGE_ID)
    );
    assert_eq!(
        std::fs::read(&opened).expect("read opened after highest"),
        opened_before
    );
}
