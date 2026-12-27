//! The store's questions ([`Reader`]) and changes ([`Writer`]) in kkt-db's
//! terms, over any database.
//!
//! Every question about avatars, channels, memberships, messages, notes or
//! memory is bound to its swarm: through the row's own `swarm` column, or
//! through the channel or avatar the row belongs to. A question over many
//! messages asks for those in the channels its [`ChannelScope`] covers,
//! which a backend finds once for the whole question. A question about
//! lanes is bound to its org.
//!
//! Other tables name an avatar or a lane by an integer ID, which never
//! leaves this module: a method takes a name, finds its ID in the swarm or
//! the org, and gives names back. The operator is no avatar, so a message
//! or a channel of the operator's names none. A message's ID, to every
//! caller, is its number in its swarm; the table's own key stays here too.

use super::by_org::{AGENT_IDS, LANE_IDS};
use super::schema::OPERATOR;
use super::*;
use kkt_db::search::{Excerpt, Search};
use kkt_db::{
    Condition, Connection, Count, Delete, Field, Group, Insert, Operand, OrderBy, Related, Row,
    Select, Sort, Update, Value, col, through,
};
use std::collections::{BTreeSet, HashMap};

/// The store's questions, over one connection: what a [`Db::read`]
/// closure is given, and, through [`Writer`], a write closure too. Inside a
/// read, the connection sees one state of the database.
pub struct Reader<'a>(pub(crate) &'a Connection<'a>);

/// The store's changes, and through [`Reader`] its questions, over one
/// connection inside a transaction: what a [`Db::write`] closure is given.
pub struct Writer<'a>(pub(crate) &'a Connection<'a>, pub(crate) Reader<'a>);

impl<'a> std::ops::Deref for Writer<'a> {
    type Target = Reader<'a>;

    fn deref(&self) -> &Reader<'a> {
        &self.1
    }
}

#[cfg(feature = "multi_org")]
impl Writer<'_> {
    /// The same transaction, for a product's part of an atomic change.
    pub(crate) fn connection(&self) -> &Connection<'_> {
        self.0
    }
}

/// How search excerpts are drawn: matches in `**`, `…` where the text is
/// cut, a window of 12 words.
const EXCERPT: Excerpt = Excerpt {
    open: "**",
    close: "**",
    ellipsis: "…",
    words: 12,
};

/// The most operator-message keys a sender-index probe reads, independent
/// of the server's configured page size.
const OPERATOR_PROBE_LIMIT: usize = 21;

fn eq(column: &'static str, value: impl Into<Value>) -> Condition {
    Condition::Eq(col(column), value.into())
}

fn is(operand: Operand, value: impl Into<Value>) -> Condition {
    Condition::Eq(operand, value.into())
}

/// No row.
fn never() -> Condition {
    Condition::Any(Vec::new())
}

fn opt<T>(value: Option<T>, condition: impl FnOnce(T) -> Condition) -> Condition {
    value.map_or(Condition::True, condition)
}

