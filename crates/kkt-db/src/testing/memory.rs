//! A database held in memory that keeps the whole contract: the stand-in
//! for tests, and the plainest statement of what each operation means.
//! It is slow on purpose: every change works on a copy of the whole
//! database, which replaces it only if the change keeps every constraint.

use super::partition_index::{IndexCorruption, IndexFaults, PartitionIndex};
use super::{CheckedPlace, Faults};
use crate::search::{Found, Indexer, Reindex, Terms, Words};
use crate::{
    Assign, Backend, BackendConnection, CheckedMigration, CheckedStep, Column, Condition,
    Constraint, ConstraintKind, Count, DbError, Delete, Done, Evolve, EvolveChecked, Field, Group,
    Insert, Operand, OrderBy, Plan, Related, Row, Schema, Select, Set, Sort, Step, Table, Update,
    Upgrade, Value, Work,
};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Clone, Debug, Default)]
struct State {
    schema: Schema,
    /// Each table's rows, each with a value per column in the table's
    /// column order, oldest first.
    data: BTreeMap<&'static str, Data>,
    versions: BTreeMap<&'static str, u32>,
}

#[derive(Clone, Debug, Default)]
struct Data {
    rows: Vec<Vec<Value>>,
    /// Each row's indexed words, beside `rows`: those kkt-db handed with
    /// the write that last set the row's searchable column, or none.
    words: Vec<Option<Words>>,
    /// The largest increasing key ever assigned.
    last_key: i64,
    // Stable row IDs for partitioned indexes, in row order.
    rowids: Vec<i64>,
    partitions: PartitionIndex,
}

impl Data {
    fn backfill_partitions(&mut self, at: usize, text: usize) -> Result<(), DbError> {
        let indexer = Indexer::new();
        for (rowid, row) in (1..).zip(&self.rows) {
            self.rowids.push(rowid);
            let partition = partition_text(&row[at])?;
            let words = match &row[text] {
                Value::Text(text) => Some(indexer.words(text)),
                _ => None,
            };
            self.partitions.put(partition, rowid, words);
        }
        Ok(())
    }

    fn reindex(
        &mut self,
        partition: Option<usize>,
        at: usize,
        index: &Reindex,
        was_null: bool,
        added: bool,
    ) -> Result<(), DbError> {
        if let Some(partition) = partition {
            if added {
                let rowid = self
                    .rowids
                    .last()
                    .copied()
                    .unwrap_or(0)
                    .checked_add(1)
                    .ok_or_else(|| {
                        DbError::Backend("partitioned index exhausted its row IDs".into())
                    })?;
                self.rowids.push(rowid);
            }
            let partition = partition_text(&self.rows[at][partition])?;
            let rowid = self.rowids[at];
            match index {
                Reindex::Set(words) => self.partitions.put(partition, rowid, words.clone()),
                Reindex::SetIfNull(words) if was_null => {
                    self.partitions.put(partition, rowid, Some(words.clone()))
                }
                _ if added => self.partitions.put(partition, rowid, None),
                _ => {}
            }
        } else {
            reindex(&mut self.words, at, index, was_null);
        }
        Ok(())
    }
}

fn partition_text(value: &Value) -> Result<&str, DbError> {
    match value {
        Value::Text(text) => Ok(text),
        _ => Err(DbError::Backend(
            "a search partition is missing its text".into(),
        )),
    }
}

/// Where an in-memory database lives. Opening the same place again, as a
/// program does on restart, finds what was written there.
#[derive(Clone, Default)]
pub struct MemoryPlace {
    drop_faults: Faults,
    index_faults: IndexFaults,
    state: Arc<Mutex<State>>,
}

impl MemoryPlace {
    pub fn new() -> MemoryPlace {
        MemoryPlace::default()
    }

    /// Brings the database here up to date with `sets` and opens it.
    pub fn open(&self, sets: &[Set]) -> Result<Arc<dyn Backend>, DbError> {
        self.migrate(sets)?;
        Ok(Arc::new(MemoryBackend {
            state: self.state.clone(),
        }))
    }

    #[cfg(test)]
    pub(super) fn postings_visited(&self, table: &str) -> usize {
        self.lock()
            .unwrap()
            .data
            .get(table)
            .map_or(0, |data| data.partitions.postings_visited())
    }

    #[cfg(test)]
    pub(super) fn load_search_fixture(
        &self,
        name: &str,
        rows: impl IntoIterator<Item = Vec<Value>>,
    ) {
        let mut state = self.lock().unwrap();
        let table = state.schema.require(name).unwrap();
        let text = position(table, table.search.unwrap()).unwrap();
        let partition = position(table, state.schema.search_partition(name).unwrap()).unwrap();
        let data = state.data.get_mut(name).unwrap();
        data.rows.extend(rows);
        // Backfill once, so the slow stand-in does not copy and validate
        // the whole fixture anew for each of its ten thousand rows.
        data.rowids.clear();
        data.partitions = PartitionIndex::default();
        data.backfill_partitions(partition, text).unwrap();
        check_all(&state).unwrap();
    }

