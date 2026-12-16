//! Change log rows, scoped pages, and bounded removal of old rows.

#[cfg(feature = "multi_org")]
use super::Reader;
use super::{StoreResult, Writer};
use crate::ChangeLogRetention;
#[cfg(feature = "multi_org")]
use kkt_api_agent::Page;
use kkt_api_agent::{OrgId, SwarmId, UserId};
#[cfg(feature = "multi_org")]
use kkt_api_operator::ChangeRecord;
use kkt_clock::Time;
use kkt_db::{Condition, Delete, Insert, Select, Sort, Value, col};
#[cfg(feature = "multi_org")]
use kkt_db::{Count, Field, Row, through};

const TABLE: &str = "change_log";
const PRUNE_BATCH: u64 = 100;

#[derive(Clone, Copy)]
pub(crate) struct NewChange<'a> {
    pub(crate) at: Time,
    pub(crate) run_id: Option<i64>,
    pub(crate) user: Option<&'a UserId>,
    pub(crate) avatar_id: Option<i64>,
    pub(crate) org: Option<&'a OrgId>,
    pub(crate) swarm: Option<&'a SwarmId>,
    pub(crate) surface: &'a str,
    pub(crate) kind: &'a str,
    pub(crate) subject: &'a str,
}

impl Writer<'_> {
    pub(crate) fn record_change(
        &self,
        change: NewChange<'_>,
        retention: Option<ChangeLogRetention>,
    ) -> StoreResult<()> {
        self.0.insert(
            &Insert::new(TABLE)
                .value("at", change.at.to_text())
                .value("run_id", change.run_id)
                .value("user", change.user.map(UserId::as_str))
                .value("agent_id", change.avatar_id)
                .value("org", change.org.map(OrgId::as_str))
                .value("swarm", change.swarm.map(SwarmId::as_str))
                .value("surface", change.surface)
                .value("kind", change.kind)
                .value("subject", change.subject),
        )?;
        if let Some(cutoff) = retention.and_then(|retention| retention.cutoff(change.at)) {
            let rows = self.0.select(
                &Select::columns(TABLE, &["id"])
                    .filter(Condition::Lt(col("at"), cutoff.into()))
                    .order(Sort::asc(col("at")))
                    .order(Sort::asc(col("id")))
                    .limit(PRUNE_BATCH),
            )?;
            let ids = rows
                .iter()
                .map(|row| row.get::<i64>(0).map(Value::from))
                .collect::<Result<Vec<_>, _>>()?;
            if !ids.is_empty() {
                self.0
                    .delete(&Delete::new(TABLE, Condition::OneOf(col("id"), ids)))?;
            }
        }
        Ok(())
    }
}

#[cfg(feature = "multi_org")]
pub(crate) enum ChangeScope {
    Swarm(SwarmId),
    Org(OrgId),
    Server,
}

#[cfg(feature = "multi_org")]
impl ChangeScope {
    fn filter(&self) -> Condition {
        match self {
            Self::Swarm(swarm) => Condition::Eq(col("swarm"), swarm.as_str().into()),
            Self::Org(org) => Condition::Eq(col("org"), org.as_str().into()),
            Self::Server => Condition::True,
        }
    }
}

/// A row's time and its one-based place among rows at that time in scope.
/// Counting from the oldest row keeps the position fixed as new rows arrive.
#[cfg(feature = "multi_org")]
pub(crate) struct ChangeCursor {
    at: String,
    ordinal: i64,
}

#[cfg(feature = "multi_org")]
impl ChangeCursor {
    pub(crate) fn decode(text: &str) -> Option<Self> {
        let (at, ordinal) = text.rsplit_once('.')?;
        let time = Time::from_text(at)?;
        let ordinal: i64 = ordinal.parse().ok()?;
        (ordinal > 0 && time.to_text() == at).then(|| Self {
            at: at.into(),
            ordinal,
        })
    }

    fn encode(&self) -> String {
        format!("{}.{}", self.at, self.ordinal)
    }
}