fn limit(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

/// The error for a change tied to something not in the swarm.
fn outside(swarm: &SwarmId, what: &str) -> StoreError {
    StoreError::OutsideSwarm(format!("no {what} in swarm {}", swarm.as_str()))
}

/// A row's avatar is the one with this ID; no row, if there is none.
fn by_id(column: &'static str, id: Option<i64>) -> Condition {
    id.map_or_else(never, |id| eq(column, id))
}

/// The handle of a row's avatar, or the operator's where it names none.
fn author(r: &Row, at: usize) -> StoreResult<String> {
    Ok(r.get::<Option<String>>(at)?
        .unwrap_or_else(|| OPERATOR.to_string()))
}

// ---- avatars ----

/// An avatar row's fields, as [`agent_from_row`] reads them.
fn agent_fields() -> Vec<Field> {
    let mut fields: Vec<Field> = [
        col("name"),
        col("created_at"),
        col("last_seen"),
        col("run_id"),
        col("revoked_at"),
        col("description"),
        col("client_name"),
        col("client_version"),
        col("client_recorded_at"),
        col("client_run_id"),
        through("lane_id", "name"),
        col("lane_version"),
        col("lane_taken_at"),
        col("lane_run_id"),
    ]
    .into_iter()
    .map(Field::Value)
    .collect();
    // The current version of the avatar's lane.
    fields.push(Field::Max(
        Related::new("lane_versions_v2", "lane_id", "lane_id"),
        "version",
    ));
    fields
}

fn agent_from_row(r: &Row) -> StoreResult<AgentRecord> {
    Ok(AgentRecord {
        name: r.get(0)?,
        created_at: r.get(1)?,
        last_seen: r.get(2)?,
        run_id: r.get(3)?,
        revoked_at: r.get(4)?,
        description: r.get(5)?,
        client: match r.get::<Option<String>>(6)? {
            Some(name) => Some(AgentClient {
                name,
                version: r.get(7)?,
                recorded_at: r.get(8)?,
                run_id: r.get(9)?,
            }),
            None => None,
        },
        lane: match r.get::<Option<String>>(10)? {
            Some(lane) => Some(AgentLaneRecord {
                taken: TakenLaneRecord {
                    lane,
                    version: r.get(11)?,
                    taken_at: r.get(12)?,
                    run_id: r.get(13)?,
                },
                current_version: r.get(14)?,
            }),
            None => None,
        },
    })
}

fn agents_select() -> Select {
    Select::new("agents_v2", agent_fields())
}

// ---- messages ----

fn message_fields() -> Vec<Field> {
    vec![
        Field::Value(col("number")),
        Field::Value(col("channel_id")),
        Field::Value(through("channel_id", "name")),
        Field::Value(through("agent_id", "name")),
        Field::Value(col("body")),
        Field::Value(col("created_at")),
        Field::Value(col("run_id")),
    ]
}

fn message_from_row(r: &Row) -> StoreResult<Message> {
    Ok(Message {
        id: r.get(0)?,
        channel_id: r.get(1)?,
        channel_name: r.get(2)?,
        agent: author(r, 3)?,
        body: r.get(4)?,
        created_at: r.get(5)?,
        run_id: r.get(6)?,
    })
}

fn messages_select() -> Select {
    Select::new("messages_v2", message_fields())
}

fn message_range(select: Select, range: MessageRange) -> Select {
    match range {
        MessageRange::After(id) => select
            .filter(Condition::Gt(col("number"), id.into()))
            .order(Sort::asc(col("number"))),
        MessageRange::Before(id) => select
            .filter(Condition::Lt(col("number"), id.into()))
            .order(Sort::desc(col("number"))),
        MessageRange::Latest => select.order(Sort::desc(col("number"))),
    }
}

/// A row is in `swarm`.
fn in_swarm(swarm: &SwarmId) -> Condition {
    eq("swarm", swarm.as_str())
}

// ---- channels and scopes ----

/// Whether a channel row is of `kind` for the avatar with the ID `viewer`.
/// With no viewer, no channel counts as joined or owned.
fn kind_condition(kind: &ChannelKind, viewer: Option<i64>) -> Condition {
    let member = viewer.map_or_else(never, has_member);
    let owner = by_id("owner", viewer);
    let either = |holds: bool, c: Condition| if holds { c } else { Condition::not(c) };
    Condition::All(vec![
        eq("hidden", kind.hidden),
        eq("is_open", kind.open),
        either(kind.member, member),
        either(kind.owner, owner),
    ])
}

/// A channel row has the avatar with the ID `agent` as a member.
fn has_member(agent: i64) -> Condition {
    Condition::exists(members().filter(eq("agent_id", agent)))
}

/// A channel row's memberships.
fn members() -> Related {
    Related::new("memberships_v2", "channel_id", "id")
}

/// Those messages of a channel row of `swarm` that meet `filter`. Naming
/// the swarm, which is the channel's own, lets a database find the newest by
/// its index.
fn messages(swarm: &SwarmId, filter: Condition) -> Related {
    Related::new("messages_v2", "channel_id", "id").filter(in_swarm(swarm).and(filter))
}

/// A channel's name or purpose contains `text`, ignoring ASCII case.
fn names_or_purpose(text: &str) -> Condition {
    Condition::Any(vec![
        Condition::ContainsIgnoringAsciiCase(col("name"), text.to_string()),
        Condition::ContainsIgnoringAsciiCase(col("purpose"), text.to_string()),
    ])
}

fn summary_fields(swarm: &SwarmId, viewer: Option<i64>, after_id: Option<i64>) -> Vec<Field> {
    let viewer_is_member = members().filter(by_id("agent_id", viewer));
    // Without `after_id` nothing is counted, and the count reads back as
    // `None`.
    let newer = match after_id {
        Some(after) => Condition::Gt(col("number"), after.into()),
        None => never(),
    };
    let new_messages = Field::Count(messages(swarm, newer));
    vec![
        Field::Value(col("id")),
        Field::Value(col("name")),
        Field::Value(col("purpose")),
        Field::Value(col("is_open")),
        Field::Value(through("created_by", "name")),
        Field::Value(col("created_at")),
        Field::Count(members()),
        Field::Exists(viewer_is_member),
        new_messages,
        Field::Value(col("note")),
        Field::Value(through("note_edited_by", "name")),
        Field::Value(col("note_edited_at")),
        Field::Value(through("owner", "name")),
    ]
}

fn summary_from_row(r: &Row, counted: bool) -> StoreResult<ChannelSummary> {
    Ok(ChannelSummary {
        id: r.get(0)?,
        name: r.get(1)?,
        purpose: r.get(2)?,
        open: r.get(3)?,
        created_by: author(r, 4)?,
        created_at: r.get(5)?,
        member_count: r.get(6)?,
        viewer_is_member: r.get(7)?,
        new_messages: if counted { r.get(8)? } else { None },
        note: ChannelNoteRecord {
            text: r.get(9)?,
            edited_by: r.get(10)?,
            edited_at: r.get(11)?,
        },
        owner: r.get(12)?,
    })
}

fn ids(rows: Vec<Row>) -> StoreResult<Vec<String>> {
    rows.iter().map(|r| Ok(r.get(0)?)).collect()
}

// ---- lanes ----

/// The current version's columns, in [`lane_from_row`]'s order.
const VERSION_COLUMNS: [&str; 8] = [
    "version",
    "description",
    "text",
    "saved_at",
    "run_id",
    "saved_by_admin",
    "source_folder",
    "source_commit",
];

fn versions() -> Related {
    Related::new("lane_versions_v2", "lane_id", "id")
}

/// The lanes of `org` with their newest version. A lane always has one: it
/// is saved with its first.
fn lanes_select(org: &OrgId) -> Select {
    let mut fields: Vec<Field> = [
        "name",
        "created_at",
        "run_id",
        "retired_at",
        "retired_run_id",
        "retired_by_admin",
    ]
    .into_iter()
    .map(|c| Field::Value(col(c)))
    .collect();
    fields.extend(VERSION_COLUMNS.into_iter().map(|column| Field::Newest {
        related: versions(),
        by: "version",
        column,
    }));
    Select::new("lanes_v2", fields)
        .filter(eq("org", org.as_str()))
        .filter(Condition::exists(versions()))
}

fn lane_from_row(r: &Row) -> StoreResult<LaneRecord> {
    Ok(LaneRecord {
        name: r.get(0)?,
        created_at: r.get(1)?,
        run_id: r.get(2)?,
        retired: match r.get::<Option<String>>(3)? {
            Some(at) => Some(LaneRetiredRecord {
                at,
                run_id: r.get(4)?,
                by_admin: r.get(5)?,
            }),
            None => None,
        },
        current: version_from_row(r, 6)?,
    })
}

fn version_from_row(r: &Row, at: usize) -> StoreResult<LaneVersionRecord> {
    Ok(LaneVersionRecord {
        version: r.get(at)?,
        description: r.get(at + 1)?,
        text: r.get(at + 2)?,
        saved_at: r.get(at + 3)?,
        run_id: r.get(at + 4)?,
        saved_by_admin: r.get(at + 5)?,
        source: r
            .get::<Option<String>>(at + 6)?
            .map(|folder| -> StoreResult<LaneSourceRecord> {
                Ok(LaneSourceRecord {
                    folder,
                    commit: r.get(at + 7)?,
                })
            })
            .transpose()?,
    })
}

fn announcement_from_row(r: &Row) -> StoreResult<ServerAnnouncement> {
    Ok(ServerAnnouncement {
        version: r.get(0)?,
        text: r.get(1)?,
        saved_at: r.get(2)?,
        run_id: r.get(3)?,
        saved_by_admin: r.get(4)?,
    })
}

fn announcements() -> Select {
    Select::columns(
        "operator_instructions",
        &["version", "text", "saved_at", "run_id", "saved_by_admin"],
    )
    .order(Sort::desc(col("version")))
}

fn memory_from_row(r: &Row) -> StoreResult<MemoryEntryRecord> {
    Ok(MemoryEntryRecord {
        name: r.get(0)?,
        text: r.get(1)?,
        saved_at: r.get(2)?,
        run_id: r.get(3)?,
    })
}

fn rows<T>(rows: Vec<Row>, read: impl Fn(&Row) -> StoreResult<T>) -> StoreResult<Vec<T>> {
    rows.iter().map(read).collect()
}

impl Reader<'_> {
    fn select(&self, select: &Select) -> StoreResult<Vec<Row>> {
        Ok(self.0.select(select)?)
    }

    fn first<T>(
        &self,
        select: &Select,
        read: impl Fn(&Row) -> StoreResult<T>,
    ) -> StoreResult<Option<T>> {
        self.0.first(select)?.as_ref().map(read).transpose()
    }

    fn count(&self, table: &'static str, filter: Condition) -> StoreResult<i64> {
        Ok(self.0.count(&Count { table, filter })?)
    }

    fn exists(&self, table: &'static str, filter: Condition) -> StoreResult<bool> {
        Ok(self.count(table, filter)? > 0)
    }

    /// The highest message key in the whole database, across every swarm: a
    /// backup is of the whole file, so this one question is not bound to a
    /// swarm. With one swarm it is the highest message ID.
    pub fn highest_message_id(&self) -> StoreResult<Option<i64>> {
        self.highest("messages_v2")
    }

    /// As [`Reader::highest_message_id`], in a database from before the
    /// core's version 3.
    pub fn highest_message_id_before_orgs(&self) -> StoreResult<Option<i64>> {
        self.highest("messages")
    }

    fn highest(&self, table: &'static str) -> StoreResult<Option<i64>> {
        let select = Select::columns(table, &["id"])
            .order(Sort::desc(col("id")))
            .limit(1);
        self.first(&select, |r| Ok(r.get(0)?))
    }

    /// The org `swarm` is in, or `None` if there is no such swarm.
    pub(crate) fn org_in(&self, swarm: &SwarmId) -> StoreResult<Option<OrgId>> {
        let select = Select::columns("swarms", &["org"]).filter(eq("id", swarm.as_str()));
        self.first(&select, |r| Ok(OrgId::new(r.get::<String>(0)?)))
    }

    /// The org `swarm` is in. Fails if there is no such swarm.
    pub fn org_of(&self, swarm: &SwarmId) -> StoreResult<OrgId> {
        self.org_in(swarm)?
            .ok_or_else(|| StoreError::OutsideSwarm(format!("no swarm {}", swarm.as_str())))
    }

    /// An avatar row is in `swarm`. It names the org as well, which the
    /// table's key begins with.
    fn avatars_in(&self, swarm: &SwarmId) -> StoreResult<Condition> {
        Ok(match self.org_in(swarm)? {
            Some(org) => eq("org", org.as_str()).and(in_swarm(swarm)),
            None => never(),
        })
    }

    /// The row of the avatar `name` in `swarm`.
    fn avatar(&self, swarm: &SwarmId, name: &str) -> StoreResult<Condition> {
        Ok(self.avatars_in(swarm)?.and(eq("name", name)))
    }

    /// The ID of the avatar `name`, hidden or not, if it is in `swarm`.
    fn agent_id(&self, swarm: &SwarmId, name: &str) -> StoreResult<Option<i64>> {
        let select = Select::columns("agents_v2", &["id"]).filter(self.avatar(swarm, name)?);
        self.first(&select, |r| Ok(r.get(0)?))
    }

    pub(crate) fn avatar_owner(
        &self,
        swarm: &SwarmId,
        handle: &str,
    ) -> StoreResult<Option<(i64, UserId)>> {
        self.avatar_owner_where(self.avatar(swarm, handle)?)
    }

    #[cfg(feature = "multi_org")]
    pub(crate) fn visible_avatar_owner(
        &self,
        swarm: &SwarmId,
        handle: &str,
    ) -> StoreResult<Option<(i64, UserId)>> {
        self.avatar_owner_where(self.avatar(swarm, handle)?.and(eq("hidden", false)))
    }

    fn avatar_owner_where(&self, filter: Condition) -> StoreResult<Option<(i64, UserId)>> {
        let select = Select::columns("agents_v2", &["id", "owner"]).filter(filter);
        self.first(&select, |row| {
            Ok((row.get(0)?, UserId::new(row.get::<String>(1)?)))
        })
    }

    /// The ID of the avatar `name`. Fails unless it is in `swarm`.
    fn require_agent(&self, swarm: &SwarmId, name: &str) -> StoreResult<i64> {
        self.agent_id(swarm, name)?
            .ok_or_else(|| outside(swarm, &format!("avatar {name}")))
    }

    /// As [`Reader::require_agent`], with null for the operator, who is no
    /// avatar.
    fn require_author(&self, swarm: &SwarmId, name: &str) -> StoreResult<Option<i64>> {
        if name == OPERATOR {
            return Ok(None);
        }
        self.require_agent(swarm, name).map(Some)
    }

    /// A message of `swarm` is from `name`, an avatar or the operator.
    fn sent_by(&self, swarm: &SwarmId, name: &str) -> StoreResult<Condition> {
        if name == OPERATOR {
            return Ok(Condition::IsNull(col("agent_id")));
        }
        Ok(by_id("agent_id", self.agent_id(swarm, name)?))
    }

    /// As [`Reader::sent_by`], or any message if no sender is given.
    fn sent_by_any(&self, swarm: &SwarmId, name: Option<&str>) -> StoreResult<Condition> {
        name.map_or(Ok(Condition::True), |name| self.sent_by(swarm, name))
    }

    /// The ID of the lane `name` of `org`, retired or not.
    fn lane_id(&self, org: &OrgId, name: &str) -> StoreResult<Option<i64>> {
        let select = Select::columns("lanes_v2", &["id"])
            .filter(eq("org", org.as_str()))
            .filter(eq("name", name));
        self.first(&select, |r| Ok(r.get(0)?))
    }

    fn require_lane(&self, org: &OrgId, name: &str) -> StoreResult<i64> {
        self.lane_id(org, name)?
            .ok_or_else(|| StoreError::Database(format!("no lane {name} in org {}", org.as_str())))
    }

    /// Fails unless the channel `id`, hidden or not, is in `swarm`.
    fn require_channel(&self, swarm: &SwarmId, id: &str) -> StoreResult<()> {
        if self.exists("channels_v2", channel_key(swarm, id))? {
            return Ok(());
        }
        Err(outside(swarm, &format!("channel {id}")))
    }

    /// The ID of a scope's viewer, if it has one and it is in the swarm.
    fn viewer_id(&self, swarm: &SwarmId, viewer: Option<&str>) -> StoreResult<Option<i64>> {
        match viewer {
            Some(name) => self.agent_id(swarm, name),
            None => Ok(None),
        }
    }

    /// The channels a scope covers, as a condition on channel rows: in its
    /// swarm and of a kind it allows.
    fn covered_by(&self, scope: &ChannelScope) -> StoreResult<Condition> {
        let viewer = self.viewer_id(scope.swarm(), scope.viewer())?;
        let kinds = scope.allowed().iter().map(|k| kind_condition(k, viewer));
        Ok(in_swarm(scope.swarm()).and(Condition::Any(kinds.collect())))
    }

    /// A message is in the scope's swarm and in a channel it covers: the
    /// channels are found once for the whole question.
    fn in_scope(&self, scope: &ChannelScope) -> StoreResult<Condition> {
        let channels = Select::columns("channels_v2", &["id"]).filter(self.covered_by(scope)?);
        Ok(in_swarm(scope.swarm()).and(Condition::In(col("channel_id"), Box::new(channels))))
    }

    fn summary(
        &self,
        swarm: &SwarmId,
        id: &str,
        viewer: Option<&str>,
        after_id: Option<i64>,
        hidden: bool,
    ) -> StoreResult<Option<ChannelSummary>> {
        let viewer = self.viewer_id(swarm, viewer)?;
        let select = Select::new("channels_v2", summary_fields(swarm, viewer, after_id))
            .filter(channel_key(swarm, id))
            .filter(eq("hidden", hidden));
        self.first(&select, |r| summary_from_row(r, after_id.is_some()))
    }

    fn activity_rows(&self, filter: Condition) -> StoreResult<Vec<ActivityRow>> {
        let groups = self.0.group(&Group {
            table: "messages_v2",
            by: col("channel_id"),
            also: vec![through("channel_id", "name")],
            max: "number",
            filter,
        })?;
        rows(groups, |r| {
            Ok(ActivityRow {
                channel_id: r.get(0)?,
                channel_name: r.get(1)?,
                new_messages: r.get(2)?,
                latest_id: r.get(3)?,
            })
        })
    }
}

