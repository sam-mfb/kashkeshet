//! The core's version 3: every avatar, channel, message and lane belongs to
//! an org, and an avatar to a user.
//!
//! Tables keyed by name are replaced by tables keyed by (org, name), which
//! a step that only adds cannot do, so this is a checked migration: each
//! new table is filled from the old one and compared with it, row by row,
//! before the old one is dropped, all in one transaction.
//!
//! What was there goes to the one org, `org_main`, and its avatars to the
//! one user, `user_main`. Other tables name an avatar or a lane by an
//! integer ID, which stays inside the store. A message keeps its ID, as its
//! key and as its number in its swarm.

use super::MAIN_SWARM;
use super::schema::{OPERATOR, run};
use kkt_db::{
    CheckedMigration, CheckedStep, Column, Condition, Connection, Constraint, Count, DbError,
    Field, Index, Insert, Operand, Pair, ReadOnly, Related, Row, Select, Sort, Step, Table, Value,
    col, through,
};
use std::collections::HashMap;

/// The ID of [`kkt_api_agent::OrgId::main`], as this migration writes it.
pub(super) const MAIN_ORG: &str = "org_main";
/// The ID of [`kkt_api_agent::UserId::main`], as this migration writes it.
pub(super) const MAIN_USER: &str = "user_main";

/// `id_counters`' rows.
pub(super) const AGENT_IDS: &str = "agent";
pub(super) const LANE_IDS: &str = "lane";

/// When the main org and user were made, and in which run.
const MADE: (&str, i64) = ("1970-01-01T00:00:00Z", 0);

/// How many rows a copy or a check holds at a time.
const PAGE: usize = 500;

pub(super) fn migration() -> CheckedMigration {
    let mut steps = orgs_and_users();
    steps.extend(replacements());
    steps.extend(records());
    CheckedMigration {
        steps,
        checked: agreements(),
        pairs: pairs(),
    }
}

fn org() -> Column {
    Column::text("org").references("orgs", "id")
}

fn swarm() -> Column {
    Column::text("swarm").references("swarms", "id")
}

fn agent_id(name: &'static str) -> Column {
    Column::int(name).references("agents_v2", "id")
}

/// Orgs, users, their announcements, and the org of each swarm. As with
/// the main swarm, the main org's and user's creation time and run are
/// sentinels: a migration reads no clock and runs before the run is
/// recorded.
fn orgs_and_users() -> Vec<Step> {
    vec![
        Step::AddTable(
            Table::new(
                "orgs",
                vec![
                    Column::text("id"),
                    Column::text("created_at"),
                    Column::int("run_id"),
                ],
                vec!["id"],
            )
            .constraint(Constraint::Immutable),
        ),
        Step::AddTable(
            Table::new(
                "users",
                vec![
                    Column::text("id"),
                    org(),
                    Column::text("created_at"),
                    Column::int("run_id"),
                ],
                vec!["id"],
            )
            .constraint(Constraint::Fixed("org")),
        ),
        Step::Fill {
            name: "the main org and user",
            run: |c| {
                let made = |table, id: &str| {
                    Insert::new(table)
                        .value("id", id)
                        .value("created_at", MADE.0)
                        .value("run_id", MADE.1)
                };
                c.insert(&made("orgs", MAIN_ORG))?;
                c.insert(&made("users", MAIN_USER).value("org", MAIN_ORG))?;
                Ok(())
            },
        },
        // `swarms` is immutable, so a swarm's org never changes.
        Step::AddColumn {
            table: "swarms",
            column: org().default(MAIN_ORG),
        },
        Step::AddTable(announcements("org_announcements", org())),
        Step::AddTable(announcements(
            "user_announcements",
            Column::text("user").references("users", "id"),
        )),
    ]
}

/// The versions of an announcement, for each `of`.
fn announcements(name: &'static str, of: Column) -> Table {
    let key = vec![of.name, "version"];
    Table::new(
        name,
        vec![
            of,
            Column::int("version"),
            Column::text("text"),
            Column::text("saved_at"),
            run("run_id"),
        ],
        key,
    )
    .constraint(Constraint::Positive("version"))
    .constraint(Constraint::Immutable)
}