    /// Brings the database up to date with plans and opens it.
    pub fn open_plans(&self, plans: &[Plan]) -> Result<Arc<dyn Backend>, DbError> {
        self.migrate_plans(plans)?;
        Ok(Arc::new(MemoryBackend {
            state: self.state.clone(),
        }))
    }

    fn lock(&self) -> Result<MutexGuard<'_, State>, DbError> {
        lock(&self.state)
    }
}

fn lock(state: &Mutex<State>) -> Result<MutexGuard<'_, State>, DbError> {
    state
        .lock()
        .map_err(|_| DbError::Backend("the in-memory database's lock is poisoned".into()))
}

impl Evolve for MemoryPlace {
    fn version(&self, set: &'static str) -> Result<u32, DbError> {
        Ok(self.lock()?.versions.get(set).copied().unwrap_or(0))
    }

    fn apply(
        &self,
        set: &'static str,
        version: u32,
        before: &Schema,
        after: &Schema,
        steps: &[Step],
    ) -> Result<(), DbError> {
        let mut guard = self.lock()?;
        let mut state = guard.clone();
        if &state.schema != before {
            return Err(DbError::Backend(
                "the database's tables are not what the migrations say they were".into(),
            ));
        }
        for step in steps {
            apply_step(&mut state, step)?;
        }
        if !state.schema.same_definition(after) {
            return Err(DbError::Backend(
                "the migration's steps do not add up to its schema".into(),
            ));
        }
        state.schema = after.clone();
        state.versions.insert(set, version);
        *guard = state;
        Ok(())
    }
}

impl State {
    fn run(
        &mut self,
        write: bool,
        run: impl FnOnce(&crate::Connection) -> Result<(), DbError>,
    ) -> Result<(), DbError> {
        let schema = self.schema.clone();
        let connection = MemoryConnection {
            state: RefCell::new(std::mem::take(self)),
            write,
        };
        run(&connection.connection(&schema))?;
        *self = connection.state.into_inner();
        Ok(())
    }

    fn last_key(&self, table: &str) -> Result<i64, DbError> {
        self.data
            .get(table)
            .map(|data| data.last_key)
            .ok_or_else(|| DbError::Backend(format!("the key counter for {table} is missing")))
    }
}

fn apply_step(state: &mut State, step: &Step) -> Result<(), DbError> {
    let mut schema = state.schema.clone();
    step.apply_to(&mut schema)?;
    match step {
        Step::AddTable(table) => {
            state.data.insert(table.name, Data::default());
        }
        Step::AddColumn { table, column } => {
            let fill = column.default.clone().unwrap_or(Value::Null);
            if let Some(data) = state.data.get_mut(table) {
                for row in &mut data.rows {
                    row.push(fill.clone());
                }
            }
        }
        Step::AddSearch { table, column } => {
            let at = position(schema.require(table)?, column)?;
            if let Some(data) = state.data.get_mut(table) {
                let indexer = Indexer::new();
                data.words = data
                    .rows
                    .iter()
                    .map(|row| match &row[at] {
                        Value::Text(text) => Some(indexer.words(text)),
                        _ => None,
                    })
                    .collect();
            }
        }
        Step::AddIndex { .. } | Step::AddConstraint { .. } | Step::Fill { .. } => {}
    }
    state.schema = schema;
    if let Step::Fill { run, .. } = step {
        state.run(true, run)?;
    }
    check_all(state)
}

impl EvolveChecked for MemoryPlace {
    fn apply_checked(
        &self,
        set: &'static str,
        version: u32,
        before: &Schema,
        after: &Schema,
        migration: &CheckedMigration,
    ) -> Result<(), DbError> {
        let replacement = migration.prepare(before)?;
        if !replacement.after().same_definition(after) {
            return Err(DbError::Schema(
                "the declared replacement disagrees with the final schema".into(),
            ));
        }
        let mut guard = self.lock()?;
        if &guard.schema != before
            || guard.versions.get(set).copied().unwrap_or(0).checked_add(1) != Some(version)
        {
            return Err(DbError::Schema(
                "the checked migration no longer matches the database".into(),
            ));
        }
        let mut state = guard.clone();
        for step in &migration.steps {
            apply_step(&mut state, step)?;
        }
        state.schema = replacement.during().clone();
        for step in &migration.checked {
            if let CheckedStep::AddSearch {
                table,
                column,
                partition,
            } = step
            {
                let declared = state.schema.require(table)?;
                let data = state.data.entry(table).or_default();
                data.backfill_partitions(
                    position(declared, partition)?,
                    position(declared, column)?,
                )?;
            }
        }
        check_all(&state)?;

        let mut counters = Vec::new();
        for pair in &migration.pairs {
            let counter = if pair.carry_key {
                state.last_key(pair.old)?
            } else {
                0
            };
            state.schema = replacement.copy_schema(pair, counter);
            state.run(true, pair.copy)?;
            counters.push(counter);
        }
        state.schema = replacement.during().clone();
        for (pair, &counter) in migration.pairs.iter().zip(&counters) {
            if pair.carry_key {
                let Some(new) = state.data.get_mut(pair.new) else {
                    return Err(DbError::Backend(format!(
                        "the key counter for {} is missing",
                        pair.new
                    )));
                };
                new.last_key = new.last_key.max(counter);
                if state.last_key(pair.new)? != counter || state.last_key(pair.old)? != counter {
                    return Err(super::counter_not_carried(pair));
                }
            }
        }
        for step in &migration.checked {
            if let CheckedStep::AddSearch {
                table, partition, ..
            } = step
            {
                let at = position(state.schema.require(table)?, partition)?;
                let data = state.data.entry(table).or_default();
                self.index_faults.apply(table, &mut data.partitions)?;
                let rows = data
                    .rows
                    .iter()
                    .enumerate()
                    .map(|(i, row)| {
                        let id = data.rowids.get(i).copied().ok_or_else(|| {
                            DbError::Backend(format!("a row of {table} lacks an index ID"))
                        })?;
                        Ok((partition_text(&row[at])?, id))
                    })
                    .collect::<Result<Vec<_>, DbError>>()?;
                data.partitions.verify(table, rows)?;
            }
        }
        for (pair, counter) in migration.pairs.iter().zip(counters) {
            state.run(false, |connection| {
                replacement.check(pair, connection, counter)
            })?;
        }
        for table in replacement.drops() {
            self.drop_faults.dropping(table)?;
            state.data.remove(table);
        }
        state.schema = after.clone();
        state.versions.insert(set, version);
        *guard = state;
        Ok(())
    }