impl Reader<'_> {
    pub fn current_server_announcement(&self) -> StoreResult<Option<ServerAnnouncement>> {
        self.first(&announcements(), announcement_from_row)
    }

    /// Newest version first.
    pub fn server_announcement_history(&self) -> StoreResult<Vec<ServerAnnouncement>> {
        rows(self.select(&announcements())?, announcement_from_row)
    }

    /// Every lane of `org`, retired ones included, in name order.
    pub fn lanes(&self, org: &OrgId) -> StoreResult<Vec<LaneRecord>> {
        rows(
            self.select(&lanes_select(org).order(Sort::asc(col("name"))))?,
            lane_from_row,
        )
    }

    /// At most `limit` lanes of `org`, retired ones included, in name order,
    /// after the lane named `after` if given.
    pub fn lanes_after(
        &self,
        org: &OrgId,
        after: Option<&str>,
        n: usize,
    ) -> StoreResult<Vec<LaneRecord>> {
        let select = lanes_select(org)
            .filter(opt(after, |a| Condition::Gt(col("name"), a.into())))
            .order(Sort::asc(col("name")))
            .limit(limit(n));
        rows(self.select(&select)?, lane_from_row)
    }

    /// One lane of `org`, retired or not, by its exact name.
    pub fn lane(&self, org: &OrgId, name: &str) -> StoreResult<Option<LaneRecord>> {
        self.first(&lanes_select(org).filter(eq("name", name)), lane_from_row)
    }

    /// Every version of one lane, newest first. Empty if there is no such
    /// lane.
    pub fn lane_history(&self, org: &OrgId, name: &str) -> StoreResult<Vec<LaneVersionRecord>> {
        let select = Select::columns("lane_versions_v2", &VERSION_COLUMNS)
            .filter(by_id("lane_id", self.lane_id(org, name)?))
            .order(Sort::desc(col("version")));
        rows(self.select(&select)?, |r| version_from_row(r, 0))
    }

    /// One version of one lane, retired or not.
    pub fn lane_version(
        &self,
        org: &OrgId,
        name: &str,
        version: i64,
    ) -> StoreResult<Option<LaneVersionRecord>> {
        let select = Select::columns("lane_versions_v2", &VERSION_COLUMNS)
            .filter(by_id("lane_id", self.lane_id(org, name)?))
            .filter(eq("version", version));
        self.first(&select, |r| version_from_row(r, 0))
    }

    /// As [`Reader::lanes_after`], but only lanes that are not retired.
    pub fn takeable_lanes_after(
        &self,
        org: &OrgId,
        after: Option<&str>,
        n: usize,
    ) -> StoreResult<Vec<LaneRecord>> {
        let select = lanes_select(org)
            .filter(Condition::IsNull(col("retired_at")))
            .filter(opt(after, |a| Condition::Gt(col("name"), a.into())))
            .order(Sort::asc(col("name")))
            .limit(limit(n));
        rows(self.select(&select)?, lane_from_row)
    }

    /// A non-hidden avatar, by its handle (the `name` column).
    pub fn agent(&self, swarm: &SwarmId, name: &str) -> StoreResult<Option<AgentRecord>> {
        let select = agents_select()
            .filter(self.avatar(swarm, name)?)
            .filter(eq("hidden", false));
        self.first(&select, agent_from_row)
    }

    /// Whether a handle is reserved by any avatar of `swarm`'s org,
    /// including hidden ones and those of its other swarms, ignoring ASCII
    /// case.
    pub fn agent_name_taken(&self, swarm: &SwarmId, name: &str) -> StoreResult<bool> {
        let org = self.org_of(swarm)?;
        self.exists(
            "agents_v2",
            eq("org", org.as_str()).and(Condition::EqIgnoringAsciiCase(
                col("name"),
                name.to_string(),
            )),
        )
    }

    pub fn agent_by_token_hash(
        &self,
        swarm: &SwarmId,
        hash: &[u8],
    ) -> StoreResult<Option<AgentRecord>> {
        let select = agents_select()
            .filter(eq("token_hash", hash))
            .filter(eq("hidden", false))
            .filter(in_swarm(swarm));
        self.first(&select, agent_from_row)
    }

    /// Looks up an agent by both its name and hashed recovery code.
    pub fn agent_by_recovery_hash(
        &self,
        swarm: &SwarmId,
        name: &str,
        hash: &[u8],
    ) -> StoreResult<Option<AgentRecord>> {
        let select = agents_select()
            .filter(self.avatar(swarm, name)?)
            .filter(eq("recovery_hash", hash))
            .filter(eq("hidden", false));
        self.first(&select, agent_from_row)
    }

    /// The entry named `name` in the memory of the avatar `agent`, hidden or
    /// not, if there is one.
    pub fn memory_entry(
        &self,
        swarm: &SwarmId,
        agent: &str,
        name: &str,
    ) -> StoreResult<Option<MemoryEntryRecord>> {
        let select = Select::columns("memory_entries_v2", &["name", "text", "saved_at", "run_id"])
            .filter(by_id("agent_id", self.agent_id(swarm, agent)?))
            .filter(eq("name", name));
        self.first(&select, memory_from_row)
    }

    /// Every entry in the memory of the avatar `agent`, hidden or not, in
    /// name order.
    pub fn memory_entries(
        &self,
        swarm: &SwarmId,
        agent: &str,
    ) -> StoreResult<Vec<MemoryEntryRecord>> {
        let select = Select::columns("memory_entries_v2", &["name", "text", "saved_at", "run_id"])
            .filter(by_id("agent_id", self.agent_id(swarm, agent)?))
            .order(Sort::asc(col("name")));
        rows(self.select(&select)?, memory_from_row)
    }

    /// Up to `limit` agents in name order, after `after_name` if given, whose
    /// names or descriptions contain `text` if given, and that hold the lane
    /// named `lane` if given.
    pub fn agents(
        &self,
        swarm: &SwarmId,
        text: Option<&str>,
        lane: Option<&str>,
        after_name: Option<&str>,
        n: usize,
    ) -> StoreResult<Vec<AgentRecord>> {
        let lane = match (lane, self.org_in(swarm)?) {
            (None, _) => Condition::True,
            (Some(lane), Some(org)) => by_id("lane_id", self.lane_id(&org, lane)?),
            (Some(_), None) => never(),
        };
        let select = agents_select()
            .filter(eq("hidden", false))
            .filter(self.avatars_in(swarm)?)
            .filter(opt(text, |t| {
                Condition::Any(vec![
                    Condition::ContainsIgnoringAsciiCase(col("name"), t.to_string()),
                    Condition::ContainsIgnoringAsciiCase(col("description"), t.to_string()),
                ])
            }))
            .filter(lane)
            .filter(opt(after_name, |a| Condition::Gt(col("name"), a.into())))
            .order(Sort::asc(col("name")))
            .limit(limit(n));
        rows(self.select(&select)?, agent_from_row)
    }

    /// How many agents have not been revoked.
    pub fn active_agent_count(&self, swarm: &SwarmId) -> StoreResult<i64> {
        self.count(
            "agents_v2",
            Condition::All(vec![
                Condition::IsNull(col("revoked_at")),
                eq("hidden", false),
                in_swarm(swarm),
            ]),
        )
    }

    /// Every agent, most recently seen first. Times are whole seconds, so
    /// several may share one: those are in the order they registered.
    pub fn agents_by_last_seen(&self, swarm: &SwarmId) -> StoreResult<Vec<AgentRecord>> {
        let select = agents_select()
            .filter(eq("hidden", false))
            .filter(in_swarm(swarm))
            .order(Sort::Desc(OrderBy::FirstOf(
                col("last_seen"),
                col("created_at"),
            )))
            .order(Sort::asc(col("id")));
        rows(self.select(&select)?, agent_from_row)
    }

    pub fn channel(&self, swarm: &SwarmId, id: &str) -> StoreResult<Option<ChannelFacts>> {
        let fields = [
            col("id"),
            col("name"),
            col("is_open"),
            through("owner", "name"),
        ];
        let select = Select::new("channels_v2", fields.map(Field::Value).into())
            .filter(channel_key(swarm, id))
            .filter(eq("hidden", false));
        self.first(&select, |r| {
            Ok(ChannelFacts {
                id: r.get(0)?,
                name: r.get(1)?,
                open: r.get(2)?,
                owner: r.get(3)?,
            })
        })
    }

    /// Whether an ID is reserved, including by a hidden channel.
    pub fn channel_id_taken(&self, id: &str) -> StoreResult<bool> {
        self.exists("channels_v2", eq("id", id))
    }

    pub fn is_member(&self, swarm: &SwarmId, channel_id: &str, agent: &str) -> StoreResult<bool> {
        self.exists(
            "memberships_v2",
            Condition::All(vec![
                eq("channel_id", channel_id),
                by_id("agent_id", self.agent_id(swarm, agent)?),
                is(through("channel_id", "swarm"), swarm.as_str()),
            ]),
        )
    }

    /// IDs of the channels `filter` selects, in name order.
    pub fn channel_ids(&self, filter: &ChannelFilter) -> StoreResult<Vec<String>> {
        let shared = match filter.shared_with.as_deref() {
            Some(with) => {
                let both = [filter.scope.viewer(), Some(with)]
                    .map(|name| self.viewer_id(filter.scope.swarm(), name));
                let both = both.into_iter().collect::<StoreResult<Vec<_>>>()?;
                Condition::All(
                    both.into_iter()
                        .map(|id| id.map_or_else(never, has_member))
                        .collect(),
                )
            }
            None => Condition::True,
        };
        let mut select = Select::columns("channels_v2", &["id"])
            .filter(self.covered_by(&filter.scope)?)
            .filter(shared)
            .filter(opt(filter.text.as_deref(), names_or_purpose))
            .order(Sort::asc(col("name")))
            .order(Sort::asc(col("id")))
            .limit(limit(filter.limit));
        if let Some((name, id)) = &filter.after {
            select = select.after(vec![name.into(), id.into()]);
        }
        ids(self.select(&select)?)
    }

    /// IDs of every channel in name order, or only those `member` is in.
    pub fn all_channel_ids(
        &self,
        swarm: &SwarmId,
        member: Option<&str>,
    ) -> StoreResult<Vec<String>> {
        let member = match member {
            Some(name) => self.agent_id(swarm, name)?.map_or_else(never, has_member),
            None => Condition::True,
        };
        let select = Select::columns("channels_v2", &["id"])
            .filter(eq("hidden", false))
            .filter(in_swarm(swarm))
            .filter(member)
            .order(Sort::asc(col("name")))
            .order(Sort::asc(col("id")));
        ids(self.select(&select)?)
    }

    /// IDs of the channels `owner` owns, in name order, whether or not it is
    /// still a member.
    pub fn owned_channel_ids(&self, swarm: &SwarmId, owner: &str) -> StoreResult<Vec<String>> {
        let select = Select::columns("channels_v2", &["id"])
            .filter(eq("hidden", false))
            .filter(by_id("owner", self.agent_id(swarm, owner)?))
            .filter(in_swarm(swarm))
            .order(Sort::asc(col("name")))
            .order(Sort::asc(col("id")));
        ids(self.select(&select)?)
    }

    /// IDs of every hidden channel, in name order.
    pub fn hidden_channel_ids(&self, swarm: &SwarmId) -> StoreResult<Vec<String>> {
        let select = Select::columns("channels_v2", &["id"])
            .filter(eq("hidden", true))
            .filter(in_swarm(swarm))
            .order(Sort::asc(col("name")))
            .order(Sort::asc(col("id")));
        ids(self.select(&select)?)
    }

    /// One channel as `viewer` sees it. `after_id` asks for a count of newer messages.
    pub fn channel_summary(
        &self,
        swarm: &SwarmId,
        id: &str,
        viewer: Option<&str>,
        after_id: Option<i64>,
    ) -> StoreResult<Option<ChannelSummary>> {
        self.summary(swarm, id, viewer, after_id, false)
    }

    /// One hidden channel, with no viewer; `None` if no hidden channel has
    /// this ID. [`Reader::channel_summary`] never returns a hidden channel.
    pub fn hidden_channel_summary(
        &self,
        swarm: &SwarmId,
        id: &str,
    ) -> StoreResult<Option<ChannelSummary>> {
        self.summary(swarm, id, None, None, true)
    }

    /// Up to `limit` member names, in the order they joined.
    pub fn members_by_join(
        &self,
        swarm: &SwarmId,
        channel_id: &str,
        n: usize,
    ) -> StoreResult<Vec<String>> {
        let select = Select::new(
            "memberships_v2",
            vec![Field::Value(through("agent_id", "name"))],
        )
        .filter(eq("channel_id", channel_id))
        .filter(is(through("channel_id", "swarm"), swarm.as_str()))
        .order(Sort::asc(col("joined_at")))
        .order(Sort::asc(through("agent_id", "name")))
        .limit(limit(n));
        ids(self.select(&select)?)
    }

    pub fn member_count(&self, swarm: &SwarmId, channel_id: &str) -> StoreResult<i64> {
        self.count(
            "memberships_v2",
            eq("channel_id", channel_id).and(is(through("channel_id", "swarm"), swarm.as_str())),
        )
    }

    /// Up to `limit` members in name order, after `after_name` if given.
    pub fn members_by_name(
        &self,
        swarm: &SwarmId,
        channel_id: &str,
        after_name: Option<&str>,
        n: usize,
    ) -> StoreResult<Vec<AgentRecord>> {
        let membership = Related::new("memberships_v2", "agent_id", "id").filter(
            eq("channel_id", channel_id).and(is(through("channel_id", "swarm"), swarm.as_str())),
        );
        let select = agents_select()
            .filter(Condition::exists(membership))
            .filter(self.avatars_in(swarm)?)
            .filter(opt(after_name, |a| Condition::Gt(col("name"), a.into())))
            .order(Sort::asc(col("name")))
            .limit(limit(n));
        rows(self.select(&select)?, agent_from_row)
    }

    pub fn message(&self, swarm: &SwarmId, id: i64) -> StoreResult<Option<Message>> {
        let select = messages_select()
            .filter(eq("number", id))
            .filter(in_swarm(swarm));
        self.first(&select, message_from_row)
    }

    /// Up to `limit` messages of one channel, optionally from one agent, in
    /// the order `range` gives.
    pub fn channel_messages(
        &self,
        swarm: &SwarmId,
        channel_id: &str,
        from_agent: Option<&str>,
        range: MessageRange,
        n: usize,
    ) -> StoreResult<Vec<Message>> {
        let numbers = if from_agent == Some(OPERATOR) {
            self.operator_numbers(swarm, channel_id, range, n)?
        } else {
            None
        };
        let filter = if let Some(numbers) = numbers {
            // The numbers already match the channel and author in this read.
            Condition::OneOf(col("number"), numbers)
        } else {
            eq("channel_id", channel_id).and(self.sent_by_any(swarm, from_agent)?)
        };
        let select = message_range(
            messages_select().filter(in_swarm(swarm)).filter(filter),
            range,
        );
        rows(self.select(&select.limit(limit(n)))?, message_from_row)
    }

    /// Tries the sender index first when the operator's messages may be
    /// sparse in a busy channel. A short probe exhausts the swarm's range.
    /// Operator messages in other channels can fill the probe before it
    /// finds enough matches. In that case the caller runs the original
    /// channel query after reading at most [`OPERATOR_PROBE_LIMIT`] extra
    /// index entries.
    fn operator_numbers(
        &self,
        swarm: &SwarmId,
        channel_id: &str,
        range: MessageRange,
        n: usize,
    ) -> StoreResult<Option<Vec<Value>>> {
        let select = Select::columns("messages_v2", &["number", "channel_id"])
            .filter(in_swarm(swarm))
            .filter(Condition::IsNull(col("agent_id")));
        let cap = n.min(OPERATOR_PROBE_LIMIT);
        let candidates = self.select(&message_range(select, range).limit(limit(cap)))?;
        let mut numbers = Vec::new();
        for row in &candidates {
            if row.get::<String>(1)? == channel_id {
                numbers.push(row.values()[0].clone());
            }
        }
        Ok((candidates.len() < cap || numbers.len() == n).then_some(numbers))
    }

    /// Up to `limit` messages `filter` covers, oldest first.
    pub fn newer_messages(&self, filter: &NewerFilter, n: usize) -> StoreResult<Vec<Message>> {
        self.messages_after(
            filter.scope.swarm(),
            filter.after_id,
            self.places(filter)?,
            n,
        )
    }

    pub fn count_newer_messages(&self, filter: &NewerFilter) -> StoreResult<i64> {
        self.count_after(filter.after_id, self.places(filter)?)
    }

    /// Where `filter` looks, as [`in_each`] gives it: every channel its
    /// scope covers, or those of them it lists.
    fn places(&self, filter: &NewerFilter) -> StoreResult<Vec<Condition>> {
        let Some(listed) = &filter.channel_ids else {
            return Ok(vec![self.in_scope(&filter.scope)?]);
        };
        let listed = listed.iter().map(Value::from).collect();
        let covered = Select::columns("channels_v2", &["id"])
            .filter(Condition::OneOf(col("id"), listed))
            .filter(self.covered_by(&filter.scope)?);
        let covered: Vec<String> = rows(self.select(&covered)?, |r| Ok(r.get(0)?))?;
        Ok(in_each(filter.scope.swarm(), Some(&covered)))
    }

    /// Up to `n` messages of `swarm` above `after_id` in `places`, which
    /// share none, oldest first. Of several places, each gives only its
    /// first numbers, and the messages are read once it is known which they
    /// are: they may be long, and most of them not wanted.
    fn messages_after(
        &self,
        swarm: &SwarmId,
        after_id: i64,
        places: Vec<Condition>,
        n: usize,
    ) -> StoreResult<Vec<Message>> {
        let first = |select: Select, place: Condition| {
            select
                .filter(place)
                .filter(Condition::Gt(col("number"), after_id.into()))
                .order(Sort::asc(col("number")))
                .limit(limit(n))
        };
        let mut places = places;
        if places.len() == 1
            && let Some(place) = places.pop()
        {
            return rows(
                self.select(&first(messages_select(), place))?,
                message_from_row,
            );
        }
        let mut numbers: Vec<i64> = Vec::new();
        for place in places {
            let select = first(Select::columns("messages_v2", &["number"]), place);
            numbers.extend(rows(self.select(&select)?, |r| Ok(r.get::<i64>(0)?))?);
            numbers.sort_unstable();
            numbers.truncate(n);
        }
        let select = messages_select()
            .filter(in_swarm(swarm))
            .filter(Condition::OneOf(
                col("number"),
                numbers.into_iter().map(Value::from).collect(),
            ))
            .order(Sort::asc(col("number")));
        rows(self.select(&select)?, message_from_row)
    }

    /// How many messages [`Reader::messages_after`] covers, with no limit.
    fn count_after(&self, after_id: i64, places: Vec<Condition>) -> StoreResult<i64> {
        places
            .into_iter()
            .map(|place| {
                let newer = Condition::Gt(col("number"), after_id.into());
                self.count("messages_v2", place.and(newer))
            })
            .sum()
    }

    /// The newest message `filter` covers, if any.
    pub fn latest_message_from(&self, filter: &SentFilter) -> StoreResult<Option<Message>> {
        let select = messages_select()
            .filter(self.sent_by(filter.scope.swarm(), &filter.agent)?)
            .filter(opt(filter.channel_id.as_deref(), |c| eq("channel_id", c)))
            .filter(self.in_scope(&filter.scope)?)
            .order(Sort::desc(col("number")));
        self.first(&select, message_from_row)
    }

    /// Up to `limit` messages across all channels, newest first. No rule
    /// asks it any more; the tests that pin the store's reads do.
    #[cfg(any(test, feature = "testing"))]
    pub fn recent_messages(&self, swarm: &SwarmId, n: usize) -> StoreResult<Vec<Message>> {
        let select = messages_select()
            .filter(is(through("channel_id", "hidden"), false))
            .filter(in_swarm(swarm))
            .order(Sort::desc(col("number")))
            .limit(limit(n));
        rows(self.select(&select)?, message_from_row)
    }

    pub fn message_count_from(&self, swarm: &SwarmId, agent: &str) -> StoreResult<i64> {
        self.count(
            "messages_v2",
            self.sent_by(swarm, agent)?.and(in_swarm(swarm)),
        )
    }

    /// Messages that contain every word, newest first.
    pub fn search(&self, filter: &SearchFilter) -> StoreResult<Vec<SearchHit>> {
        let mut terms = filter.words.clone();
        terms.extend(filter.phrase.clone());
        let select = Select::new(
            "messages_v2",
            vec![
                Field::Value(col("number")),
                Field::Value(col("channel_id")),
                Field::Value(through("channel_id", "name")),
                Field::Value(through("agent_id", "name")),
                Field::Value(col("created_at")),
            ],
        )
        .filter(self.in_scope(&filter.scope)?)
        .filter(opt(filter.channel_id.as_deref(), |c| eq("channel_id", c)))
        .filter(self.sent_by_any(filter.scope.swarm(), filter.from_agent.as_deref())?)
        .filter(opt(filter.after_id, |a| {
            Condition::Gt(col("number"), a.into())
        }))
        .filter(opt(filter.before_id, |b| {
            Condition::Lt(col("number"), b.into())
        }))
        .filter(opt(filter.since.as_deref(), |s| {
            Condition::Ge(col("created_at"), s.into())
        }))
        .filter(opt(filter.until.as_deref(), |u| {
            Condition::Lt(col("created_at"), u.into())
        }))
        // In a swarm, keys and numbers rise together, and a search index
        // is read by key.
        .order(Sort::desc(col("id")))
        .limit(limit(filter.limit));
        // Only this org's messages are looked through.
        let org = self.org_of(filter.scope.swarm())?;
        let hits = self.0.search_in(
            &Search {
                select,
                terms,
                excerpt: EXCERPT,
            },
            &org.as_str().into(),
        )?;
        hits.into_iter()
            .map(|hit| {
                let r = &hit.row;
                Ok(SearchHit {
                    message_id: r.get(0)?,
                    channel_id: r.get(1)?,
                    channel_name: r.get(2)?,
                    agent: author(r, 3)?,
                    created_at: r.get(4)?,
                    excerpt: hit.excerpt,
                })
            })
            .collect()
    }

    /// For each channel in `scope` with messages above `after_id`: how many,
    /// and the newest ID. The channel with the newest message comes first.
    pub fn activity(&self, scope: &ChannelScope, after_id: i64) -> StoreResult<Vec<ActivityRow>> {
        let filter = Condition::Gt(col("number"), after_id.into()).and(self.in_scope(scope)?);
        self.activity_rows(filter)
    }

    /// For every channel: how many messages it has, and its newest one's
    /// time and sender. In no particular order.
    pub fn channel_use(&self, swarm: &SwarmId) -> StoreResult<Vec<ChannelUseRecord>> {
        let newest = |column| Field::Newest {
            related: messages(swarm, Condition::True),
            by: "number",
            column,
        };
        let select = Select::new(
            "channels_v2",
            vec![
                Field::Value(col("id")),
                Field::Count(messages(swarm, Condition::True)),
                newest("created_at"),
                newest("agent_id"),
            ],
        )
        .filter(in_swarm(swarm));
        let handles = Select::columns("agents_v2", &["id", "name"]).filter(self.avatars_in(swarm)?);
        let handles: HashMap<i64, String> = self
            .select(&handles)?
            .iter()
            .map(|r| Ok((r.get(0)?, r.get(1)?)))
            .collect::<StoreResult<_>>()?;
        rows(self.select(&select)?, |r| {
            let last_message_at: Option<String> = r.get(2)?;
            let last_speaker = match (&last_message_at, r.get::<Option<i64>>(3)?) {
                (None, _) => None,
                (Some(_), None) => Some(OPERATOR.to_string()),
                (Some(_), Some(id)) => Some(handles.get(&id).cloned().ok_or_else(|| {
                    StoreError::Database(format!(
                        "a message's avatar is not in swarm {}",
                        swarm.as_str()
                    ))
                })?),
            };
            Ok(ChannelUseRecord {
                channel_id: r.get(0)?,
                message_count: r.get(1)?,
                last_message_at,
                last_speaker,
            })
        })
    }

    /// Every membership, in the order agents joined.
    pub fn memberships(&self, swarm: &SwarmId) -> StoreResult<Vec<MembershipRecord>> {
        let select = Select::new(
            "memberships_v2",
            vec![
                Field::Value(col("channel_id")),
                Field::Value(through("channel_id", "name")),
                Field::Value(through("agent_id", "name")),
            ],
        )
        .filter(is(through("channel_id", "swarm"), swarm.as_str()))
        .order(Sort::asc(col("joined_at")))
        .order(Sort::asc(col("seq")));
        rows(self.select(&select)?, |r| {
            Ok(MembershipRecord {
                channel_id: r.get(0)?,
                channel_name: r.get(1)?,
                agent: r.get(2)?,
            })
        })
    }

    /// The channel and time of every message sent at or after `since` (a
    /// stored time), oldest first. It reads only those messages, through an
    /// index on the time, however large the table.
    pub fn message_times_since(
        &self,
        swarm: &SwarmId,
        since: &str,
    ) -> StoreResult<Vec<MessageTimeRecord>> {
        let select = Select::columns("messages_v2", &["channel_id", "created_at"])
            .filter(Condition::Ge(col("created_at"), since.into()))
            .filter(in_swarm(swarm))
            .order(Sort::asc(col("created_at")))
            .order(Sort::asc(col("number")));
        rows(self.select(&select)?, |r| {
            Ok(MessageTimeRecord {
                channel_id: r.get(0)?,
                created_at: r.get(1)?,
            })
        })
    }

    /// Every server run, newest first.
    pub fn server_runs(&self) -> StoreResult<Vec<ServerRunInfo>> {
        let select = Select::columns(
            "server_runs",
            &[
                "id",
                "started_at",
                "version",
                "git_commit",
                "settings",
                "instructions_sha256",
            ],
        )
        .order(Sort::desc(col("id")));
        rows(self.select(&select)?, |r| {
            Ok(ServerRunInfo {
                id: r.get(0)?,
                started_at: r.get(1)?,
                version: r.get(2)?,
                git_commit: r.get(3)?,
                settings: r.get(4)?,
                instructions_sha256: r.get(5)?,
            })
        })
    }

    /// One channel, hidden or not, with no viewer, and whether it is hidden.
    pub fn any_channel(&self, swarm: &SwarmId, id: &str) -> StoreResult<Option<AnyChannelRecord>> {
        let select = Select::new(
            "channels_v2",
            vec![
                Field::Value(col("id")),
                Field::Value(col("name")),
                Field::Value(col("purpose")),
                Field::Value(col("is_open")),
                Field::Value(through("created_by", "name")),
                Field::Value(col("created_at")),
                Field::Count(members()),
                Field::Value(col("note")),
                Field::Value(through("note_edited_by", "name")),
                Field::Value(col("note_edited_at")),
                Field::Value(through("owner", "name")),
                Field::Value(col("hidden")),
                Field::Value(col("run_id")),
                Field::Value(col("note_run_id")),
            ],
        )
        .filter(channel_key(swarm, id));
        self.first(&select, |r| {
            Ok(AnyChannelRecord {
                summary: ChannelSummary {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    purpose: r.get(2)?,
                    open: r.get(3)?,
                    created_by: author(r, 4)?,
                    created_at: r.get(5)?,
                    member_count: r.get(6)?,
                    viewer_is_member: false,
                    new_messages: None,
                    note: ChannelNoteRecord {
                        text: r.get(7)?,
                        edited_by: r.get(8)?,
                        edited_at: r.get(9)?,
                    },
                    owner: r.get(10)?,
                },
                hidden: r.get(11)?,
                run_id: r.get(12)?,
                note_run_id: r.get(13)?,
            })
        })
    }

    /// IDs of every channel, hidden ones included, whose name or purpose
    /// contains `text` if given, after `after` (name, ID) if given, in name
    /// order.
    pub fn any_channel_ids(
        &self,
        swarm: &SwarmId,
        text: Option<&str>,
        after: Option<&(String, String)>,
        n: usize,
    ) -> StoreResult<Vec<String>> {
        let mut select = Select::columns("channels_v2", &["id"])
            .filter(in_swarm(swarm))
            .filter(opt(text, names_or_purpose))
            .order(Sort::asc(col("name")))
            .order(Sort::asc(col("id")))
            .limit(limit(n));
        if let Some((name, id)) = after {
            select = select.after(vec![name.into(), id.into()]);
        }
        ids(self.select(&select)?)
    }

    /// As [`Reader::activity`], for every channel, hidden ones included.
    pub fn any_activity(&self, swarm: &SwarmId, after_id: i64) -> StoreResult<Vec<ActivityRow>> {
        self.activity_rows(Condition::Gt(col("number"), after_id.into()).and(in_swarm(swarm)))
    }

    /// Up to `limit` messages with IDs above `after_id` in any channel,
    /// hidden ones included, or only in `channel_ids` if given; oldest first.
    pub fn any_newer_messages(
        &self,
        swarm: &SwarmId,
        after_id: i64,
        channel_ids: Option<&[String]>,
        n: usize,
    ) -> StoreResult<Vec<Message>> {
        self.messages_after(swarm, after_id, in_each(swarm, channel_ids), n)
    }

    /// How many messages [`Reader::any_newer_messages`] covers, with no limit.
    pub fn count_any_newer_messages(
        &self,
        swarm: &SwarmId,
        after_id: i64,
        channel_ids: Option<&[String]>,
    ) -> StoreResult<i64> {
        self.count_after(after_id, in_each(swarm, channel_ids))
    }
}