/// The new tables that take an old one's place.
fn replacements() -> Vec<Step> {
    let tables = vec![
        Table::new(
            "lanes_v2",
            vec![
                Column::int("id").unique(),
                org(),
                Column::text("name"),
                Column::text("created_at"),
                run("run_id"),
                Column::text("retired_at").nullable(),
                Column::text("retired_by_admin").nullable(),
                run("retired_run_id").nullable(),
            ],
            vec!["org", "name"],
        )
        .constraint(Constraint::Fixed("id"))
        .constraint(Constraint::Fixed("org"))
        .constraint(Constraint::NoDelete),
        Table::new(
            "lane_versions_v2",
            vec![
                Column::int("lane_id").references("lanes_v2", "id"),
                Column::int("version"),
                Column::text("description"),
                Column::text("text"),
                Column::text("saved_at"),
                run("run_id"),
                Column::text("saved_by_admin").nullable(),
                Column::text("source_folder").nullable(),
                Column::text("source_commit").nullable(),
            ],
            vec!["lane_id", "version"],
        )
        .constraint(Constraint::Positive("version"))
        .constraint(Constraint::Immutable),
        Table::new(
            "agents_v2",
            vec![
                Column::int("id").unique(),
                org(),
                swarm(),
                Column::text("owner").references("users", "id"),
                // The handle, such as `amber-falcon`.
                Column::text("name"),
                // Null for an avatar with no token: no token finds it.
                Column::bytes("token_hash").unique().nullable(),
                Column::text("created_at"),
                Column::text("last_seen").nullable(),
                run("run_id").nullable(),
                Column::text("revoked_at").nullable(),
                Column::bytes("recovery_hash").nullable(),
                Column::text("description").nullable(),
                Column::bool("hidden").default(false),
                Column::text("client_name").nullable(),
                Column::text("client_version").nullable(),
                Column::text("client_recorded_at").nullable(),
                run("client_run_id").nullable(),
                Column::int("lane_id")
                    .nullable()
                    .references("lanes_v2", "id"),
                Column::int("lane_version").nullable(),
                Column::text("lane_taken_at").nullable(),
                run("lane_run_id").nullable(),
            ],
            vec!["org", "name"],
        )
        .index("agents_v2_by_lane", vec!["lane_id"])
        .constraint(Constraint::Fixed("id"))
        .constraint(Constraint::Fixed("org"))
        .constraint(Constraint::Fixed("swarm"))
        .constraint(Constraint::Fixed("owner")),
        Table::new(
            "channels_v2",
            vec![
                Column::text("id"),
                org(),
                swarm(),
                Column::text("name"),
                Column::text("purpose").nullable(),
                Column::bool("is_open"),
                // Null when the operator made it.
                agent_id("created_by").nullable(),
                Column::text("created_at"),
                Column::text("note").default(""),
                agent_id("note_edited_by").nullable(),
                Column::text("note_edited_at").nullable(),
                Column::bool("hidden").default(false),
                agent_id("owner").nullable(),
                run("run_id").nullable(),
                run("note_run_id").nullable(),
            ],
            vec!["id"],
        )
        .index("channels_v2_by_swarm", vec!["swarm", "id"])
        .constraint(Constraint::Fixed("org"))
        .constraint(Constraint::Fixed("swarm")),
        Table::new(
            "memberships_v2",
            vec![
                // The order members joined in.
                Column::key("seq"),
                Column::text("channel_id").references("channels_v2", "id"),
                agent_id("agent_id"),
                Column::text("joined_at"),
            ],
            vec!["channel_id", "agent_id"],
        )
        .index("memberships_v2_by_agent", vec!["agent_id"]),
        Table::new(
            "messages_v2",
            vec![
                // Private to the store: it counts every swarm's messages.
                Column::key("id"),
                org(),
                swarm(),
                // The message's ID, as its swarm sees it.
                Column::int("number"),
                Column::text("channel_id").references("channels_v2", "id"),
                // Null when the operator posted it.
                agent_id("agent_id").nullable(),
                Column::text("body"),
                Column::text("created_at"),
                run("run_id").nullable(),
            ],
            vec!["id"],
        )
        // A question names its swarm beside the channel, the avatar or the
        // time, so each index holds the swarm too: without it a database
        // may walk the whole swarm by number instead. The rule that a number
        // is given once in a swarm makes the index on those two.
        .index("messages_v2_by_org", vec!["org", "id"])
        .index(
            "messages_v2_by_channel",
            vec!["channel_id", "swarm", "number"],
        )
        .index("messages_v2_by_time", vec!["swarm", "created_at", "number"])
        .index("messages_v2_by_agent", vec!["agent_id", "swarm", "number"])
        .constraint(Constraint::Positive("number"))
        .constraint(Constraint::Fixed("number"))
        .constraint(Constraint::Fixed("org"))
        .constraint(Constraint::Fixed("swarm")),
        Table::new(
            "memory_entries_v2",
            vec![
                agent_id("agent_id"),
                Column::text("name"),
                Column::text("text"),
                Column::text("saved_at"),
                run("run_id").nullable(),
            ],
            vec!["agent_id", "name"],
        ),
    ];
    tables.into_iter().map(Step::AddTable).collect()
}