    fn pending_plans(&self, plans: &[Plan]) -> Result<Vec<Upgrade>, DbError> {
        super::pending_plans(self, plans)
    }

    fn migrate_plans(&self, plans: &[Plan]) -> Result<Vec<Upgrade>, DbError> {
        super::migrate_plans(self, plans)
    }
}

impl CheckedPlace for MemoryPlace {
    fn open_plans(&self, plans: &[Plan]) -> Result<Arc<dyn Backend>, DbError> {
        MemoryPlace::open_plans(self, plans)
    }

    fn corrupt_next_index(&self, table: &'static str, corruption: IndexCorruption) {
        self.index_faults.schedule(table, corruption);
    }

    fn fail_next_drop(&self, table: &'static str) -> DbError {
        self.drop_faults.schedule(table);
        super::drop_failure(table)
    }
}

struct MemoryBackend {
    state: Arc<Mutex<State>>,
}

impl Backend for MemoryBackend {
    fn read(&self, work: Work) -> Done<'_> {
        // A copy taken under the lock: one consistent state. The work
        // runs here, without a thread: nothing in memory blocks.
        let done = lock(&self.state)
            .map(|state| state.clone())
            .and_then(|state| {
                let schema = state.schema.clone();
                let connection = MemoryConnection {
                    state: RefCell::new(state),
                    write: false,
                };
                work(&connection.connection(&schema))
            });
        Box::pin(std::future::ready(done))
    }

    fn write(&self, work: Work) -> Done<'_> {
        // The lock is held throughout, so writes run one at a time.
        let done = lock(&self.state).and_then(|mut guard| {
            let schema = guard.schema.clone();
            let connection = MemoryConnection {
                state: RefCell::new(guard.clone()),
                write: true,
            };
            work(&connection.connection(&schema))?;
            *guard = connection.state.into_inner();
            Ok(())
        });
        Box::pin(std::future::ready(done))
    }
}

struct MemoryConnection {
    state: RefCell<State>,
    write: bool,
}

fn refused(table: &Table, column: Option<&str>, kind: ConstraintKind) -> DbError {
    DbError::Constraint {
        table: table.name.to_string(),
        column: column.map(str::to_string),
        kind,
    }
}

fn position(table: &Table, column: &str) -> Result<usize, DbError> {
    table
        .columns
        .iter()
        .position(|c| c.name == column)
        .ok_or_else(|| DbError::Schema(format!("table {} has no column {column}", table.name)))
}

/// Values compared as the contract says: same kinds only, text by code
/// point; `None` when either is null.
fn compare(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Int(a), Value::Int(b)) => Some(a.cmp(b)),
        (Value::Text(a), Value::Text(b)) => Some(a.cmp(b)),
        (Value::Bool(a), Value::Bool(b)) => Some(a.cmp(b)),
        (Value::Bytes(a), Value::Bytes(b)) => Some(a.cmp(b)),
        _ => None,
    }
}

/// The order of sorting: nulls before everything.
fn sort_compare(a: &Value, b: &Value) -> Ordering {
    match (a.is_null(), b.is_null()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => compare(a, b).unwrap_or(Ordering::Equal),
    }
}

/// Reading the database: every evaluation is over one state.
struct View<'a> {
    state: &'a State,
}