#[cfg(feature = "multi_org")]
impl Reader<'_> {
    /// The next page. `None` means the requested cursor position does not
    /// exist in this scope.
    pub(crate) fn change_page(
        &self,
        scope: ChangeScope,
        cutoff: Option<&str>,
        limit: usize,
        cursor: Option<ChangeCursor>,
    ) -> StoreResult<Option<Page<ChangeRecord>>> {
        if limit == 0
            || cursor
                .as_ref()
                .is_some_and(|cursor| cutoff.is_some_and(|cutoff| cursor.at.as_str() < cutoff))
        {
            return Ok(Some(Page {
                items: Vec::new(),
                next_cursor: None,
            }));
        }

        let scope = scope.filter();
        let kept = cutoff.map_or(Condition::True, |at| Condition::Ge(col("at"), at.into()));
        let mut select = Select::new(
            TABLE,
            vec![
                Field::Value(col("id")),
                Field::Value(col("at")),
                Field::Value(col("user")),
                Field::Value(through("agent_id", "name")),
                Field::Value(col("org")),
                Field::Value(col("swarm")),
                Field::Value(col("surface")),
                Field::Value(col("kind")),
                Field::Value(col("subject")),
            ],
        )
        .filter(scope.clone().and(kept))
        .order(Sort::desc(col("at")))
        .order(Sort::desc(col("id")))
        .limit(u64::try_from(limit.saturating_add(1)).unwrap_or(u64::MAX));
        if let Some(cursor) = cursor {
            let same_time = scope
                .clone()
                .and(Condition::Eq(col("at"), cursor.at.as_str().into()));
            let Some(id) = self.change_at_rank(same_time, cursor.ordinal)? else {
                return Ok(None);
            };
            select = select.after(vec![cursor.at.into(), id.into()]);
        }

        let mut rows = self.0.select(&select)?;
        let more = rows.len() > limit;
        rows.truncate(limit);
        let next_cursor = if let (true, Some(last)) = (more, rows.last()) {
            let at: String = last.get(1)?;
            let same_time = scope.and(Condition::Eq(col("at"), at.as_str().into()));
            let ordinal = self.change_rank(same_time, last.get(0)?)?;
            Some(ChangeCursor { at, ordinal }.encode())
        } else {
            None
        };
        let items = rows
            .iter()
            .map(change_from_row)
            .collect::<StoreResult<_>>()?;
        Ok(Some(Page { items, next_cursor }))
    }

    fn change_rank(&self, same_time: Condition, id: i64) -> StoreResult<i64> {
        Ok(self.0.count(&Count {
            table: TABLE,
            filter: same_time.and(Condition::Le(col("id"), id.into())),
        })?)
    }

    /// Seek the ordinal through the scoped index without reading or
    /// allocating every row through that position.
    fn change_at_rank(&self, same_time: Condition, ordinal: i64) -> StoreResult<Option<i64>> {
        let from = Select::columns(TABLE, &["id"]).filter(same_time.clone());
        let Some(last) = self.0.first(&from.clone().order(Sort::desc(col("id"))))? else {
            return Ok(None);
        };
        let mut hi = last.get(0)?;
        if self.change_rank(same_time.clone(), hi)? < ordinal {
            return Ok(None);
        }
        let Some(first) = self.0.first(&from.order(Sort::asc(col("id"))))? else {
            return Ok(None);
        };
        let mut lo = first.get(0)?;
        while lo < hi {
            let mid = i64::midpoint(lo, hi);
            if self.change_rank(same_time.clone(), mid)? < ordinal {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(Some(lo))
    }
}

#[cfg(feature = "multi_org")]
fn change_from_row(row: &Row) -> StoreResult<ChangeRecord> {
    Ok(ChangeRecord {
        at: row.get(1)?,
        user: row.get::<Option<String>>(2)?.map(UserId::new),
        avatar: row.get(3)?,
        org: row.get::<Option<String>>(4)?.map(OrgId::new),
        swarm: row.get::<Option<String>>(5)?.map(SwarmId::new),
        surface: row.get(6)?,
        kind: row.get(7)?,
        subject: row.get(8)?,
    })
}