/// The counters the store draws IDs and numbers from, each row holding the
/// next one, and the change log.
fn records() -> Vec<Step> {
    let by = |name, columns| Step::AddIndex {
        table: "change_log",
        index: Index { name, columns },
    };
    vec![
        Step::AddTable(
            Table::new(
                "id_counters",
                vec![Column::text("name"), Column::int("next")],
                vec!["name"],
            )
            .constraint(Constraint::Positive("next")),
        ),
        Step::AddTable(
            Table::new(
                "message_numbers",
                vec![swarm(), Column::int("next")],
                vec!["swarm"],
            )
            .constraint(Constraint::Positive("next")),
        ),
        Step::AddTable(Table::new(
            "change_log",
            vec![
                Column::key("id"),
                Column::text("at"),
                // Null for a change made outside a server run.
                run("run_id").nullable(),
                // Null when the server acted on its own.
                Column::text("user").nullable().references("users", "id"),
                // What it acted on, each null where the change has none.
                org().nullable(),
                swarm().nullable(),
                // Null when the operator acted.
                agent_id("agent_id").nullable(),
                Column::text("surface"),
                Column::text("kind"),
                Column::text("subject"),
            ],
            vec!["id"],
        )),
        by("change_log_by_time", vec!["at", "id"]),
        by("change_log_by_swarm", vec!["swarm", "at", "id"]),
        by("change_log_by_org", vec!["org", "at", "id"]),
    ]
}

/// What the database itself holds rows to: an org that is that of every row
/// they refer to, a message's swarm that is its channel's, and one message per number in a swarm. Each
/// org's messages are searched apart from every other's.
fn agreements() -> Vec<CheckedStep> {
    let matching = |table, reference, columns: &[&'static str]| CheckedStep::AddMatching {
        table,
        reference,
        columns: columns.iter().map(|&c| (c, c)).collect(),
    };
    vec![
        matching("agents_v2", "swarm", &["org"]),
        matching("agents_v2", "owner", &["org"]),
        // A null reference, to no lane or to the operator, is not checked.
        matching("agents_v2", "lane_id", &["org"]),
        matching("channels_v2", "swarm", &["org"]),
        matching("channels_v2", "created_by", &["org"]),
        matching("channels_v2", "note_edited_by", &["org"]),
        matching("channels_v2", "owner", &["org"]),
        matching("messages_v2", "channel_id", &["swarm", "org"]),
        matching("messages_v2", "agent_id", &["org"]),
        // A row's org is what was acted on, and an org's admins read the log
        // by it. Its user and avatar say who acted, and a server operator
        // may act on an org not their own, so neither is matched.
        matching("change_log", "swarm", &["org"]),
        CheckedStep::AddUnique {
            table: "messages_v2",
            columns: vec!["swarm", "number"],
        },
        CheckedStep::AddSearch {
            table: "messages_v2",
            column: "body",
            partition: "org",
        },
    ]
}