impl View<'_> {
    fn table(&self, name: &str) -> Result<&Table, DbError> {
        self.state.schema.require(name)
    }

    fn rows(&self, table: &str) -> &[Vec<Value>] {
        self.state
            .data
            .get(table)
            .map(|d| d.rows.as_slice())
            .unwrap_or(&[])
    }

    fn operand(&self, table: &Table, row: &[Value], operand: &Operand) -> Result<Value, DbError> {
        match operand {
            Operand::Column(name) => Ok(row[position(table, name)?].clone()),
            Operand::Through { reference, column } => {
                let declared = table.require(reference)?;
                let Some(target) = &declared.references else {
                    return Err(DbError::Schema(format!("{reference} is not a reference")));
                };
                let value = &row[position(table, reference)?];
                if value.is_null() || target.except.as_ref() == Some(value) {
                    return Ok(Value::Null);
                }
                let other = self.table(target.table)?;
                let (by, read) = (position(other, target.column)?, position(other, column)?);
                Ok(self
                    .rows(target.table)
                    .iter()
                    .find(|r| compare(&r[by], value) == Some(Ordering::Equal))
                    .map(|r| r[read].clone())
                    .unwrap_or(Value::Null))
            }
        }
    }

    fn related(
        &self,
        table: &Table,
        row: &[Value],
        related: &Related,
    ) -> Result<(&Table, Vec<&Vec<Value>>), DbError> {
        let other = self.table(related.table)?;
        let ours = &row[position(table, related.to)?];
        let theirs = position(other, related.column)?;
        let mut found = Vec::new();
        for candidate in self.rows(related.table) {
            if compare(&candidate[theirs], ours) == Some(Ordering::Equal)
                && self.condition(other, candidate, &related.filter)?
            {
                found.push(candidate);
            }
        }
        Ok((other, found))
    }

    fn condition(
        &self,
        table: &Table,
        row: &[Value],
        condition: &Condition,
    ) -> Result<bool, DbError> {
        let cmp = |o: &Operand, v: &Value| -> Result<Option<Ordering>, DbError> {
            Ok(compare(&self.operand(table, row, o)?, v))
        };
        let text = |o: &Operand| -> Result<Option<String>, DbError> {
            Ok(match self.operand(table, row, o)? {
                Value::Text(t) => Some(t),
                _ => None,
            })
        };
        Ok(match condition {
            Condition::True => true,
            Condition::Eq(o, v) => cmp(o, v)? == Some(Ordering::Equal),
            Condition::Ne(o, v) => matches!(cmp(o, v)?, Some(Ordering::Less | Ordering::Greater)),
            Condition::Lt(o, v) => cmp(o, v)? == Some(Ordering::Less),
            Condition::Le(o, v) => matches!(cmp(o, v)?, Some(Ordering::Less | Ordering::Equal)),
            Condition::Gt(o, v) => cmp(o, v)? == Some(Ordering::Greater),
            Condition::Ge(o, v) => matches!(cmp(o, v)?, Some(Ordering::Greater | Ordering::Equal)),
            Condition::IsNull(o) => self.operand(table, row, o)?.is_null(),
            Condition::NotNull(o) => !self.operand(table, row, o)?.is_null(),
            Condition::OneOf(o, values) => {
                let value = self.operand(table, row, o)?;
                values
                    .iter()
                    .any(|v| compare(&value, v) == Some(Ordering::Equal))
            }
            Condition::In(o, inner) => {
                let value = self.operand(table, row, o)?;
                self.select(inner)?.iter().any(|r| {
                    r.values()
                        .first()
                        .is_some_and(|v| compare(&value, v) == Some(Ordering::Equal))
                })
            }
            Condition::EqIgnoringAsciiCase(o, wanted) => {
                text(o)?.is_some_and(|t| t.eq_ignore_ascii_case(wanted))
            }
            Condition::ContainsIgnoringAsciiCase(o, wanted) => text(o)?.is_some_and(|t| {
                t.to_ascii_lowercase()
                    .contains(&wanted.to_ascii_lowercase())
            }),
            Condition::Exists(related) => !self.related(table, row, related)?.1.is_empty(),
            Condition::All(all) => {
                for c in all {
                    if !self.condition(table, row, c)? {
                        return Ok(false);
                    }
                }
                true
            }
            Condition::Any(any) => {
                for c in any {
                    if self.condition(table, row, c)? {
                        return Ok(true);
                    }
                }
                false
            }
            Condition::Not(c) => !self.condition(table, row, c)?,
        })
    }

    fn field(&self, table: &Table, row: &[Value], field: &Field) -> Result<Value, DbError> {
        Ok(match field {
            Field::Value(o) => self.operand(table, row, o)?,
            Field::Count(r) => Value::Int(self.related(table, row, r)?.1.len() as i64),
            Field::Exists(r) => Value::Bool(!self.related(table, row, r)?.1.is_empty()),
            Field::Max(r, column) => {
                let (other, rows) = self.related(table, row, r)?;
                let at = position(other, column)?;
                rows.iter()
                    .map(|r| &r[at])
                    .filter(|v| !v.is_null())
                    .max_by(|a, b| sort_compare(a, b))
                    .cloned()
                    .unwrap_or(Value::Null)
            }
            Field::Newest {
                related,
                by,
                column,
            } => {
                let (other, rows) = self.related(table, row, related)?;
                let (by, at) = (position(other, by)?, position(other, column)?);
                rows.iter()
                    .max_by(|a, b| sort_compare(&a[by], &b[by]))
                    .map(|r| r[at].clone())
                    .unwrap_or(Value::Null)
            }
        })
    }

    fn sort_key(&self, table: &Table, row: &[Value], by: &OrderBy) -> Result<Value, DbError> {
        match by {
            OrderBy::Operand(o) => self.operand(table, row, o),
            OrderBy::FirstOf(a, b) => {
                let first = self.operand(table, row, a)?;
                if first.is_null() {
                    self.operand(table, row, b)
                } else {
                    Ok(first)
                }
            }
        }
    }

    fn matching<'s>(
        &'s self,
        table: &Table,
        filter: &Condition,
    ) -> Result<Vec<&'s Vec<Value>>, DbError> {
        let mut rows = Vec::new();
        for row in self.rows(table.name) {
            if self.condition(table, row, filter)? {
                rows.push(row);
            }
        }
        Ok(rows)
    }

    fn select(&self, select: &Select) -> Result<Vec<Row>, DbError> {
        let table = self.table(select.table)?;
        self.selected(select, |_| true)?
            .into_iter()
            .map(|row| self.fields(table, select, row).map(Row::new))
            .collect()
    }

    fn fields(&self, table: &Table, select: &Select, row: &[Value]) -> Result<Vec<Value>, DbError> {
        select
            .fields
            .iter()
            .map(|f| self.field(table, row, f))
            .collect()
    }

    fn search(
        &self,
        select: &Select,
        terms: &Terms,
        partition: Option<&str>,
    ) -> Result<Vec<Found>, DbError> {
        let table = self.table(select.table)?;
        let Some(column) = table.search else {
            return Err(DbError::Schema(format!(
                "table {} is not searchable",
                table.name
            )));
        };
        let at = position(table, column)?;
        let text = |row: &[Value]| match &row[at] {
            Value::Text(t) => t.clone(),
            _ => String::new(),
        };
        // Traverse only the requested partition's indexed words.
        let mut matched = std::collections::HashSet::new();
        if let Some(data) = self.state.data.get(table.name) {
            if let Some(partition) = partition {
                let ids: std::collections::HashSet<_> =
                    data.partitions.matching(partition, terms).collect();
                let at = position(
                    table,
                    self.state
                        .schema
                        .search_partition(table.name)
                        .ok_or_else(|| {
                            DbError::Schema(format!("{} has no search partition", table.name))
                        })?,
                )?;
                matched.extend(data.rows.iter().zip(&data.rowids).filter_map(|(row, id)| {
                    (ids.contains(id) && matches!(&row[at], Value::Text(text) if text == partition))
                        .then_some(row.as_ptr())
                }));
            } else {
                matched.extend(
                    data.rows
                        .iter()
                        .zip(&data.words)
                        .filter(|(_, words)| words.as_ref().is_some_and(|w| w.matches(terms)))
                        .map(|(row, _)| row.as_ptr()),
                );
            }
        }
        self.selected(select, |row| matched.contains(&row.as_ptr()))?
            .into_iter()
            .map(|row| {
                Ok(Found {
                    row: Row::new(self.fields(table, select, row)?),
                    text: text(row),
                })
            })
            .collect()
    }

    /// The rows a select picks, in its order, after its `after` and up to
    /// its limit, among those that also meet `keep`.
    fn selected<'s>(
        &'s self,
        select: &Select,
        keep: impl Fn(&[Value]) -> bool,
    ) -> Result<Vec<&'s Vec<Value>>, DbError> {
        let table = self.table(select.table)?;
        let mut keyed = Vec::new();
        for row in self.matching(table, &select.filter)? {
            if !keep(row) {
                continue;
            }
            let mut keys = Vec::new();
            for sort in &select.order {
                let (Sort::Asc(by) | Sort::Desc(by)) = sort;
                keys.push(self.sort_key(table, row, by)?);
            }
            keyed.push((keys, row));
        }
        let ordering = |a: &[Value], b: &[Value]| {
            for ((sort, x), y) in select.order.iter().zip(a).zip(b) {
                let o = sort_compare(x, y);
                let o = if matches!(sort, Sort::Desc(_)) {
                    o.reverse()
                } else {
                    o
                };
                if o != Ordering::Equal {
                    return o;
                }
            }
            Ordering::Equal
        };
        keyed.sort_by(|(a, _), (b, _)| ordering(a, b));
        if let Some(after) = &select.after {
            keyed.retain(|(keys, _)| ordering(keys, after) == Ordering::Greater);
        }
        if let Some(limit) = select.limit {
            keyed.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        }
        Ok(keyed.into_iter().map(|(_, row)| row).collect())
    }

    fn group(&self, group: &Group) -> Result<Vec<Row>, DbError> {
        let table = self.table(group.table)?;
        let at = position(table, group.max)?;
        let mut groups: Vec<(Value, Vec<Value>, i64, Value)> = Vec::new();
        let mut index: HashMap<Value, usize> = HashMap::new();
        for row in self.matching(table, &group.filter)? {
            let by = self.operand(table, row, &group.by)?;
            let max = row[at].clone();
            match index.get(&by) {
                Some(&i) => {
                    let g = &mut groups[i];
                    g.2 += 1;
                    if sort_compare(&max, &g.3) == Ordering::Greater {
                        g.3 = max;
                    }
                }
                None => {
                    let also = group
                        .also
                        .iter()
                        .map(|o| self.operand(table, row, o))
                        .collect::<Result<Vec<_>, _>>()?;
                    index.insert(by.clone(), groups.len());
                    groups.push((by, also, 1, max));
                }
            }
        }
        groups.sort_by(|a, b| sort_compare(&b.3, &a.3));
        Ok(groups
            .into_iter()
            .map(|(by, also, count, max)| {
                let mut values = vec![by];
                values.extend(also);
                values.push(Value::Int(count));
                values.push(max);
                Row::new(values)
            })
            .collect())
    }
}