/// The messages of `swarm` in the channels listed, as one condition for each
/// channel, or in the whole swarm if no list is given. No message meets two.
/// Asked about several channels at once, SQLite walks every newer message of
/// the swarm; asked about one, it goes by that channel.
fn in_each(swarm: &SwarmId, channel_ids: Option<&[String]>) -> Vec<Condition> {
    let Some(ids) = channel_ids else {
        return vec![in_swarm(swarm)];
    };
    // A channel listed twice is asked about once.
    let ids: BTreeSet<&str> = ids.iter().map(String::as_str).collect();
    ids.into_iter()
        .map(|id| eq("channel_id", id).and(in_swarm(swarm)))
        .collect()
}

impl Writer<'_> {
    /// Takes the next of the numbers that the row of `table` whose `key` is
    /// `of` counts. A write runs as if alone, so none is given twice, and
    /// one that fails gives none.
    fn take_next(&self, table: &'static str, key: &'static str, of: &str) -> StoreResult<i64> {
        let counter = || eq(key, of);
        let select = Select::columns(table, &["next"]).filter(counter());
        let next: i64 = self
            .first(&select, |r| Ok(r.get(0)?))?
            .ok_or_else(|| StoreError::Database(format!("{table} has no row for {of}")))?;
        let after = next
            .checked_add(1)
            .ok_or_else(|| StoreError::Database(format!("{table} has no number left for {of}")))?;
        self.0
            .update(&Update::new(table, counter()).set("next", after))?;
        Ok(next)
    }

    /// Saves a new version, by the admin agent named `saved_by_admin`, or by
    /// the human operator when it is `None`.
    pub fn append_server_announcement(
        &self,
        text: &str,
        at: &str,
        run_id: i64,
        saved_by_admin: Option<&str>,
    ) -> StoreResult<ServerAnnouncement> {
        let version = self.0.insert(
            &Insert::new("operator_instructions")
                .value("text", text)
                .value("saved_at", at)
                .value("run_id", run_id)
                .value("saved_by_admin", saved_by_admin),
        )?;
        Ok(ServerAnnouncement {
            version: version
                .ok_or_else(|| StoreError::Database("no version was assigned".into()))?,
            text: text.into(),
            saved_at: at.into(),
            run_id,
            saved_by_admin: saved_by_admin.map(str::to_string),
        })
    }

    /// Adds a lane to `org`, with no versions yet. Add its first version in the same
    /// write with [`Writer::append_lane_version`].
    pub fn insert_lane(&self, org: &OrgId, name: &str, at: &str, run_id: i64) -> StoreResult<()> {
        let id = self.take_next("id_counters", "name", LANE_IDS)?;
        self.0.insert(
            &Insert::new("lanes_v2")
                .value("id", id)
                .value("org", org.as_str())
                .value("name", name)
                .value("created_at", at)
                .value("run_id", run_id),
        )?;
        Ok(())
    }

    /// Saves the lane's next version: one more than its newest, or 1.
    pub fn append_lane_version(
        &self,
        org: &OrgId,
        v: &NewLaneVersionRecord,
    ) -> StoreResult<LaneVersionRecord> {
        let lane = self.require_lane(org, &v.lane)?;
        let newest = self.select(
            &Select::new("lanes_v2", vec![Field::Max(versions(), "version")])
                .filter(eq("id", lane)),
        )?;
        let newest: Option<i64> = match newest.first() {
            Some(r) => r.get(0)?,
            None => None,
        };
        let version = newest.unwrap_or(0) + 1;
        self.0.insert(
            &Insert::new("lane_versions_v2")
                .value("lane_id", lane)
                .value("version", version)
                .value("description", v.description.as_str())
                .value("text", v.text.as_str())
                .value("saved_at", v.saved_at.as_str())
                .value("run_id", v.run_id)
                .value("saved_by_admin", v.saved_by_admin.as_deref())
                .value(
                    "source_folder",
                    v.source.as_ref().map(|s| s.folder.as_str()),
                )
                .value(
                    "source_commit",
                    v.source.as_ref().and_then(|s| s.commit.as_deref()),
                ),
        )?;
        Ok(LaneVersionRecord {
            version,
            description: v.description.clone(),
            text: v.text.clone(),
            saved_at: v.saved_at.clone(),
            run_id: v.run_id,
            saved_by_admin: v.saved_by_admin.clone(),
            source: v.source.clone(),
        })
    }

    /// Marks the lane retired.
    pub fn retire_lane(
        &self,
        org: &OrgId,
        name: &str,
        retired: &LaneRetiredRecord,
    ) -> StoreResult<()> {
        self.0.update(
            &Update::new(
                "lanes_v2",
                Condition::All(vec![
                    eq("org", org.as_str()),
                    eq("name", name),
                    Condition::IsNull(col("retired_at")),
                ]),
            )
            .set("retired_at", retired.at.as_str())
            .set("retired_run_id", retired.run_id)
            .set("retired_by_admin", retired.by_admin.as_deref()),
        )?;
        Ok(())
    }

    /// Adds a swarm to `org`, made at `at` by the server run `run_id`. It starts
    /// with no avatars or channels, and its first message is number 1. A
    /// swarm is never deleted.
    pub fn insert_swarm(
        &self,
        org: &OrgId,
        swarm: &SwarmId,
        at: &str,
        run_id: i64,
    ) -> StoreResult<()> {
        self.0.insert(
            &Insert::new("swarms")
                .value("id", swarm.as_str())
                .value("created_at", at)
                .value("run_id", run_id)
                .value("org", org.as_str()),
        )?;
        self.0.insert(
            &Insert::new("message_numbers")
                .value("swarm", swarm.as_str())
                .value("next", 1_i64),
        )?;
        Ok(())
    }

    /// Adds an avatar to `swarm`, owned by the user `owner`, whose org must
    /// be the swarm's.
    pub fn insert_agent(
        &self,
        swarm: &SwarmId,
        owner: &UserId,
        agent: &NewAgentRecord,
    ) -> StoreResult<()> {
        let org = self.org_of(swarm)?;
        let user = eq("id", owner.as_str()).and(eq("org", org.as_str()));
        if !self.exists("users", user)? {
            return Err(outside(
                swarm,
                &format!("user {} with an avatar", owner.as_str()),
            ));
        }
        let id = self.take_next("id_counters", "name", AGENT_IDS)?;
        self.0.insert(
            &Insert::new("agents_v2")
                .value("id", id)
                .value("org", org.as_str())
                .value("owner", owner.as_str())
                .value("name", agent.name.as_str())
                .value("token_hash", agent.token_hash.as_deref())
                .value("recovery_hash", agent.recovery_hash.as_deref())
                .value("created_at", agent.created_at.as_str())
                .value("last_seen", agent.last_seen.as_deref())
                .value("run_id", agent.run_id)
                .value("swarm", swarm.as_str()),
        )?;
        Ok(())
    }

    /// Replaces the authentication token, keeping the avatar.
    pub fn set_token_hash(&self, swarm: &SwarmId, name: &str, hash: &[u8]) -> StoreResult<()> {
        self.0
            .update(&Update::new("agents_v2", self.avatar(swarm, name)?).set("token_hash", hash))?;
        Ok(())
    }

    /// Replaces the hashed recovery code; the old code stops working.
    pub fn set_recovery_hash(&self, swarm: &SwarmId, name: &str, hash: &[u8]) -> StoreResult<()> {
        self.0.update(
            &Update::new("agents_v2", self.avatar(swarm, name)?).set("recovery_hash", hash),
        )?;
        Ok(())
    }

    /// Saves `entry` in the memory of the avatar `agent`, replacing any
    /// entry with its name.
    pub fn save_memory_entry(
        &self,
        swarm: &SwarmId,
        agent: &str,
        entry: &MemoryEntryRecord,
    ) -> StoreResult<()> {
        let agent = self.require_agent(swarm, agent)?;
        self.0.save(
            &Insert::new("memory_entries_v2")
                .value("agent_id", agent)
                .value("name", entry.name.as_str())
                .value("text", entry.text.as_str())
                .value("saved_at", entry.saved_at.as_str())
                .value("run_id", entry.run_id),
        )?;
        Ok(())
    }

    /// Deletes the entry named `name` from the memory of the avatar `agent`.
    /// False if there was none.
    pub fn delete_memory_entry(
        &self,
        swarm: &SwarmId,
        agent: &str,
        name: &str,
    ) -> StoreResult<bool> {
        let deleted = self.0.delete(&Delete::new(
            "memory_entries_v2",
            by_id("agent_id", self.agent_id(swarm, agent)?).and(eq("name", name)),
        ))?;
        Ok(deleted > 0)
    }

    pub fn set_last_seen(&self, swarm: &SwarmId, name: &str, at: &str) -> StoreResult<()> {
        self.0
            .update(&Update::new("agents_v2", self.avatar(swarm, name)?).set("last_seen", at))?;
        Ok(())
    }

    /// Replaces the agent's description. `None` clears it.
    pub fn set_description(
        &self,
        swarm: &SwarmId,
        name: &str,
        description: Option<&str>,
    ) -> StoreResult<()> {
        self.0.update(
            &Update::new("agents_v2", self.avatar(swarm, name)?).set("description", description),
        )?;
        Ok(())
    }

    /// Replaces the last observed MCP client, or clears it when unavailable.
    pub fn set_agent_client(
        &self,
        swarm: &SwarmId,
        name: &str,
        client: Option<&AgentClient>,
    ) -> StoreResult<()> {
        self.0.update(
            &Update::new("agents_v2", self.avatar(swarm, name)?)
                .set("client_name", client.map(|c| c.name.as_str()))
                .set("client_version", client.map(|c| c.version.as_str()))
                .set("client_recorded_at", client.map(|c| c.recorded_at.as_str()))
                .set("client_run_id", client.map(|c| c.run_id)),
        )?;
        Ok(())
    }

    /// Replaces the lane the agent holds. `None` drops it.
    pub fn set_agent_lane(
        &self,
        swarm: &SwarmId,
        name: &str,
        lane: Option<&TakenLaneRecord>,
    ) -> StoreResult<()> {
        let lane_id = match lane {
            Some(l) => Some(self.require_lane(&self.org_of(swarm)?, &l.lane)?),
            None => None,
        };
        self.0.update(
            &Update::new("agents_v2", self.avatar(swarm, name)?)
                .set("lane_id", lane_id)
                .set("lane_version", lane.map(|l| l.version))
                .set("lane_taken_at", lane.map(|l| l.taken_at.as_str()))
                .set("lane_run_id", lane.map(|l| l.run_id)),
        )?;
        Ok(())
    }

    /// Marks the agent's token as revoked at `at`.
    pub fn set_revoked(&self, swarm: &SwarmId, name: &str, at: &str) -> StoreResult<()> {
        self.0
            .update(&Update::new("agents_v2", self.avatar(swarm, name)?).set("revoked_at", at))?;
        Ok(())
    }

    pub fn insert_channel(&self, swarm: &SwarmId, channel: &NewChannelRecord) -> StoreResult<()> {
        let org = self.org_of(swarm)?;
        let created_by = self.require_author(swarm, &channel.created_by)?;
        let owner = match &channel.owner {
            Some(owner) => Some(self.require_agent(swarm, owner)?),
            None => None,
        };
        self.0.insert(
            &Insert::new("channels_v2")
                .value("org", org.as_str())
                .value("id", channel.id.as_str())
                .value("name", channel.name.as_str())
                .value("purpose", channel.purpose.as_deref())
                .value("is_open", channel.open)
                .value("created_by", created_by)
                .value("created_at", channel.created_at.as_str())
                .value("owner", owner)
                .value("run_id", channel.run_id)
                .value("swarm", swarm.as_str()),
        )?;
        Ok(())
    }

    pub fn set_purpose(
        &self,
        swarm: &SwarmId,
        channel_id: &str,
        purpose: Option<&str>,
    ) -> StoreResult<()> {
        self.0.update(
            &Update::new("channels_v2", channel_key(swarm, channel_id)).set("purpose", purpose),
        )?;
        Ok(())
    }

    pub fn set_channel_open(
        &self,
        swarm: &SwarmId,
        channel_id: &str,
        open: bool,
    ) -> StoreResult<()> {
        self.0.update(
            &Update::new("channels_v2", channel_key(swarm, channel_id)).set("is_open", open),
        )?;
        Ok(())
    }

    /// Hides a channel and removes its memberships, retaining its messages.
    pub fn hide_channel(&self, swarm: &SwarmId, channel_id: &str) -> StoreResult<()> {
        let hidden = self.0.update(
            &Update::new("channels_v2", channel_key(swarm, channel_id)).set("hidden", true),
        )?;
        if hidden > 0 {
            self.0
                .delete(&Delete::new("memberships_v2", eq("channel_id", channel_id)))?;
        }
        Ok(())
    }

    /// Replaces the channel's owner. `None` leaves it with no owner.
    pub fn set_owner(
        &self,
        swarm: &SwarmId,
        channel_id: &str,
        owner: Option<&str>,
    ) -> StoreResult<()> {
        let owner = match owner {
            Some(owner) => Some(self.require_agent(swarm, owner)?),
            None => None,
        };
        self.0.update(
            &Update::new("channels_v2", channel_key(swarm, channel_id)).set("owner", owner),
        )?;
        Ok(())
    }

    /// Hides and revokes an avatar, removing its memberships and channel
    /// ownerships but retaining messages.
    pub fn hide_agent(&self, swarm: &SwarmId, name: &str, at: &str) -> StoreResult<()> {
        let Some(id) = self.agent_id(swarm, name)? else {
            return Ok(());
        };
        self.0.update(
            &Update::new("agents_v2", eq("id", id))
                .set("hidden", true)
                .set_if_null("revoked_at", at),
        )?;
        self.0
            .delete(&Delete::new("memberships_v2", eq("agent_id", id)))?;
        self.0.update(
            &Update::new("channels_v2", eq("owner", id).and(in_swarm(swarm)))
                .set("owner", Value::Null),
        )?;
        Ok(())
    }

    pub fn set_note(
        &self,
        swarm: &SwarmId,
        channel_id: &str,
        edit: &NoteEditRecord,
    ) -> StoreResult<()> {
        let editor = self.require_agent(swarm, &edit.editor)?;
        self.0.update(
            &Update::new("channels_v2", channel_key(swarm, channel_id))
                .set("note", edit.text.as_str())
                .set("note_edited_by", editor)
                .set("note_edited_at", edit.at.as_str())
                .set("note_run_id", edit.run_id),
        )?;
        Ok(())
    }

    /// Adds a member. Adding one already there does nothing.
    pub fn add_member(
        &self,
        swarm: &SwarmId,
        channel_id: &str,
        agent: &str,
        joined_at: &str,
    ) -> StoreResult<()> {
        self.require_channel(swarm, channel_id)?;
        let agent = self.require_agent(swarm, agent)?;
        self.0.insert_unless_present(
            &Insert::new("memberships_v2")
                .value("channel_id", channel_id)
                .value("agent_id", agent)
                .value("joined_at", joined_at),
        )?;
        Ok(())
    }

    pub fn remove_member(&self, swarm: &SwarmId, channel_id: &str, agent: &str) -> StoreResult<()> {
        self.0.delete(&Delete::new(
            "memberships_v2",
            Condition::All(vec![
                eq("channel_id", channel_id),
                by_id("agent_id", self.agent_id(swarm, agent)?),
                is(through("channel_id", "swarm"), swarm.as_str()),
            ]),
        ))?;
        Ok(())
    }

    /// Stores a message and returns its ID: the next number in its swarm.
    pub fn insert_message(&self, swarm: &SwarmId, message: &NewMessageRecord) -> StoreResult<i64> {
        self.require_channel(swarm, &message.channel_id)?;
        let org = self.org_of(swarm)?;
        let agent = self.require_author(swarm, &message.agent)?;
        let number = self.take_next("message_numbers", "swarm", swarm.as_str())?;
        self.0.insert(
            &Insert::new("messages_v2")
                .value("org", org.as_str())
                .value("swarm", swarm.as_str())
                .value("number", number)
                .value("channel_id", message.channel_id.as_str())
                .value("agent_id", agent)
                .value("body", message.body.as_str())
                .value("created_at", message.created_at.as_str())
                .value("run_id", message.run_id),
        )?;
        Ok(number)
    }

    /// Records a server start and returns its new ID.
    pub fn insert_server_run(&self, run: &NewServerRunRecord) -> StoreResult<i64> {
        let id = self.0.insert(
            &Insert::new("server_runs")
                .value("started_at", run.started_at.as_str())
                .value("version", run.version.as_str())
                .value("git_commit", run.git_commit.as_str())
                .value("settings", run.settings.as_str())
                .value("instructions_sha256", run.instructions_sha256.as_str()),
        )?;
        id.ok_or_else(|| StoreError::Database("no run ID was assigned".into()))
    }
}

fn channel_key(swarm: &SwarmId, id: &str) -> Condition {
    eq("id", id).and(in_swarm(swarm))
}