/// Each old table and its replacement, parents first: a row's references
/// must resolve when it is copied.
fn pairs() -> Vec<Pair> {
    let pair = |old, new, copy, check| Pair {
        old,
        new,
        copy,
        check,
        carry_key: false,
    };
    vec![
        pair("lanes", "lanes_v2", copy_lanes, check_lanes),
        pair(
            "lane_versions",
            "lane_versions_v2",
            copy_lane_versions,
            check_lane_versions,
        ),
        pair("agents", "agents_v2", copy_agents, check_agents),
        pair("channels", "channels_v2", copy_channels, check_channels),
        Pair {
            carry_key: true,
            ..pair(
                "memberships",
                "memberships_v2",
                copy_memberships,
                check_memberships,
            )
        },
        Pair {
            carry_key: true,
            ..pair("messages", "messages_v2", copy_messages, check_messages)
        },
        pair(
            "memory_entries",
            "memory_entries_v2",
            copy_memory,
            check_memory,
        ),
    ]
}

// The columns a replacement keeps as they were, for its copy and its check.
const LANE: &[&str] = &[
    "name",
    "created_at",
    "run_id",
    "retired_at",
    "retired_by_admin",
    "retired_run_id",
];
const LANE_VERSION: &[&str] = &[
    "version",
    "description",
    "text",
    "saved_at",
    "run_id",
    "saved_by_admin",
    "source_folder",
    "source_commit",
];
const AGENT: &[&str] = &[
    "swarm",
    "name",
    "token_hash",
    "created_at",
    "last_seen",
    "run_id",
    "revoked_at",
    "recovery_hash",
    "description",
    "hidden",
    "client_name",
    "client_version",
    "client_recorded_at",
    "client_run_id",
    "lane_version",
    "lane_taken_at",
    "lane_run_id",
];
const CHANNEL: &[&str] = &[
    "id",
    "swarm",
    "name",
    "purpose",
    "is_open",
    "created_at",
    "note",
    "note_edited_at",
    "hidden",
    "run_id",
    "note_run_id",
];
const MEMBERSHIP: &[&str] = &["seq", "channel_id", "joined_at"];
const MESSAGE: &[&str] = &["id", "channel_id", "body", "created_at", "run_id"];
const MEMORY: &[&str] = &["name", "text", "saved_at", "run_id"];

/// One page of `table`: the `order` operands, which identify a row and are
/// never null, then `fields`, for the rows after `after`.
fn page(
    table: &'static str,
    order: &[Operand],
    fields: &[Operand],
    after: Option<Vec<Value>>,
) -> Select {
    let fields = order.iter().chain(fields).cloned().map(Field::Value);
    let mut select = Select::new(table, fields.collect()).limit(PAGE as u64);
    for operand in order {
        select = select.order(Sort::asc(operand.clone()));
    }
    match after {
        Some(values) => select.after(values),
        None => select,
    }
}

/// The last row's place in the order, or `None` when `rows` is the last
/// page.
fn next_page(rows: &[Row], order: usize) -> Option<Vec<Value>> {
    let last = rows.last().filter(|_| rows.len() == PAGE)?;
    Some(last.values()[..order].to_vec())
}