/// Checks every row against its table's columns and constraints, and every
/// reference: what must hold after any change.
fn check_all(state: &State) -> Result<(), DbError> {
    let view = View { state };
    for table in state.schema.tables() {
        let rows = view.rows(table.name);
        for row in rows {
            for (column, value) in table.columns.iter().zip(row) {
                check_cell(table, column, value)?;
                if let (Some(reference), false) = (&column.references, value.is_null()) {
                    if reference.except.as_ref() == Some(value) {
                        continue;
                    }
                    let other = view.table(reference.table)?;
                    let at = position(other, reference.column)?;
                    let found = view
                        .rows(reference.table)
                        .iter()
                        .any(|r| compare(&r[at], value) == Some(Ordering::Equal));
                    if !found {
                        return Err(refused(table, Some(column.name), ConstraintKind::Reference));
                    }
                }
            }
        }
        let key: Vec<usize> = table
            .primary_key
            .iter()
            .map(|c| position(table, c))
            .collect::<Result<_, _>>()?;
        let mut seen = std::collections::HashSet::new();
        for row in rows {
            if !seen.insert(key.iter().map(|&i| row[i].clone()).collect::<Vec<_>>()) {
                return Err(refused(table, None, ConstraintKind::PrimaryKey));
            }
        }
        for (i, column) in table.columns.iter().enumerate() {
            if !column.unique {
                continue;
            }
            let mut seen = std::collections::HashSet::new();
            for row in rows {
                if !row[i].is_null() && !seen.insert(row[i].clone()) {
                    return Err(refused(table, Some(column.name), ConstraintKind::Unique));
                }
            }
        }
        for step in state.schema.checked_steps(table.name) {
            match step {
                CheckedStep::AddUnique { columns, .. } => {
                    let positions: Vec<_> = columns
                        .iter()
                        .map(|c| position(table, c))
                        .collect::<Result<_, _>>()?;
                    let mut seen = std::collections::HashSet::new();
                    for row in rows {
                        let key: Vec<_> = positions.iter().map(|&i| &row[i]).collect();
                        if key.iter().all(|v| !v.is_null()) && !seen.insert(key) {
                            return Err(refused(table, None, ConstraintKind::Unique));
                        }
                    }
                }
                CheckedStep::AddMatching {
                    reference, columns, ..
                } => {
                    check_matching(&view, table, rows, reference, columns)?;
                }
                CheckedStep::AddSearch { .. } => {}
            }
        }
    }
    Ok(())
}