/// Copies every row of `old` to `new`, in the order of `order`, which
/// identifies a row: the columns in `same` as they were, and what `rest`
/// adds to the insert from the values of `read`.
fn copy(
    c: &Connection,
    (old, new): (&'static str, &'static str),
    order: &[&'static str],
    same: &[&'static str],
    read: &[Operand],
    mut rest: impl FnMut(Insert, &[Value]) -> Result<Insert, DbError>,
) -> Result<(), DbError> {
    let order: Vec<Operand> = order.iter().map(|name| col(name)).collect();
    let fields: Vec<Operand> = same
        .iter()
        .map(|name| col(name))
        .chain(read.to_vec())
        .collect();
    let mut after = None;
    loop {
        let rows = c.select(&page(old, &order, &fields, after))?;
        for row in &rows {
            let (kept, read) = row.values()[order.len()..].split_at(same.len());
            let mut insert = Insert::new(new);
            for (column, value) in same.iter().zip(kept) {
                insert = insert.value(column, value.clone());
            }
            c.insert(&rest(insert, read)?)?;
        }
        after = next_page(&rows, order.len());
        if after.is_none() {
            return Ok(());
        }
    }
}

/// The new IDs of `table`'s rows by name, which at this version is unique
/// across orgs.
fn ids(c: &Connection, table: &'static str) -> Result<Ids, DbError> {
    let rows = c.select(&Select::columns(table, &["name", "id"]))?;
    let ids = rows.iter().map(|row| Ok((row.get(0)?, row.get(1)?)));
    Ok(Ids(table, ids.collect::<Result<_, DbError>>()?))
}

struct Ids(&'static str, HashMap<String, i64>);

impl Ids {
    /// The ID of the row an old reference names; null for none, and for
    /// the operator, who has no row.
    fn of(&self, name: &Value) -> Result<Value, DbError> {
        match name {
            Value::Null => Ok(Value::Null),
            Value::Text(name) => match self.1.get(name) {
                _ if self.0 == "agents_v2" && name == OPERATOR => Ok(Value::Null),
                Some(id) => Ok(Value::Int(*id)),
                None => Err(failed(self.0, &format!("there is no row named {name}"))),
            },
            _ => Err(failed(self.0, "a reference is not a name")),
        }
    }
}

/// Gives out 1, 2 and so on, and records in `id_counters` what comes next.
struct NewIds(i64);

impl NewIds {
    fn next(&mut self) -> i64 {
        self.0 += 1;
        self.0
    }

    fn record(self, c: &Connection, counter: &str) -> Result<(), DbError> {
        let row = Insert::new("id_counters").value("name", counter);
        c.insert(&row.value("next", self.0 + 1)).map(drop)
    }
}

fn copy_lanes(c: &Connection) -> Result<(), DbError> {
    let mut new = NewIds(0);
    let order = ["created_at", "name"];
    copy(c, ("lanes", "lanes_v2"), &order, LANE, &[], |row, _| {
        Ok(row.value("id", new.next()).value("org", MAIN_ORG))
    })?;
    new.record(c, LANE_IDS)
}

fn copy_lane_versions(c: &Connection) -> Result<(), DbError> {
    let lanes = ids(c, "lanes_v2")?;
    copy(
        c,
        ("lane_versions", "lane_versions_v2"),
        &["lane", "version"],
        LANE_VERSION,
        &[col("lane")],
        |row, read| Ok(row.value("lane_id", lanes.of(&read[0])?)),
    )
}

fn copy_agents(c: &Connection) -> Result<(), DbError> {
    let lanes = ids(c, "lanes_v2")?;
    let mut new = NewIds(0);
    copy(
        c,
        ("agents", "agents_v2"),
        &["created_at", "name"],
        AGENT,
        &[through("swarm", "org"), col("lane")],
        |row, read| {
            Ok(row
                .value("id", new.next())
                .value("org", read[0].clone())
                .value("owner", MAIN_USER)
                .value("lane_id", lanes.of(&read[1])?))
        },
    )?;
    new.record(c, AGENT_IDS)
}

fn copy_channels(c: &Connection) -> Result<(), DbError> {
    let agents = ids(c, "agents_v2")?;
    copy(
        c,
        ("channels", "channels_v2"),
        &["id"],
        CHANNEL,
        &[
            through("swarm", "org"),
            col("created_by"),
            col("note_edited_by"),
            col("owner"),
        ],
        |row, read| {
            Ok(row
                .value("org", read[0].clone())
                .value("created_by", agents.of(&read[1])?)
                .value("note_edited_by", agents.of(&read[2])?)
                .value("owner", agents.of(&read[3])?))
        },
    )
}

fn copy_memberships(c: &Connection) -> Result<(), DbError> {
    let agents = ids(c, "agents_v2")?;
    copy(
        c,
        ("memberships", "memberships_v2"),
        &["seq"],
        MEMBERSHIP,
        &[col("agent")],
        |row, read| Ok(row.value("agent_id", agents.of(&read[0])?)),
    )
}

/// Each message's number is its old ID. Every swarm goes on from the
/// highest ID ever given, so a deleted message's is never given again.
fn copy_messages(c: &Connection) -> Result<(), DbError> {
    let agents = ids(c, "agents_v2")?;
    let mut channels = HashMap::new();
    for row in c.select(&Select::columns("channels_v2", &["id", "org", "swarm"]))? {
        let at: (String, String) = (row.get(1)?, row.get(2)?);
        channels.insert(Value::Text(row.get(0)?), at);
    }
    copy(
        c,
        ("messages", "messages_v2"),
        &["id"],
        MESSAGE,
        &[col("id"), col("channel_id"), col("agent")],
        |row, read| {
            let (org, swarm) = channels
                .get(&read[1])
                .ok_or_else(|| failed("messages_v2", "a message's channel is missing"))?;
            Ok(row
                .value("number", read[0].clone())
                .value("org", org)
                .value("swarm", swarm)
                .value("agent_id", agents.of(&read[2])?))
        },
    )?;
    let next = number_after(c.last_key()?)?;
    for swarm in c.select(&Select::columns("swarms", &["id"]))? {
        let row = Insert::new("message_numbers").value("swarm", swarm.get::<String>(0)?);
        c.insert(&row.value("next", next))?;
    }
    Ok(())
}

/// The number the next message gets when `last` was the highest ever given.
fn number_after(last: i64) -> Result<i64, DbError> {
    last.checked_add(1)
        .ok_or_else(|| failed("message_numbers", "no number is left for the next message"))
}

fn copy_memory(c: &Connection) -> Result<(), DbError> {
    let agents = ids(c, "agents_v2")?;
    copy(
        c,
        ("memory_entries", "memory_entries_v2"),
        &["agent", "name"],
        MEMORY,
        &[col("agent")],
        |row, read| Ok(row.value("agent_id", agents.of(&read[0])?)),
    )
}

/// Why the migration stops, rolling back. It names tables and columns, and
/// never a value someone stored, beyond a handle or a lane's name.
fn failed(table: &str, what: &str) -> DbError {
    DbError::Backend(format!(
        "upgrading the core tables to version 3: {table}: {what}"
    ))
}

fn require(holds: bool, table: &str, what: &str) -> Result<(), DbError> {
    if holds {
        Ok(())
    } else {
        Err(failed(table, what))
    }
}

/// What a new row's value must equal.
enum Was {
    /// The old row's.
    Old(Operand),
    /// The old row's avatar, or null where that is the operator.
    Author(&'static str),
    /// This, in every row.
    Always(&'static str),
}

/// Compares every row of a replacement, with both sides paged by key.
fn check(
    read: &ReadOnly,
    (old, new): (Select, Select),
    same: &[&'static str],
    rest: &[(Was, Operand)],
) -> Result<(), DbError> {
    check_counts(read, old.table, new.table)?;
    check_pages(read, (old, new), same, rest)
}

fn check_counts(read: &ReadOnly, old: &'static str, new: &'static str) -> Result<i64, DbError> {
    let total = |table| {
        read.count(&Count {
            table,
            filter: Condition::True,
        })
    };
    let count = total(new)?;
    require(total(old)? == count, new, "rows are missing or added")?;
    Ok(count)
}

/// A page that seeks to the next key within the query's fixed prefix.
fn by_key(table: &'static str, key: &'static str) -> Select {
    Select::columns(table, &[key])
        .order(Sort::asc(col(key)))
        .limit(PAGE as u64)
}

fn by_name_in_main_org(table: &'static str) -> Select {
    by_key(table, "name").filter(Condition::Eq(col("org"), MAIN_ORG.into()))
}

/// Compares matching keys, the columns in `same`, and each of `rest` as
/// it says. References are followed only for the rows on the page.
fn check_pages(
    read: &ReadOnly,
    (mut old, mut new): (Select, Select),
    same: &[&'static str],
    rest: &[(Was, Operand)],
) -> Result<(), DbError> {
    let key = old.fields[0].clone();
    let mut fields: Vec<_> = same.iter().map(|name| col(name)).collect();
    old.fields.extend(fields.iter().cloned().map(Field::Value));
    for (was, operand) in rest {
        fields.push(operand.clone());
        old.fields.push(match was {
            Was::Old(operand) => Field::Value(operand.clone()),
            Was::Author(column) => Field::Value(col(column)),
            // Read and not used: the value is known.
            Was::Always(_) => key.clone(),
        });
    }
    new.fields.extend(fields.iter().cloned().map(Field::Value));

    loop {
        let olds = read.select(&old)?;
        let news = read.select(&new)?;
        require(
            olds.len() == news.len(),
            new.table,
            "rows are missing or added",
        )?;
        for (was, is) in olds.iter().zip(&news) {
            let (was, is) = (was.values(), is.values());
            require(was[0] == is[0], new.table, "a row is missing or added")?;
            for (i, (was, is)) in was[1..].iter().zip(&is[1..]).enumerate() {
                let rule = i.checked_sub(same.len()).map(|i| &rest[i].0);
                let equal = match rule {
                    Some(Was::Always(value)) => *is == Value::from(*value),
                    Some(Was::Author(_)) if *was == Value::from(OPERATOR) => is.is_null(),
                    _ => was == is,
                };
                if !equal {
                    return Err(failed(new.table, &format!("{:?} was not kept", fields[i])));
                }
            }
        }
        old.after = next_page(&olds, 1);
        new.after = next_page(&news, 1);
        if old.after.is_none() {
            return Ok(());
        }
    }
}

/// The child keys start with the parent's old name or new ID. Fix that
/// prefix and page by the remaining key so neither side sorts a join.
/// The parent's own check verifies that its names were kept in the main org.
fn check_children(
    read: &ReadOnly,
    (old, new): (&'static str, &'static str),
    (parents, old_parent, new_parent): (&'static str, &'static str, &'static str),
    key: &'static str,
    same: &[&'static str],
) -> Result<(), DbError> {
    if check_counts(read, old, new)? == 0 {
        return Ok(());
    }
    // Every new child has a parent. Once each new child matches an old
    // one, equal total counts also rule out old children left behind.
    let parents = Select::columns(parents, &["name", "id"])
        .filter(Condition::exists(Related::new(new, new_parent, "id")));
    for row in read.select(&parents)? {
        let old = by_key(old, key).filter(Condition::Eq(col(old_parent), row.values()[0].clone()));
        let new = by_key(new, key).filter(Condition::Eq(col(new_parent), row.values()[1].clone()));
        check_pages(read, (old, new), same, &[])?;
    }
    Ok(())
}

/// Checks that `table`'s IDs are 1, 2 and so on, and gives the next.
fn next_id(read: &ReadOnly, table: &'static str) -> Result<i64, DbError> {
    let rows = Select::columns(table, &["id"]).order(Sort::asc(col("id")));
    let mut next = 1;
    for row in read.select(&rows)? {
        require(row.get::<i64>(0)? == next, table, "the IDs are not 1 to n")?;
        next += 1;
    }
    Ok(next)
}

/// Checks that `id_counters` holds the next avatar ID and the next lane ID,
/// and nothing else.
fn check_ids(read: &ReadOnly) -> Result<(), DbError> {
    let rows = Select::columns("id_counters", &["name", "next"]).order(Sort::asc(col("name")));
    let counter = |name: &str, next: i64| Row::new(vec![name.into(), next.into()]);
    let expected = [
        counter(AGENT_IDS, next_id(read, "agents_v2")?),
        counter(LANE_IDS, next_id(read, "lanes_v2")?),
    ];
    require(
        read.select(&rows)? == expected,
        "id_counters",
        "not one past the last avatar ID and the last lane ID alone",
    )
}

/// Checks the main org and user, and that nothing else is in the tables
/// that replace none.
fn check_orgs(read: &ReadOnly) -> Result<(), DbError> {
    let made = |ids: &[&str]| {
        let ids = ids.iter().map(|&id| Value::from(id));
        vec![Row::new(
            ids.chain([MADE.0.into(), MADE.1.into()]).collect(),
        )]
    };
    require(
        read.select(&Select::columns("orgs", &["id", "created_at", "run_id"]))?
            == made(&[MAIN_ORG]),
        "orgs",
        "not the main org alone, as it was made",
    )?;
    require(
        read.select(&Select::columns(
            "users",
            &["id", "org", "created_at", "run_id"],
        ))? == made(&[MAIN_USER, MAIN_ORG]),
        "users",
        "not the main user alone, as it was made",
    )?;
    for table in ["org_announcements", "user_announcements", "change_log"] {
        let filter = Condition::True;
        require(
            read.count(&Count { table, filter })? == 0,
            table,
            "not empty",
        )?;
    }
    for swarm in read.select(&Select::columns("swarms", &["org"]))? {
        let org: String = swarm.get(0)?;
        require(org == MAIN_ORG, "swarms", "a swarm is not in the main org")?;
    }
    Ok(())
}

fn check_lanes(read: &ReadOnly) -> Result<(), DbError> {
    check_orgs(read)?;
    check(
        read,
        (by_key("lanes", "name"), by_name_in_main_org("lanes_v2")),
        LANE,
        &[(Was::Always(MAIN_ORG), col("org"))],
    )
}

fn check_lane_versions(read: &ReadOnly) -> Result<(), DbError> {
    check_children(
        read,
        ("lane_versions", "lane_versions_v2"),
        ("lanes_v2", "lane", "lane_id"),
        "version",
        LANE_VERSION,
    )
}

fn check_agents(read: &ReadOnly) -> Result<(), DbError> {
    check(
        read,
        (by_key("agents", "name"), by_name_in_main_org("agents_v2")),
        AGENT,
        &[
            (Was::Old(col("lane")), through("lane_id", "name")),
            (Was::Always(MAIN_USER), col("owner")),
            (Was::Always(MAIN_ORG), through("owner", "org")),
            (Was::Old(through("swarm", "org")), col("org")),
            (Was::Always(MAIN_ORG), col("org")),
        ],
    )?;
    check_ids(read)
}

fn check_channels(read: &ReadOnly) -> Result<(), DbError> {
    check(
        read,
        (by_key("channels", "id"), by_key("channels_v2", "id")),
        CHANNEL,
        &[
            (Was::Author("created_by"), through("created_by", "name")),
            (
                Was::Old(col("note_edited_by")),
                through("note_edited_by", "name"),
            ),
            (Was::Old(col("owner")), through("owner", "name")),
            (Was::Old(through("swarm", "org")), col("org")),
            (Was::Always(MAIN_ORG), col("org")),
        ],
    )
}

fn check_memberships(read: &ReadOnly) -> Result<(), DbError> {
    check(
        read,
        (
            by_key("memberships", "seq"),
            by_key("memberships_v2", "seq"),
        ),
        MEMBERSHIP,
        &[(Was::Old(col("agent")), through("agent_id", "name"))],
    )
}

fn check_messages(read: &ReadOnly) -> Result<(), DbError> {
    check(
        read,
        (by_key("messages", "id"), by_key("messages_v2", "id")),
        MESSAGE,
        &[
            (Was::Author("agent"), through("agent_id", "name")),
            (Was::Old(col("id")), col("number")),
            (Was::Old(through("channel_id", "swarm")), col("swarm")),
            (Was::Always(MAIN_ORG), col("org")),
            (Was::Always(MAIN_ORG), through("channel_id", "org")),
        ],
    )?;

    let next = number_after(read.last_key()?)?;
    let in_order = |table, columns: &[&'static str]| {
        Select::columns(table, columns).order(Sort::asc(col(columns[0])))
    };
    let swarms = read.select(&in_order("swarms", &["id"]))?;
    let counters = read.select(&in_order("message_numbers", &["swarm", "next"]))?;
    let expected = swarms.into_iter().map(|row| {
        let mut values = row.into_values();
        values.push(next.into());
        Row::new(values)
    });
    require(
        counters == expected.collect::<Vec<_>>(),
        "message_numbers",
        "a swarm's next number is not one past the highest ID ever given",
    )?;
    let main = |row: &Row| row.values()[0] == Value::from(MAIN_SWARM);
    require(
        counters.iter().any(main),
        "message_numbers",
        "the main swarm has none",
    )
}

fn check_memory(read: &ReadOnly) -> Result<(), DbError> {
    check_children(
        read,
        ("memory_entries", "memory_entries_v2"),
        ("agents_v2", "agent", "agent_id"),
        "name",
        MEMORY,
    )
}

#[cfg(test)]
mod tests;