fn check_matching(
    view: &View,
    table: &Table,
    rows: &[Vec<Value>],
    reference: &str,
    columns: &[(&str, &str)],
) -> Result<(), DbError> {
    let link = position(table, reference)?;
    let target = table.columns[link]
        .references
        .as_ref()
        .ok_or_else(|| DbError::Schema(format!("{}.{reference} is not a reference", table.name)))?;
    let other = view.table(target.table)?;
    let target_key = position(other, target.column)?;
    let pairs: Vec<_> = columns
        .iter()
        .map(|(local, remote)| Ok((position(table, local)?, position(other, remote)?)))
        .collect::<Result<_, DbError>>()?;
    for row in rows {
        if row[link].is_null() || target.except.as_ref() == Some(&row[link]) {
            continue;
        }
        let matching = view.rows(target.table).iter().any(|other| {
            other[target_key] == row[link]
                && pairs
                    .iter()
                    .all(|&(local, remote)| row[local] == other[remote])
        });
        if !matching {
            return Err(refused(table, Some(reference), ConstraintKind::Reference));
        }
    }
    Ok(())
}

fn check_cell(table: &Table, column: &Column, value: &Value) -> Result<(), DbError> {
    if value.is_null() && !column.nullable {
        return Err(refused(table, Some(column.name), ConstraintKind::NotNull));
    }
    let positive = table
        .constraints
        .iter()
        .any(|c| matches!(c, Constraint::Positive(p) if *p == column.name));
    if positive && matches!(value, Value::Int(v) if *v <= 0) {
        return Err(refused(table, Some(column.name), ConstraintKind::Positive));
    }
    Ok(())
}

impl MemoryConnection {
    fn writable(&self) -> Result<(), DbError> {
        if self.write {
            Ok(())
        } else {
            Err(DbError::ReadOnly)
        }
    }

    /// Runs `change` on a copy of the state, and keeps the copy only if it
    /// succeeds and every constraint still holds.
    fn change<T>(
        &self,
        change: impl FnOnce(&mut State) -> Result<T, DbError>,
    ) -> Result<T, DbError> {
        self.writable()?;
        let mut state = self.state.borrow().clone();
        let value = change(&mut state)?;
        check_all(&state)?;
        *self.state.borrow_mut() = state;
        Ok(value)
    }

    fn insert_row(
        &self,
        insert: &Insert,
        existing: Existing,
        index: &Reindex,
    ) -> Result<(bool, Option<i64>), DbError> {
        let explicit_key = {
            let state = self.state.borrow();
            match existing {
                Existing::Refuse => state.schema.check_new_row(insert)?,
                _ => {
                    state.schema.check_insert(insert)?;
                    None
                }
            }
        };
        self.change(|state| {
            let table = state.schema.require(insert.table)?.clone();
            let partition = state
                .schema
                .search_partition(table.name)
                .map(|c| position(&table, c))
                .transpose()?;
            let mut row = Vec::new();
            for column in &table.columns {
                let given = insert.values.iter().find(|(n, _)| *n == column.name);
                row.push(match given {
                    Some((_, v)) => v.clone(),
                    None => column.default.clone().unwrap_or(Value::Null),
                });
            }
            let data = state.data.entry(table.name).or_default();
            let key_at: Vec<usize> = table
                .primary_key
                .iter()
                .map(|c| position(&table, c))
                .collect::<Result<_, _>>()?;
            let same_key = |r: &Vec<Value>| key_at.iter().all(|&i| r[i] == row[i]);
            // A table keyed by its increasing key cannot clash: the key is
            // new. Any other primary key can.
            let present = match table.key() {
                Some(key) if table.primary_key == [key.name] => None,
                _ => data.rows.iter().position(same_key),
            };
            if let Some(at) = present {
                return match existing {
                    Existing::Refuse => Err(refused(&table, None, ConstraintKind::PrimaryKey)),
                    Existing::Keep => Ok((false, None)),
                    Existing::Replace => {
                        if table.constraints.contains(&Constraint::Immutable) {
                            return Err(refused(&table, None, ConstraintKind::Immutable));
                        }
                        let old = data.rows[at].clone();
                        for (name, value) in &insert.values {
                            let i = position(&table, name)?;
                            fixed(&table, name, &old[i], value)?;
                            data.rows[at][i] = value.clone();
                        }
                        let was_null = searched_was_null(&table, &old)?;
                        data.reindex(partition, at, index, was_null, false)?;
                        Ok((true, None))
                    }
                };
            }
            let key = match table.key() {
                Some(key) => {
                    let assigned = match explicit_key {
                        Some(assigned) => assigned,
                        None => data.last_key.checked_add(1).ok_or_else(|| {
                            DbError::Backend(format!(
                                "{} has exhausted its increasing key",
                                table.name
                            ))
                        })?,
                    };
                    if let Some(explicit_key) = explicit_key {
                        let i = position(&table, key.name)?;
                        if data
                            .rows
                            .iter()
                            .any(|row| row[i] == Value::Int(explicit_key))
                        {
                            let (column, kind) = if table.primary_key == [key.name] {
                                (None, ConstraintKind::PrimaryKey)
                            } else {
                                (Some(key.name), ConstraintKind::Unique)
                            };
                            return Err(refused(&table, column, kind));
                        }
                    }
                    data.last_key = data.last_key.max(assigned);
                    row[position(&table, key.name)?] = Value::Int(assigned);
                    Some(assigned)
                }
                None => None,
            };
            data.rows.push(row);
            data.reindex(partition, data.rows.len() - 1, index, true, true)?;
            Ok((true, key))
        })
    }
}

/// Whether the searchable column of `row`, if the table has one, is null.
fn searched_was_null(table: &Table, row: &[Value]) -> Result<bool, DbError> {
    match table.search {
        Some(column) => Ok(row[position(table, column)?].is_null()),
        None => Ok(true),
    }
}

/// Sets the words of row `at` as `index` says; `was_null` is whether its
/// searchable column was null before the write.
fn reindex(words: &mut Vec<Option<Words>>, at: usize, index: &Reindex, was_null: bool) {
    if words.len() <= at {
        words.resize(at + 1, None);
    }
    match index {
        Reindex::Keep => {}
        Reindex::Set(new) => words[at] = new.clone(),
        Reindex::SetIfNull(new) if was_null => words[at] = Some(new.clone()),
        Reindex::SetIfNull(_) => {}
    }
}

/// What an insert does when a row with its primary key exists.
#[derive(Clone, Copy)]
enum Existing {
    Refuse,
    Keep,
    Replace,
}

/// Refuses changing a column the table keeps fixed.
fn fixed(table: &Table, column: &str, old: &Value, new: &Value) -> Result<(), DbError> {
    let is_fixed = table
        .constraints
        .iter()
        .any(|c| matches!(c, Constraint::Fixed(f) if *f == column));
    if is_fixed && old != new {
        return Err(refused(table, Some(column), ConstraintKind::Fixed));
    }
    Ok(())
}

impl BackendConnection for MemoryConnection {
    fn select(&self, select: &Select) -> Result<Vec<Row>, DbError> {
        let state = self.state.borrow();
        state.schema.check_select(select)?;
        View { state: &state }.select(select)
    }

    fn count(&self, count: &Count) -> Result<i64, DbError> {
        let state = self.state.borrow();
        state.schema.check_count(count)?;
        let view = View { state: &state };
        let table = view.table(count.table)?;
        Ok(view.matching(table, &count.filter)?.len() as i64)
    }

    fn group(&self, group: &Group) -> Result<Vec<Row>, DbError> {
        let state = self.state.borrow();
        state.schema.check_group(group)?;
        View { state: &state }.group(group)
    }

    fn search(&self, select: &Select, terms: &Terms) -> Result<Vec<Found>, DbError> {
        let state = self.state.borrow();
        state.schema.check_search_select(select)?;
        View { state: &state }.search(select, terms, None)
    }

    fn search_partition(
        &self,
        select: &Select,
        partition: &Value,
        terms: &Terms,
    ) -> Result<Vec<Found>, DbError> {
        let state = self.state.borrow();
        state
            .schema
            .check_partition_search_select(select, partition)?;
        View { state: &state }.search(select, terms, Some(partition_text(partition)?))
    }

    fn insert(&self, insert: &Insert, index: &Reindex) -> Result<Option<i64>, DbError> {
        Ok(self.insert_row(insert, Existing::Refuse, index)?.1)
    }

    fn insert_unless_present(&self, insert: &Insert, index: &Reindex) -> Result<bool, DbError> {
        Ok(self.insert_row(insert, Existing::Keep, index)?.0)
    }

    fn save(&self, insert: &Insert, index: &Reindex) -> Result<(), DbError> {
        self.insert_row(insert, Existing::Replace, index).map(drop)
    }

    fn update(&self, update: &Update, index: &Reindex) -> Result<u64, DbError> {
        self.state.borrow().schema.check_update(update)?;
        self.change(|state| {
            let table = state.schema.require(update.table)?.clone();
            let partition = state
                .schema
                .search_partition(table.name)
                .map(|c| position(&table, c))
                .transpose()?;
            let hits: Vec<usize> = {
                let view = View { state };
                let mut hits = Vec::new();
                for (i, row) in view.rows(table.name).iter().enumerate() {
                    if view.condition(&table, row, &update.filter)? {
                        hits.push(i);
                    }
                }
                hits
            };
            if !hits.is_empty() && table.constraints.contains(&Constraint::Immutable) {
                return Err(refused(&table, None, ConstraintKind::Immutable));
            }
            let data = state.data.entry(table.name).or_default();
            for &i in &hits {
                let was_null = searched_was_null(&table, &data.rows[i])?;
                data.reindex(partition, i, index, was_null, false)?;
                for (name, assign) in &update.set {
                    let at = position(&table, name)?;
                    let old = data.rows[i][at].clone();
                    let new = match assign {
                        Assign::To(v) => v.clone(),
                        Assign::IfNull(v) if old.is_null() => v.clone(),
                        Assign::IfNull(_) => old.clone(),
                    };
                    fixed(&table, name, &old, &new)?;
                    data.rows[i][at] = new;
                }
            }
            Ok(hits.len() as u64)
        })
    }

    fn delete(&self, delete: &Delete) -> Result<u64, DbError> {
        self.state.borrow().schema.check_delete(delete)?;
        self.change(|state| {
            let table = state.schema.require(delete.table)?.clone();
            let partition = state
                .schema
                .search_partition(table.name)
                .map(|c| position(&table, c))
                .transpose()?;
            let keep: Vec<bool> = {
                let view = View { state };
                view.rows(table.name)
                    .iter()
                    .map(|row| view.condition(&table, row, &delete.filter).map(|hit| !hit))
                    .collect::<Result<_, _>>()?
            };
            let removed = keep.iter().filter(|k| !**k).count();
            if removed > 0 {
                for (constraint, kind) in [
                    (Constraint::Immutable, ConstraintKind::Immutable),
                    (Constraint::NoDelete, ConstraintKind::NoDelete),
                ] {
                    if table.constraints.contains(&constraint) {
                        return Err(refused(&table, None, kind));
                    }
                }
            }
            let data = state.data.entry(table.name).or_default();
            if let Some(at) = partition {
                for ((&keep, row), &id) in keep.iter().zip(&data.rows).zip(&data.rowids) {
                    if !keep {
                        data.partitions.remove(partition_text(&row[at])?, id);
                    }
                }
                let mut flags = keep.iter();
                data.rowids.retain(|_| *flags.next().unwrap_or(&true));
            }
            let mut flags = keep.iter();
            data.rows.retain(|_| *flags.next().unwrap_or(&true));
            if partition.is_none() {
                data.words.resize(keep.len(), None);
                let mut flags = keep.iter();
                data.words.retain(|_| *flags.next().unwrap_or(&true));
            }
            Ok(removed as u64)
        })
    }
}
