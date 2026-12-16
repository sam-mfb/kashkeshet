//! [`FastPlace`]: a fast stand-in database for tests, built on SQLite in
//! memory. SQLite is only the tool here: the stand-in shares no code with
//! kkt-db-sqlite. Its translation of kkt-db's
//! language into SQL is its own, written to say what each operation means
//! as plainly as [`super::MemoryPlace`] does, which it follows step for
//! step: the same checks, in the same order, giving the same errors. It is
//! fast because SQLite finds rows and keeps them, where `MemoryPlace`
//! copies the whole database on every change.
//!
//! Each table is a SQLite table with untyped columns and no SQL
//! constraints: every value is stored as given (a bool as 0 or 1), and the
//! rules are checked here, after each change, by queries. A change runs in
//! a savepoint and is rolled back if a check fails. Before a change every
//! rule holds, so only the changed table, and the tables whose references
//! point into it, can break one; they are checked in the schema's order, as
//! `MemoryPlace` checks every table, so the first rule broken is the same.
//!
//! The database is in memory, with its temporary tables there too.

use super::partition_index::{IndexCorruption, IndexFaults, PartitionIndex};
use super::{CheckedPlace, Faults};
use crate::search::{Found, Indexer, Reindex, Terms, Words};
use crate::{
    Assign, Backend, BackendConnection, CheckedMigration, CheckedStep, ColumnType, Condition,
    Constraint, ConstraintKind, Count, DbError, Delete, Done, Evolve, EvolveChecked, Field, Group,
    Insert, Operand, OrderBy, Plan, Related, Row, Schema, Select, Sort, Step, Table, Update,
    Upgrade, Value, Work,
};
use rusqlite::types::{Value as SqlValue, ValueRef};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

/// The table that holds each table's last increasing key.
const KEYS: &str = "_fast_keys";

/// Where a fast in-memory database lives. Opening the same place again finds
/// what was written there.
#[derive(Clone)]
pub struct FastPlace {
    drop_faults: Faults,
    index_faults: IndexFaults,
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    conn: rusqlite::Connection,
    schema: Schema,
    versions: BTreeMap<&'static str, u32>,
    /// Each searchable table's indexed words, by rowid: those kkt-db
    /// handed with the write that last set the row's searchable column.
    words: RefCell<Index>,
}

/// Indexed words, by table and rowid.
#[derive(Clone, Default)]
struct Index {
    global: BTreeMap<&'static str, BTreeMap<i64, Words>>,
    partitioned: BTreeMap<&'static str, PartitionIndex>,
}

impl FastPlace {
    /// A new, empty database.
    pub fn new() -> Result<FastPlace, DbError> {
        let conn = rusqlite::Connection::open_in_memory().map_err(failed)?;
        // Each table's checks are a few statements of their own: keep them
        // all prepared.
        conn.set_prepared_statement_cache_capacity(256);
        conn.execute_batch(&format!(
            "PRAGMA temp_store = MEMORY;
             CREATE TABLE \"{KEYS}\" (name TEXT PRIMARY KEY, last INTEGER NOT NULL);"
        ))
        .map_err(failed)?;
        Ok(FastPlace {
            drop_faults: Faults::default(),
            index_faults: IndexFaults::default(),
            inner: Arc::new(Mutex::new(Inner {
                conn,
                schema: Schema::default(),
                versions: BTreeMap::new(),
                words: RefCell::new(Index::default()),
            })),
        })
    }

    /// Brings the database here up to date with `sets` and opens it.
    pub fn open(&self, sets: &[crate::Set]) -> Result<Arc<dyn Backend>, DbError> {
        self.migrate(sets)?;
        Ok(Arc::new(FastBackend {
            inner: self.inner.clone(),
        }))
    }

    #[cfg(test)]
    pub(super) fn postings_visited(&self, table: &str) -> usize {
        lock(&self.inner)
            .unwrap()
            .words
            .borrow()
            .partitioned
            .get(table)
            .map_or(0, PartitionIndex::postings_visited)
    }

    /// Brings the database up to date with plans and opens it.
    pub fn open_plans(&self, plans: &[Plan]) -> Result<Arc<dyn Backend>, DbError> {
        self.migrate_plans(plans)?;
        Ok(Arc::new(FastBackend {
            inner: self.inner.clone(),
        }))
    }
}

fn lock(inner: &Mutex<Inner>) -> Result<MutexGuard<'_, Inner>, DbError> {
    inner
        .lock()
        .map_err(|_| DbError::Backend("the fast database's lock is poisoned".into()))
}

fn failed(e: rusqlite::Error) -> DbError {
    DbError::Backend(e.to_string())
}

impl Evolve for FastPlace {
    fn version(&self, set: &'static str) -> Result<u32, DbError> {
        Ok(lock(&self.inner)?.versions.get(set).copied().unwrap_or(0))
    }

    fn apply(
        &self,
        set: &'static str,
        version: u32,
        before: &Schema,
        after: &Schema,
        steps: &[Step],
    ) -> Result<(), DbError> {
        let mut guard = lock(&self.inner)?;
        if &guard.schema != before {
            return Err(DbError::Backend(
                "the database's tables are not what the migrations say they were".into(),
            ));
        }
        guard.migrate(set, version, after, |conn, words, schema| {
            apply_steps(conn, words, schema, steps)?;
            if !schema.same_definition(after) {
                return Err(DbError::Backend(
                    "the migration's steps do not add up to its schema".into(),
                ));
            }
            Ok(())
        })
    }
}

impl Inner {
    fn migrate(
        &mut self,
        set: &'static str,
        version: u32,
        after: &Schema,
        run: impl FnOnce(&rusqlite::Connection, &RefCell<Index>, &mut Schema) -> Result<(), DbError>,
    ) -> Result<(), DbError> {
        let tx = self.conn.transaction().map_err(failed)?;
        let mut schema = self.schema.clone();
        let words = RefCell::new(self.words.borrow().clone());
        run(&tx, &words, &mut schema)?;
        tx.commit().map_err(failed)?;
        self.schema = after.clone();
        self.words = words;
        self.versions.insert(set, version);
        Ok(())
    }
}

fn apply_steps(
    conn: &rusqlite::Connection,
    words: &RefCell<Index>,
    schema: &mut Schema,
    steps: &[Step],
) -> Result<(), DbError> {
    for step in steps {
        step.apply_to(schema)?;
        make(conn, step)?;
        if let Step::AddSearch { table, column } = step {
            backfill(conn, words, table, column, None)?;
        }
        if let Step::Fill { run, .. } = step {
            let connection = FastConnection {
                conn,
                schema,
                words,
                write: true,
            };
            run(&connection.connection(schema))?;
        }
        check(conn, schema, Scope::All)?;
    }
    Ok(())
}

impl EvolveChecked for FastPlace {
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
        let mut inner = lock(&self.inner)?;
        if &inner.schema != before
            || inner.versions.get(set).copied().unwrap_or(0).checked_add(1) != Some(version)
        {
            return Err(DbError::Schema(
                "the checked migration no longer matches the database".into(),
            ));
        }
        inner.migrate(set, version, after, |conn, words, schema| {
            apply_steps(conn, words, schema, &migration.steps)?;
            let schema = replacement.during();
            for step in &migration.checked {
                if let CheckedStep::AddSearch {
                    table,
                    column,
                    partition,
                } = step
                {
                    backfill(conn, words, table, column, Some(partition))?;
                }
            }
            check(conn, schema, Scope::All)?;

            let mut counters = Vec::new();
            for pair in &migration.pairs {
                let counter = if pair.carry_key {
                    last_key(conn, pair.old)?
                } else {
                    0
                };
                let copy_schema = replacement.copy_schema(pair, counter);
                let copy = FastConnection {
                    conn,
                    schema: &copy_schema,
                    words,
                    write: true,
                };
                (pair.copy)(&copy.connection(&copy_schema))?;
                counters.push(counter);
            }
            for (pair, &counter) in migration.pairs.iter().zip(&counters) {
                if pair.carry_key {
                    conn.execute(
                        &format!(r#"UPDATE "{KEYS}" SET last = MAX(last, ?2) WHERE name = ?1"#),
                        rusqlite::params![pair.new, counter],
                    )
                    .map_err(failed)?;
                    if last_key(conn, pair.new)? != counter || last_key(conn, pair.old)? != counter
                    {
                        return Err(super::counter_not_carried(pair));
                    }
                }
            }
            for step in &migration.checked {
                if let CheckedStep::AddSearch {
                    table, partition, ..
                } = step
                {
                    let mut words = words.borrow_mut();
                    let index = words.partitioned.entry(table).or_default();
                    self.index_faults.apply(table, index)?;
                    verify_partition(conn, index, table, partition)?;
                }
            }
            let check = FastConnection {
                conn,
                schema,
                words,
                write: false,
            };
            let read = check.connection(schema);
            for (pair, counter) in migration.pairs.iter().zip(counters) {
                replacement.check(pair, &read, counter)?;
            }
            for table in replacement.drops() {
                self.drop_faults.dropping(table)?;
                conn.execute_batch(&format!("DROP TABLE {}", quote(table)))
                    .map_err(failed)?;
                conn.execute(&format!(r#"DELETE FROM "{KEYS}" WHERE name = ?1"#), [table])
                    .map_err(failed)?;
                let mut words = words.borrow_mut();
                words.global.remove(table);
                words.partitioned.remove(table);
            }
            Ok(())
        })
    }

    fn pending_plans(&self, plans: &[Plan]) -> Result<Vec<Upgrade>, DbError> {
        super::pending_plans(self, plans)
    }

    fn migrate_plans(&self, plans: &[Plan]) -> Result<Vec<Upgrade>, DbError> {
        super::migrate_plans(self, plans)
    }
}

fn last_key(conn: &rusqlite::Connection, table: &str) -> Result<i64, DbError> {
    conn.query_row(
        &format!(r#"SELECT last FROM "{KEYS}" WHERE name = ?1"#),
        [table],
        |r| r.get(0),
    )
    .map_err(failed)
}

/// Indexes the words of every row already in `table`, as
/// [`Step::AddSearch`] does.
fn backfill(
    conn: &rusqlite::Connection,
    words: &RefCell<Index>,
    table: &'static str,
    column: &str,
    partition: Option<&str>,
) -> Result<(), DbError> {
    let mut statement = conn
        .prepare(&format!(
            "SELECT rowid, {}, {} FROM {}",
            quote(column),
            partition.map_or_else(|| "NULL".into(), quote),
            quote(table)
        ))
        .map_err(failed)?;
    let rows = statement
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(failed)?;
    let indexer = Indexer::new();
    let mut words = words.borrow_mut();
    for row in rows {
        let (rowid, text, partition) = row.map_err(failed)?;
        let text = text.map(|text| indexer.words(&text));
        if let Some(partition) = partition {
            words
                .partitioned
                .entry(table)
                .or_default()
                .put(&partition, rowid, text);
        } else if let Some(words_for_row) = text {
            words
                .global
                .entry(table)
                .or_default()
                .insert(rowid, words_for_row);
        }
    }
    Ok(())
}

fn verify_partition(
    conn: &rusqlite::Connection,
    index: &PartitionIndex,
    table: &str,
    partition: &str,
) -> Result<(), DbError> {
    let mut statement = conn
        .prepare(&format!(
            "SELECT {}, rowid FROM {}",
            quote(partition),
            quote(table)
        ))
        .map_err(failed)?;
    let rows: Vec<(String, i64)> = statement
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .and_then(|rows| rows.collect())
        .map_err(failed)?;
    index.verify(
        table,
        rows.iter()
            .map(|(partition, row)| (partition.as_str(), *row)),
    )
}

/// Makes one migration step in SQL. Only tables, columns and indexes are
/// SQL's; constraints and search are checked and done here.
fn make(conn: &rusqlite::Connection, step: &Step) -> Result<(), DbError> {
    match step {
        Step::AddTable(table) => {
            let columns: Vec<String> = table.columns.iter().map(|c| quote(c.name)).collect();
            let mut sql = format!(
                "CREATE TABLE {} ({});",
                quote(table.name),
                columns.join(", ")
            );
            if table.key().is_some() {
                sql.push_str(&format!(
                    "INSERT INTO \"{KEYS}\" (name, last) VALUES ({}, 0);",
                    literal(&Value::Text(table.name.to_string()))
                ));
            }
            sql.push_str(&index(table.name, "key", "", &table.primary_key));
            for column in table.columns.iter().filter(|c| c.unique) {
                sql.push_str(&index(table.name, "unique", column.name, &[column.name]));
            }
            for declared in &table.indexes {
                sql.push_str(&index(
                    table.name,
                    "index",
                    declared.name,
                    &declared.columns,
                ));
            }
            conn.execute_batch(&sql).map_err(failed)
        }
        Step::AddColumn { table, column } => {
            let mut sql = format!(
                "ALTER TABLE {} ADD COLUMN {}",
                quote(table),
                quote(column.name)
            );
            if let Some(default) = &column.default {
                sql.push_str(&format!(" DEFAULT {}", literal(default)));
            }
            sql.push(';');
            if column.unique {
                sql.push_str(&index(table, "unique", column.name, &[column.name]));
            }
            conn.execute_batch(&sql).map_err(failed)
        }
        Step::AddIndex {
            table,
            index: declared,
        } => conn
            .execute_batch(&index(table, "index", declared.name, &declared.columns))
            .map_err(failed),
        Step::AddConstraint { .. } | Step::AddSearch { .. } | Step::Fill { .. } => Ok(()),
    }
}

/// An index, for speed only: it changes no answer. Its name is the table's
/// name after its length, then what the index is for (`key`, `unique` or
/// `index`), then the column's or the declared index's name: no two tables
/// and names can meet in one, so an index a table declares never clashes
/// with another table's or with the stand-in's own, whatever it is called.
fn index(table: &str, kind: &str, name: &str, columns: &[&str]) -> String {
    let columns: Vec<String> = columns.iter().map(|c| quote(c)).collect();
    format!(
        "CREATE INDEX {} ON {} ({});",
        quote(&format!("_fast_{}_{table}_{kind}_{name}", table.len())),
        quote(table),
        columns.join(", ")
    )
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// A value written into SQL, for a column's default.
fn literal(value: &Value) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Int(i) => i.to_string(),
        Value::Bool(b) => i64::from(*b).to_string(),
        Value::Text(t) => format!("'{}'", t.replace('\'', "''")),
        Value::Bytes(b) => {
            let hex: String = b.iter().map(|byte| format!("{byte:02x}")).collect();
            format!("X'{hex}'")
        }
    }
}

/// `values` as a JSON array that `json_each` reads back as the stored
/// values: a bool as 0 or 1, as stored. None if any is bytes.
fn json(values: &[Value]) -> Option<String> {
    let mut out = String::from("[");
    for (i, value) in values.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match value {
            Value::Null => out.push_str("null"),
            Value::Int(n) => out.push_str(&n.to_string()),
            Value::Bool(b) => out.push_str(if *b { "1" } else { "0" }),
            Value::Text(t) => {
                out.push('"');
                for c in t.chars() {
                    match c {
                        '"' => out.push_str("\\\""),
                        '\\' => out.push_str("\\\\"),
                        c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                        c => out.push(c),
                    }
                }
                out.push('"');
            }
            Value::Bytes(_) => return None,
        }
    }
    out.push(']');
    Some(out)
}

fn param(value: &Value) -> SqlValue {
    match value {
        Value::Null => SqlValue::Null,
        Value::Int(i) => SqlValue::Integer(*i),
        Value::Bool(b) => SqlValue::Integer(i64::from(*b)),
        Value::Text(t) => SqlValue::Text(t.clone()),
        Value::Bytes(b) => SqlValue::Blob(b.clone()),
    }
}

/// A stored value read back as the kind its column holds.
fn decode(value: ValueRef<'_>, ty: ColumnType) -> Result<Value, DbError> {
    Ok(match (value, ty) {
        (ValueRef::Null, _) => Value::Null,
        (ValueRef::Integer(i), ColumnType::Bool) => Value::Bool(i != 0),
        (ValueRef::Integer(i), _) => Value::Int(i),
        (ValueRef::Text(t), _) => Value::Text(
            String::from_utf8(t.to_vec())
                .map_err(|e| DbError::Backend(format!("stored text is not UTF-8: {e}")))?,
        ),
        (ValueRef::Blob(b), _) => Value::Bytes(b.to_vec()),
        (ValueRef::Real(_), _) => {
            return Err(DbError::Backend("a stored value is a real number".into()));
        }
    })
}

impl CheckedPlace for FastPlace {
    fn open_plans(&self, plans: &[Plan]) -> Result<Arc<dyn Backend>, DbError> {
        FastPlace::open_plans(self, plans)
    }

    fn corrupt_next_index(&self, table: &'static str, corruption: IndexCorruption) {
        self.index_faults.schedule(table, corruption);
    }

    fn fail_next_drop(&self, table: &'static str) -> DbError {
        self.drop_faults.schedule(table);
        super::drop_failure(table)
    }
}

struct FastBackend {
    inner: Arc<Mutex<Inner>>,
}

impl Backend for FastBackend {
    fn read(&self, work: Work) -> Done<'_> {
        // The lock is held throughout, so a read sees one state: a write
        // made meanwhile waits for it.
        let done = lock(&self.inner).and_then(|inner| {
            let connection = FastConnection {
                conn: &inner.conn,
                schema: &inner.schema,
                words: &inner.words,
                write: false,
            };
            work(&connection.connection(&inner.schema))
        });
        Box::pin(std::future::ready(done))
    }

    fn write(&self, work: Work) -> Done<'_> {
        // The lock is held throughout, so writes run one at a time.
        let done = lock(&self.inner).and_then(|inner| {
            inner.conn.execute_batch("BEGIN").map_err(failed)?;
            let words_before = inner.words.borrow().clone();
            let connection = FastConnection {
                conn: &inner.conn,
                schema: &inner.schema,
                words: &inner.words,
                write: true,
            };
            let worked = work(&connection.connection(&inner.schema));
            match worked {
                Ok(()) => inner.conn.execute_batch("COMMIT").map_err(failed),
                Err(e) => {
                    inner.conn.execute_batch("ROLLBACK").map_err(failed)?;
                    *inner.words.borrow_mut() = words_before;
                    Err(e)
                }
            }
        });
        Box::pin(std::future::ready(done))
    }
}

struct FastConnection<'a> {
    conn: &'a rusqlite::Connection,
    schema: &'a Schema,
    words: &'a RefCell<Index>,
    write: bool,
}

/// What a change does to a row's search entry.
struct IndexChange {
    rowid: i64,
    partition: Option<String>,
    action: IndexAction,
}

enum IndexAction {
    Set(Option<Words>),
    Remove,
}

/// SQL being written, with its parameters in order.
#[derive(Default)]
struct Sql {
    params: Vec<SqlValue>,
    aliases: usize,
}

impl Sql {
    fn alias(&mut self) -> String {
        self.aliases += 1;
        format!("a{}", self.aliases)
    }

    fn bind(&mut self, value: &Value) -> &'static str {
        self.params.push(param(value));
        "?"
    }
}

fn refused(table: &Table, column: Option<&str>, kind: ConstraintKind) -> DbError {
    DbError::Constraint {
        table: table.name.to_string(),
        column: column.map(str::to_string),
        kind,
    }
}

impl FastConnection<'_> {
    fn table(&self, name: &str) -> Result<&Table, DbError> {
        self.schema.require(name)
    }

    fn writable(&self) -> Result<(), DbError> {
        if self.write {
            Ok(())
        } else {
            Err(DbError::ReadOnly)
        }
    }

    /// Runs `change`, then checks every rule it could have broken, and keeps
    /// it only if both succeed.
    fn change<T>(
        &self,
        table: &str,
        change: impl FnOnce() -> Result<(T, Touched), DbError>,
    ) -> Result<T, DbError> {
        self.writable()?;
        self.conn
            .execute_batch("SAVEPOINT fast_change")
            .map_err(failed)?;
        let done = change().and_then(|(value, touched)| {
            check(
                self.conn,
                self.schema,
                Scope::Change {
                    table,
                    touched: &touched,
                },
            )?;
            Ok(value)
        });
        let end = match done {
            Ok(_) => "RELEASE fast_change",
            Err(_) => "ROLLBACK TO fast_change; RELEASE fast_change",
        };
        self.conn.execute_batch(end).map_err(failed)?;
        done
    }

    fn operand(
        &self,
        sql: &mut Sql,
        table: &Table,
        alias: &str,
        operand: &Operand,
    ) -> Result<String, DbError> {
        match operand {
            Operand::Column(name) => {
                table.require(name)?;
                Ok(format!("{alias}.{}", quote(name)))
            }
            Operand::Through { reference, column } => {
                let declared = table.require(reference)?;
                let Some(target) = &declared.references else {
                    return Err(DbError::Schema(format!("{reference} is not a reference")));
                };
                let to = sql.alias();
                // The first row of the referenced table holding the value,
                // as MemoryPlace finds it.
                let found = format!(
                    "(SELECT {to}.{} FROM {} AS {to} WHERE {to}.{} = {alias}.{} ORDER BY {to}.rowid LIMIT 1)",
                    quote(column),
                    quote(target.table),
                    quote(target.column),
                    quote(reference),
                );
                Ok(match &target.except {
                    Some(except) => {
                        let mark = sql.bind(except);
                        format!(
                            "(CASE WHEN {alias}.{} IS {mark} THEN NULL ELSE {found} END)",
                            quote(reference)
                        )
                    }
                    None => found,
                })
            }
        }
    }

    /// The related rows, as a FROM and WHERE over `alias` of `related.table`.
    fn related(
        &self,
        sql: &mut Sql,
        table: &Table,
        alias: &str,
        related: &Related,
    ) -> Result<(String, String, &Table), DbError> {
        table.require(related.to)?;
        let other = self.table(related.table)?;
        let theirs = sql.alias();
        let filter = self.condition(sql, other, &theirs, &related.filter)?;
        Ok((
            format!(
                "FROM {} AS {theirs} WHERE {theirs}.{} = {alias}.{} AND {filter}",
                quote(related.table),
                quote(related.column),
                quote(related.to),
            ),
            theirs,
            other,
        ))
    }

    /// A condition as SQL that is always 1 or 0, never null, so that `NOT`
    /// gives the contract's two-valued logic.
    fn condition(
        &self,
        sql: &mut Sql,
        table: &Table,
        alias: &str,
        condition: &Condition,
    ) -> Result<String, DbError> {
        self.judged(sql, table, alias, condition, false)
    }

    /// `condition` as SQL. Where it stands, a null is as good as false, so a
    /// comparison stays plain and SQLite can use an index for it; beneath a
    /// `NOT` (`negated`) each is made 1 or 0, never null, so that `NOT`
    /// gives the contract's two-valued logic.
    fn judged(
        &self,
        sql: &mut Sql,
        table: &Table,
        alias: &str,
        condition: &Condition,
        negated: bool,
    ) -> Result<String, DbError> {
        let sure = |test: String| {
            if negated {
                format!("COALESCE({test}, 0)")
            } else {
                format!("({test})")
            }
        };
        let compare = |sql: &mut Sql, o: &Operand, op: &str, v: &Value| {
            let o = self.operand(sql, table, alias, o)?;
            let mark = sql.bind(v);
            Ok::<_, DbError>(sure(format!("{o} {op} {mark}")))
        };
        Ok(match condition {
            Condition::True => "1".into(),
            Condition::Eq(o, v) => compare(sql, o, "=", v)?,
            Condition::Ne(o, v) => compare(sql, o, "<>", v)?,
            Condition::Lt(o, v) => compare(sql, o, "<", v)?,
            Condition::Le(o, v) => compare(sql, o, "<=", v)?,
            Condition::Gt(o, v) => compare(sql, o, ">", v)?,
            Condition::Ge(o, v) => compare(sql, o, ">=", v)?,
            Condition::IsNull(o) => format!("({} IS NULL)", self.operand(sql, table, alias, o)?),
            Condition::NotNull(o) => {
                format!("({} IS NOT NULL)", self.operand(sql, table, alias, o)?)
            }
            Condition::OneOf(o, values) => {
                if values.is_empty() {
                    return Ok("0".into());
                }
                let o = self.operand(sql, table, alias, o)?;
                // A list of any length is one parameter, a JSON array, so it
                // never meets SQLite's limit on parameters. Bytes have no
                // JSON form; a list holding any is bound value by value.
                match json(values) {
                    Some(array) => {
                        let mark = sql.bind(&Value::Text(array));
                        sure(format!("{o} IN (SELECT value FROM json_each({mark}))"))
                    }
                    None => {
                        let marks: Vec<&str> = values.iter().map(|v| sql.bind(v)).collect();
                        sure(format!("{o} IN ({})", marks.join(", ")))
                    }
                }
            }
            Condition::In(o, inner) => {
                let o = self.operand(sql, table, alias, o)?;
                let inner = self.select_sql(sql, inner, true)?;
                sure(format!("{o} IN ({inner})"))
            }
            Condition::EqIgnoringAsciiCase(o, wanted) => {
                // The operand twice, each with its own parameters. SQLite's
                // lower() folds ASCII letters only and keeps every byte, NUL
                // included, where the NOCASE collation stops at a NUL.
                let first = self.operand(sql, table, alias, o)?;
                let second = self.operand(sql, table, alias, o)?;
                let mark = sql.bind(&Value::Text(wanted.clone()));
                format!("COALESCE(typeof({first}) = 'text' AND lower({second}) = lower({mark}), 0)")
            }
            Condition::ContainsIgnoringAsciiCase(o, wanted) => {
                let first = self.operand(sql, table, alias, o)?;
                let second = self.operand(sql, table, alias, o)?;
                let mark = sql.bind(&Value::Text(wanted.clone()));
                // SQLite's lower() folds ASCII letters only.
                format!(
                    "COALESCE(typeof({first}) = 'text' AND instr(lower({second}), lower({mark})) > 0, 0)"
                )
            }
            Condition::Exists(related) => {
                let (from, ..) = self.related(sql, table, alias, related)?;
                format!("EXISTS (SELECT 1 {from})")
            }
            Condition::All(all) => {
                if all.is_empty() {
                    return Ok("1".into());
                }
                let parts = all
                    .iter()
                    .map(|c| self.judged(sql, table, alias, c, negated))
                    .collect::<Result<Vec<_>, _>>()?;
                format!("({})", parts.join(" AND "))
            }
            Condition::Any(any) => {
                if any.is_empty() {
                    return Ok("0".into());
                }
                let parts = any
                    .iter()
                    .map(|c| self.judged(sql, table, alias, c, negated))
                    .collect::<Result<Vec<_>, _>>()?;
                format!("({})", parts.join(" OR "))
            }
            Condition::Not(c) => format!("(NOT {})", self.judged(sql, table, alias, c, true)?),
        })
    }

    /// A field as SQL, and the kind of value it gives.
    fn field(
        &self,
        sql: &mut Sql,
        table: &Table,
        alias: &str,
        field: &Field,
    ) -> Result<(String, ColumnType), DbError> {
        Ok(match field {
            Field::Value(o) => (
                self.operand(sql, table, alias, o)?,
                self.schema.operand_type(table, o)?,
            ),
            Field::Count(r) => {
                let (from, ..) = self.related(sql, table, alias, r)?;
                (format!("(SELECT COUNT(*) {from})"), ColumnType::Int)
            }
            Field::Exists(r) => {
                let (from, ..) = self.related(sql, table, alias, r)?;
                (format!("EXISTS (SELECT 1 {from})"), ColumnType::Bool)
            }
            Field::Max(r, column) => {
                let (from, theirs, other) = self.related(sql, table, alias, r)?;
                let ty = other.require(column)?.ty;
                (
                    format!("(SELECT MAX({theirs}.{}) {from})", quote(column)),
                    ty,
                )
            }
            Field::Newest {
                related,
                by,
                column,
            } => {
                let (from, theirs, other) = self.related(sql, table, alias, related)?;
                let ty = other.require(column)?.ty;
                // The largest `by`, nulls lowest; of equals, the last, as
                // MemoryPlace's `max_by` gives.
                (
                    format!(
                        "(SELECT {theirs}.{} {from} ORDER BY {theirs}.{} IS NULL, {theirs}.{} DESC, {theirs}.rowid DESC LIMIT 1)",
                        quote(column),
                        quote(by),
                        quote(by),
                    ),
                    ty,
                )
            }
        })
    }

    fn sort_key(
        &self,
        sql: &mut Sql,
        table: &Table,
        alias: &str,
        by: &OrderBy,
    ) -> Result<String, DbError> {
        Ok(match by {
            OrderBy::Operand(o) => self.operand(sql, table, alias, o)?,
            OrderBy::FirstOf(a, b) => format!(
                "COALESCE({}, {})",
                self.operand(sql, table, alias, a)?,
                self.operand(sql, table, alias, b)?
            ),
        })
    }

    /// The WHERE and ORDER BY of a select over `alias`: its filter, rows
    /// after its `after` in its order, and its order, ties in the order the
    /// rows were added.
    fn picking(
        &self,
        sql: &mut Sql,
        select: &Select,
        alias: &str,
    ) -> Result<(String, String), DbError> {
        let table = self.table(select.table)?;
        let mut filter = self.condition(sql, table, alias, &select.filter)?;
        if let Some(after) = &select.after {
            // Rows that come after `after` in the order: equal on every
            // earlier sort and later on this one. Nulls sort lowest, so
            // descending they come after every value.
            let mut ways = Vec::new();
            for (i, (sort, value)) in select.order.iter().zip(after).enumerate() {
                let mut parts = Vec::new();
                for (earlier, value) in select.order[..i].iter().zip(after) {
                    let (Sort::Asc(by) | Sort::Desc(by)) = earlier;
                    let key = self.sort_key(sql, table, alias, by)?;
                    let mark = sql.bind(value);
                    parts.push(format!("COALESCE({key} = {mark}, 0)"));
                }
                parts.push(match sort {
                    Sort::Asc(by) => {
                        let key = self.sort_key(sql, table, alias, by)?;
                        let mark = sql.bind(value);
                        format!("COALESCE({key} > {mark}, 0)")
                    }
                    Sort::Desc(by) => {
                        let key = self.sort_key(sql, table, alias, by)?;
                        let again = self.sort_key(sql, table, alias, by)?;
                        let mark = sql.bind(value);
                        format!("({key} IS NULL OR COALESCE({again} < {mark}, 0))")
                    }
                });
                ways.push(format!("({})", parts.join(" AND ")));
            }
            let later = if ways.is_empty() {
                "0".to_string()
            } else {
                ways.join(" OR ")
            };
            filter = format!("{filter} AND ({later})");
        }
        let mut order = Vec::new();
        for sort in &select.order {
            // SQLite puts nulls first ascending and last descending, as
            // the contract does.
            order.push(match sort {
                Sort::Asc(by) => format!("{} ASC", self.sort_key(sql, table, alias, by)?),
                Sort::Desc(by) => format!("{} DESC", self.sort_key(sql, table, alias, by)?),
            });
        }
        order.push(format!("{alias}.rowid ASC"));
        Ok((filter, order.join(", ")))
    }

    /// A select's SQL. With `typed`, it reads its fields' kinds too, for
    /// decoding; a select inside a condition needs only its SQL.
    fn select_sql(&self, sql: &mut Sql, select: &Select, limit: bool) -> Result<String, DbError> {
        let (text, _) = self.select_typed(sql, select, limit, &[])?;
        Ok(text)
    }

    fn select_typed(
        &self,
        sql: &mut Sql,
        select: &Select,
        limit: bool,
        extra: &[&str],
    ) -> Result<(String, Vec<ColumnType>), DbError> {
        let table = self.table(select.table)?;
        let alias = sql.alias();
        let mut fields = Vec::new();
        let mut types = Vec::new();
        for field in &select.fields {
            let (text, ty) = self.field(sql, table, &alias, field)?;
            fields.push(text);
            types.push(ty);
        }
        for column in extra {
            fields.push(format!("{alias}.{}", quote(column)));
        }
        if fields.is_empty() {
            fields.push("1".into());
        }
        let (filter, order) = self.picking(sql, select, &alias)?;
        let mut text = format!(
            "SELECT {} FROM {} AS {alias} WHERE {filter} ORDER BY {order}",
            fields.join(", "),
            quote(select.table)
        );
        if let (true, Some(n)) = (limit, select.limit) {
            text.push_str(&format!(" LIMIT {}", i64::try_from(n).unwrap_or(i64::MAX)));
        }
        Ok((text, types))
    }

    fn rows(
        &self,
        text: &str,
        sql: &Sql,
        types: &[ColumnType],
    ) -> Result<Vec<Vec<Value>>, DbError> {
        let mut statement = self.conn.prepare_cached(text).map_err(failed)?;
        let mut rows = statement
            .query(rusqlite::params_from_iter(sql.params.iter()))
            .map_err(failed)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(failed)? {
            let mut values = Vec::with_capacity(types.len());
            for (i, ty) in types.iter().enumerate() {
                values.push(decode(row.get_ref(i).map_err(failed)?, *ty)?);
            }
            out.push(values);
        }
        Ok(out)
    }

    fn execute(&self, text: &str, params: Vec<SqlValue>) -> Result<usize, DbError> {
        self.conn
            .prepare_cached(text)
            .and_then(|mut statement| statement.execute(rusqlite::params_from_iter(params.iter())))
            .map_err(failed)
    }

    /// The rows of `table` that meet `filter`, each by its rowid, oldest
    /// first, with the values of `columns`.
    fn hits(
        &self,
        table: &Table,
        filter: &Condition,
        columns: &[&str],
    ) -> Result<Vec<(i64, Vec<Value>)>, DbError> {
        let mut sql = Sql::default();
        let alias = sql.alias();
        let filter = self.condition(&mut sql, table, &alias, filter)?;
        let mut fields = vec![format!("{alias}.rowid")];
        let mut types = vec![ColumnType::Int];
        for column in columns {
            fields.push(format!("{alias}.{}", quote(column)));
            types.push(table.require(column)?.ty);
        }
        let text = format!(
            "SELECT {} FROM {} AS {alias} WHERE {filter} ORDER BY {alias}.rowid",
            fields.join(", "),
            quote(table.name)
        );
        Ok(self
            .rows(&text, &sql, &types)?
            .into_iter()
            .map(|mut values| {
                let rowid = match values.remove(0) {
                    Value::Int(i) => i,
                    _ => 0,
                };
                (rowid, values)
            })
            .collect())
    }

    fn insert_row(
        &self,
        insert: &Insert,
        existing: Existing,
        index: &Reindex,
    ) -> Result<(bool, Option<i64>), DbError> {
        let explicit_key = match existing {
            Existing::Refuse => self.schema.check_new_row(insert)?,
            _ => {
                self.schema.check_insert(insert)?;
                None
            }
        };
        let table = self.table(insert.table)?;
        let (done, planned) = self.change(table.name, || {
            let mut row = Vec::new();
            for column in &table.columns {
                let given = insert.values.iter().find(|(n, _)| *n == column.name);
                row.push(match given {
                    Some((_, v)) => v.clone(),
                    None => column.default.clone().unwrap_or(Value::Null),
                });
            }
            let at = |name: &str| table.columns.iter().position(|c| c.name == name);
            // A table keyed by its increasing key cannot clash: the key is
            // new. Any other primary key can.
            let present = match table.key() {
                Some(key) if table.primary_key == [key.name] => None,
                _ => {
                    let same = Condition::All(
                        table
                            .primary_key
                            .iter()
                            .map(|c| match at(c).map(|i| &row[i]) {
                                Some(Value::Null) | None => Condition::IsNull(crate::col(c)),
                                Some(v) => Condition::Eq(crate::col(c), v.clone()),
                            })
                            .collect(),
                    );
                    let given: Vec<&str> = insert.values.iter().map(|(n, _)| *n).collect();
                    self.hits(table, &same, &given)?.into_iter().next()
                }
            };
            if let Some((rowid, old)) = present {
                return match existing {
                    Existing::Refuse => Err(refused(table, None, ConstraintKind::PrimaryKey)),
                    Existing::Keep => Ok((((false, None), Vec::new()), Touched::default())),
                    Existing::Replace => {
                        let planned = self.insert_index(table, rowid, index, false)?;
                        if table.constraints.contains(&Constraint::Immutable) {
                            return Err(refused(table, None, ConstraintKind::Immutable));
                        }
                        let pointed_at = referenced(self.schema, table.name);
                        let mut left = Vec::new();
                        let mut sets = Vec::new();
                        let mut params = Vec::new();
                        for ((name, value), old) in insert.values.iter().zip(&old) {
                            fixed(table, name, old, value)?;
                            if pointed_at.contains(name) {
                                left.push((*name, old.clone()));
                            }
                            sets.push(format!("{} = ?", quote(name)));
                            params.push(param(value));
                        }
                        if !sets.is_empty() {
                            params.push(SqlValue::Integer(rowid));
                            self.execute(
                                &format!(
                                    "UPDATE {} SET {} WHERE rowid = ?",
                                    quote(table.name),
                                    sets.join(", ")
                                ),
                                params,
                            )?;
                        }
                        Ok((
                            ((true, None), planned),
                            Touched {
                                rows: vec![rowid],
                                left,
                            },
                        ))
                    }
                };
            }
            let key = match table.key() {
                Some(key) => {
                    let assigned = if let Some(assigned) = explicit_key {
                        let duplicates = self.conn.query_row(
                            &format!("SELECT EXISTS (SELECT 1 FROM {} WHERE {} = ?1)", quote(table.name), quote(key.name)),
                            [assigned],
                            |r| r.get(0),
                        ).map_err(failed)?;
                        if duplicates {
                            let (column, kind) = if table.primary_key == [key.name] {
                                (None, ConstraintKind::PrimaryKey)
                            } else {
                                (Some(key.name), ConstraintKind::Unique)
                            };
                            return Err(refused(table, column, kind));
                        }
                        self.conn.execute(
                            &format!(r#"UPDATE "{KEYS}" SET last = MAX(last, ?2) WHERE name = ?1"#),
                            rusqlite::params![table.name, assigned],
                        ).map_err(failed)?;
                        assigned
                    } else {
                        self.conn.query_row(
                            &format!(r#"UPDATE "{KEYS}" SET last = last + 1 WHERE name = ?1 RETURNING last"#),
                            [table.name],
                            |r| r.get(0),
                        ).map_err(failed)?
                    };
                    if let Some(i) = at(key.name) {
                        row[i] = Value::Int(assigned);
                    }
                    Some(assigned)
                }
                None => None,
            };
            let names: Vec<String> = table.columns.iter().map(|c| quote(c.name)).collect();
            let marks = vec!["?"; names.len()];
            self.execute(
                &format!(
                    "INSERT INTO {} ({}) VALUES ({})",
                    quote(table.name),
                    names.join(", "),
                    marks.join(", ")
                ),
                row.iter().map(param).collect(),
            )?;
            let rowid = self.conn.last_insert_rowid();
            Ok((
                ((true, key), self.insert_index(table, rowid, index, true)?),
                Touched {
                    rows: vec![rowid],
                    left: Vec::new(),
                },
            ))
        })?;
        self.reindexed(table.name, planned);
        Ok(done)
    }

    fn partition_of(&self, table: &Table, rowid: i64) -> Result<Option<String>, DbError> {
        let Some(column) = self.schema.search_partition(table.name) else {
            return Ok(None);
        };
        self.conn
            .query_row(
                &format!(
                    "SELECT {} FROM {} WHERE rowid = ?1",
                    quote(column),
                    quote(table.name)
                ),
                [rowid],
                |row| row.get(0),
            )
            .map(Some)
            .map_err(failed)
    }

    fn insert_index(
        &self,
        table: &Table,
        rowid: i64,
        index: &Reindex,
        added: bool,
    ) -> Result<Vec<IndexChange>, DbError> {
        let partition = self.partition_of(table, rowid)?;
        let action = match index {
            Reindex::Set(words) => IndexAction::Set(words.clone()),
            _ if added && partition.is_some() => IndexAction::Set(None),
            _ => return Ok(Vec::new()),
        };
        Ok(vec![IndexChange {
            rowid,
            partition,
            action,
        }])
    }

    /// Keeps the index changes once their rows are kept.
    fn reindexed(&self, table: &'static str, planned: Vec<IndexChange>) {
        if planned.is_empty() {
            return;
        }
        let mut words = self.words.borrow_mut();
        for IndexChange {
            rowid,
            partition,
            action,
        } in planned
        {
            if let Some(partition) = partition {
                let index = words.partitioned.entry(table).or_default();
                match action {
                    IndexAction::Set(words) => index.put(&partition, rowid, words),
                    IndexAction::Remove => index.remove(&partition, rowid),
                }
            } else {
                let index = words.global.entry(table).or_default();
                match action {
                    IndexAction::Set(Some(words)) => {
                        index.insert(rowid, words);
                    }
                    IndexAction::Set(None) | IndexAction::Remove => {
                        index.remove(&rowid);
                    }
                }
            }
        }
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

/// What one change did to its table, for the check after it.
#[derive(Default)]
struct Touched {
    /// The rows it added or changed, by rowid.
    rows: Vec<i64>,
    /// The values rows held, before it, in the columns that references
    /// point at: a reference to one may now name no row.
    left: Vec<(&'static str, Value)>,
}

/// Which rows a check looks at: every row, or those one change to `table`
/// could have made break a rule.
enum Scope<'a> {
    All,
    Change {
        table: &'a str,
        touched: &'a Touched,
    },
}

/// The columns of `table` that a reference, in any table, points at.
fn referenced(schema: &Schema, table: &str) -> Vec<&'static str> {
    let mut out = Vec::new();
    for other in schema.tables() {
        for column in &other.columns {
            if let Some(r) = &column.references
                && r.table == table
                && !out.contains(&r.column)
            {
                out.push(r.column);
            }
        }
    }
    out
}

/// `expr` is one of `values`, as SQL, its parameters added to `params`. A
/// list of any length is one JSON parameter where it can be.
fn one_of(expr: &str, values: &[Value], params: &mut Vec<SqlValue>) -> String {
    if let [value] = values {
        params.push(param(value));
        return format!("{expr} = ?");
    }
    match json(values) {
        Some(array) => {
            params.push(SqlValue::Text(array));
            format!("{expr} IN (SELECT value FROM json_each(?))")
        }
        None => {
            params.extend(values.iter().map(param));
            format!("{expr} IN ({})", vec!["?"; values.len()].join(", "))
        }
    }
}

/// Checks the rules, as MemoryPlace checks them after every change: for
/// each table in the schema's order, each row oldest first, each column in
/// order, null where none may be, a positive column, and a reference to no
/// row; then its primary key, then each unique column.
///
/// After one change (`Scope::Change`), every rule held before it, so only
/// what it touched can break one: in its table, the rows it added or
/// changed, and the keys and unique values they hold; and, in any table,
/// the rows whose references held a value it took away. Those are checked
/// in the same order, so the first rule broken is the same, without reading
/// the rest of the database.
fn check(conn: &rusqlite::Connection, schema: &Schema, scope: Scope<'_>) -> Result<(), DbError> {
    for table in schema.tables() {
        let (whole, rows, left) = match &scope {
            Scope::All => (true, None, &[][..]),
            Scope::Change { table: t, touched } => (
                *t == table.name,
                Some(if *t == table.name {
                    &touched.rows[..]
                } else {
                    &[][..]
                }),
                &touched.left[..],
            ),
        };
        let changed = match &scope {
            Scope::All => None,
            Scope::Change { table, .. } => Some(*table),
        };
        let mut cases = Vec::new();
        let mut kinds = Vec::new();
        let mut params = Vec::new();
        // Which rows to look at, when not every row.
        let mut candidates = Vec::new();
        let mut candidate_params = Vec::new();
        if let Some(rows) = rows
            && !rows.is_empty()
        {
            let ids: Vec<Value> = rows.iter().map(|r| Value::Int(*r)).collect();
            candidates.push(one_of("t.rowid", &ids, &mut candidate_params));
        }
        for column in &table.columns {
            let c = format!("t.{}", quote(column.name));
            if whole && !column.nullable {
                cases.push(format!("{c} IS NULL"));
                kinds.push((column.name, ConstraintKind::NotNull));
            }
            let positive = table
                .constraints
                .iter()
                .any(|k| matches!(k, Constraint::Positive(p) if *p == column.name));
            if whole && positive {
                cases.push(format!("(typeof({c}) = 'integer' AND {c} <= 0)"));
                kinds.push((column.name, ConstraintKind::Positive));
            }
            let Some(reference) = &column.references else {
                continue;
            };
            if !whole && changed != Some(reference.table) {
                continue;
            }
            if changed == Some(reference.table) {
                let gone: Vec<Value> = left
                    .iter()
                    .filter(|(name, v)| *name == reference.column && !v.is_null())
                    .map(|(_, v)| v.clone())
                    .collect();
                if !gone.is_empty() {
                    candidates.push(one_of(&c, &gone, &mut candidate_params));
                }
            }
            let except = match &reference.except {
                Some(v) => {
                    params.push(param(v));
                    format!(" AND {c} IS NOT ?")
                }
                None => String::new(),
            };
            cases.push(format!(
                "({c} IS NOT NULL{except} AND NOT EXISTS (SELECT 1 FROM {} AS r WHERE r.{} = {c}))",
                quote(reference.table),
                quote(reference.column)
            ));
            kinds.push((column.name, ConstraintKind::Reference));
        }
        let look = match &scope {
            Scope::All => Some("1".to_string()),
            Scope::Change { .. } if candidates.is_empty() => None,
            Scope::Change { .. } => Some(candidates.join(" OR ")),
        };
        if let (false, Some(look)) = (cases.is_empty(), look) {
            let whens: Vec<String> = cases
                .iter()
                .enumerate()
                .map(|(i, case)| format!("WHEN {case} THEN {i}"))
                .collect();
            let text = format!(
                "SELECT broken FROM (SELECT t.rowid AS at, CASE {} END AS broken FROM {} AS t WHERE {look}) WHERE broken IS NOT NULL ORDER BY at LIMIT 1",
                whens.join(" "),
                quote(table.name)
            );
            params.extend(candidate_params);
            let broken: Option<i64> = conn
                .prepare_cached(&text)
                .and_then(|mut statement| {
                    statement.query_row(rusqlite::params_from_iter(params.iter()), |r| r.get(0))
                })
                .map(Some)
                .or_else(|e| match e {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    e => Err(failed(e)),
                })?;
            if let Some(i) = broken {
                let (column, kind) = usize::try_from(i)
                    .ok()
                    .and_then(|i| kinds.get(i))
                    .copied()
                    .ok_or_else(|| DbError::Backend("a check named no rule".into()))?;
                return Err(refused(table, Some(column), kind));
            }
        }
        if !whole {
            check_matching(conn, schema, table, changed, None)?;
            continue;
        }
        let rows = match rows {
            None => None,
            Some([]) => continue,
            Some(rows) => Some(rows),
        };
        if !table.primary_key.is_empty() {
            let same: Vec<String> = table
                .primary_key
                .iter()
                .map(|c| format!("a.{0} IS b.{0}", quote(c)))
                .collect();
            if repeats(conn, table.name, &same.join(" AND "), "1", rows)? {
                return Err(refused(table, None, ConstraintKind::PrimaryKey));
            }
        }
        for column in table.columns.iter().filter(|c| c.unique) {
            let name = quote(column.name);
            let same = format!("a.{name} = b.{name}");
            if repeats(
                conn,
                table.name,
                &same,
                &format!("a.{name} IS NOT NULL"),
                rows,
            )? {
                return Err(refused(table, Some(column.name), ConstraintKind::Unique));
            }
        }
        for step in schema.checked_steps(table.name) {
            if let CheckedStep::AddUnique { columns, .. } = step {
                let same: Vec<_> = columns
                    .iter()
                    .map(|c| format!("a.{0} = b.{0}", quote(c)))
                    .collect();
                if repeats(conn, table.name, &same.join(" AND "), "1", rows)? {
                    return Err(refused(table, None, ConstraintKind::Unique));
                }
            }
        }
        check_matching(conn, schema, table, changed, rows)?;
    }
    Ok(())
}

/// Checks that rows of `table` agree with the rows they refer to: only
/// `rows`, the changed ones, if given, or every row. A table that refers to
/// itself is always checked whole, since a changed row may be one that
/// others refer to.
fn check_matching(
    conn: &rusqlite::Connection,
    schema: &Schema,
    table: &Table,
    changed: Option<&str>,
    rows: Option<&[i64]>,
) -> Result<(), DbError> {
    for step in schema.checked_steps(table.name) {
        let CheckedStep::AddMatching {
            reference, columns, ..
        } = step
        else {
            continue;
        };
        let target = table
            .require(reference)?
            .references
            .as_ref()
            .ok_or_else(|| {
                DbError::Schema(format!("{}.{reference} is not a reference", table.name))
            })?;
        if changed.is_some_and(|changed| changed != table.name && changed != target.table) {
            continue;
        }
        let local = quote(reference);
        let agree: Vec<_> = columns
            .iter()
            .map(|(local, remote)| format!("t.{} IS r.{}", quote(local), quote(remote)))
            .collect();
        let except = if target.except.is_some() {
            format!(" AND t.{local} IS NOT ?")
        } else {
            String::new()
        };
        let mut params: Vec<_> = target.except.iter().map(param).collect();
        let among = match rows {
            Some(rows) if target.table != table.name => {
                let ids: Vec<Value> = rows.iter().map(|r| Value::Int(*r)).collect();
                format!(" AND {}", one_of("t.rowid", &ids, &mut params))
            }
            _ => String::new(),
        };
        let text = format!(
            "SELECT EXISTS (SELECT 1 FROM {} t WHERE t.{local} IS NOT NULL{except}{among} AND NOT EXISTS (SELECT 1 FROM {} r WHERE r.{} = t.{local} AND {}))",
            quote(table.name),
            quote(target.table),
            quote(target.column),
            agree.join(" AND "),
        );
        let broken: bool = conn
            .query_row(&text, rusqlite::params_from_iter(params.iter()), |r| {
                r.get(0)
            })
            .map_err(failed)?;
        if broken {
            return Err(refused(table, Some(reference), ConstraintKind::Reference));
        }
    }
    Ok(())
}

/// Whether two rows of `table` are the `same`, one of them meeting
/// `filter` and, when `rows` names some, being one of them.
fn repeats(
    conn: &rusqlite::Connection,
    table: &str,
    same: &str,
    filter: &str,
    rows: Option<&[i64]>,
) -> Result<bool, DbError> {
    let mut params = Vec::new();
    let among = match rows {
        Some(rows) => {
            let ids: Vec<Value> = rows.iter().map(|r| Value::Int(*r)).collect();
            one_of("a.rowid", &ids, &mut params)
        }
        None => "1".into(),
    };
    let text = format!(
        "SELECT EXISTS (SELECT 1 FROM {t} AS a CROSS JOIN {t} AS b WHERE {among} AND {filter} AND {same} AND b.rowid <> a.rowid)",
        t = quote(table)
    );
    conn.prepare_cached(&text)
        .and_then(|mut statement| {
            statement.query_row(rusqlite::params_from_iter(params.iter()), |r| r.get(0))
        })
        .map_err(failed)
}

impl FastConnection<'_> {
    fn search_matching(
        &self,
        select: &Select,
        matched: impl Fn(i64) -> bool,
    ) -> Result<Vec<Found>, DbError> {
        let table = self.table(select.table)?;
        let Some(column) = table.search else {
            return Err(DbError::Schema(format!(
                "table {} is not searchable",
                table.name
            )));
        };
        // Every row the select picks, without its limit, with its text and
        // rowid; the row's words are matched here, and the limit applied
        // to the rows that match.
        let mut sql = Sql::default();
        let (text, mut types) = self.select_typed(&mut sql, select, false, &[column, "rowid"])?;
        types.push(ColumnType::Text);
        types.push(ColumnType::Int);
        let limit = select
            .limit
            .map(|n| usize::try_from(n).unwrap_or(usize::MAX));
        let mut found = Vec::new();
        for mut values in self.rows(&text, &sql, &types)? {
            if limit.is_some_and(|n| found.len() >= n) {
                break;
            }
            let rowid = match values.pop() {
                Some(Value::Int(rowid)) => rowid,
                _ => continue,
            };
            let text = match values.pop() {
                Some(Value::Text(t)) => t,
                _ => String::new(),
            };
            if matched(rowid) {
                found.push(Found {
                    row: Row::new(values),
                    text,
                });
            }
        }
        Ok(found)
    }
}

impl BackendConnection for FastConnection<'_> {
    fn select(&self, select: &Select) -> Result<Vec<Row>, DbError> {
        self.schema.check_select(select)?;
        let mut sql = Sql::default();
        let (text, types) = self.select_typed(&mut sql, select, true, &[])?;
        Ok(self
            .rows(&text, &sql, &types)?
            .into_iter()
            .map(Row::new)
            .collect())
    }

    fn count(&self, count: &Count) -> Result<i64, DbError> {
        self.schema.check_count(count)?;
        let table = self.table(count.table)?;
        let mut sql = Sql::default();
        let alias = sql.alias();
        let filter = self.condition(&mut sql, table, &alias, &count.filter)?;
        let text = format!(
            "SELECT COUNT(*) FROM {} AS {alias} WHERE {filter}",
            quote(count.table)
        );
        match self
            .rows(&text, &sql, &[ColumnType::Int])?
            .first()
            .and_then(|r| r.first())
        {
            Some(Value::Int(n)) => Ok(*n),
            _ => Err(DbError::Backend("a count gave no number".into())),
        }
    }

    fn group(&self, group: &Group) -> Result<Vec<Row>, DbError> {
        self.schema.check_group(group)?;
        let table = self.table(group.table)?;
        let mut sql = Sql::default();
        let alias = sql.alias();
        let mut fields = vec![self.operand(&mut sql, table, &alias, &group.by)?];
        let mut types = vec![self.schema.operand_type(table, &group.by)?];
        for also in &group.also {
            fields.push(self.operand(&mut sql, table, &alias, also)?);
            types.push(self.schema.operand_type(table, also)?);
        }
        let max = format!("MAX({alias}.{})", quote(group.max));
        fields.push("COUNT(*)".into());
        types.push(ColumnType::Int);
        fields.push(max.clone());
        types.push(table.require(group.max)?.ty);
        let filter = self.condition(&mut sql, table, &alias, &group.filter)?;
        // The `by` expression again, for GROUP BY, with its own parameters
        // after the filter's.
        let by = self.operand(&mut sql, table, &alias, &group.by)?;
        // Largest first, nulls last; of equals, the group first seen first.
        let text = format!(
            "SELECT {} FROM {} AS {alias} WHERE {filter} GROUP BY {by} ORDER BY {max} DESC, MIN({alias}.rowid)",
            fields.join(", "),
            quote(group.table)
        );
        Ok(self
            .rows(&text, &sql, &types)?
            .into_iter()
            .map(Row::new)
            .collect())
    }

    fn search(&self, select: &Select, terms: &Terms) -> Result<Vec<Found>, DbError> {
        self.schema.check_search_select(select)?;
        let words = self.words.borrow();
        let index = words.global.get(select.table);
        self.search_matching(select, |rowid| {
            index
                .and_then(|index| index.get(&rowid))
                .is_some_and(|words| words.matches(terms))
        })
    }

    fn search_partition(
        &self,
        select: &Select,
        partition: &Value,
        terms: &Terms,
    ) -> Result<Vec<Found>, DbError> {
        let column = self
            .schema
            .check_partition_search_select(select, partition)?;
        let Value::Text(text) = partition else {
            return Err(DbError::Schema("a search partition must be text".into()));
        };
        let words = self.words.borrow();
        let Some(index) = words.partitioned.get(select.table) else {
            return Ok(Vec::new());
        };
        let matched: std::collections::HashSet<_> = index.matching(text, terms).collect();
        if matched.is_empty() {
            return Ok(Vec::new());
        }
        let select = select
            .clone()
            .filter(Condition::Eq(crate::col(column), partition.clone()));
        self.search_matching(&select, |rowid| matched.contains(&rowid))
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
        self.schema.check_update(update)?;
        let table = self.table(update.table)?;
        let searched = table
            .search
            .and_then(|column| update.set.iter().position(|(n, _)| *n == column));
        let (done, planned) = self.change(table.name, || {
            let columns: Vec<&str> = update.set.iter().map(|(n, _)| *n).collect();
            let hits = self.hits(table, &update.filter, &columns)?;
            let pointed_at = referenced(self.schema, table.name);
            let mut touched = Touched::default();
            let mut planned = Vec::new();
            if !hits.is_empty() && table.constraints.contains(&Constraint::Immutable) {
                return Err(refused(table, None, ConstraintKind::Immutable));
            }
            for (rowid, mut old) in hits.iter().cloned() {
                touched.rows.push(rowid);
                let was_null = searched.is_none_or(|i| old[i].is_null());
                let entry = match index {
                    Reindex::Set(words) => Some(words.clone()),
                    Reindex::SetIfNull(words) if was_null => Some(Some(words.clone())),
                    _ => None,
                };
                if let Some(words) = entry {
                    planned.push(IndexChange {
                        rowid,
                        partition: self.partition_of(table, rowid)?,
                        action: IndexAction::Set(words),
                    });
                }
                for ((name, _), value) in update.set.iter().zip(&old) {
                    if pointed_at.contains(name) {
                        touched.left.push((*name, value.clone()));
                    }
                }
                let mut sets = Vec::new();
                let mut params = Vec::new();
                for (i, (name, assign)) in update.set.iter().enumerate() {
                    // A column set twice sees its first new value.
                    let before = update.set[..i]
                        .iter()
                        .rposition(|(n, _)| n == name)
                        .map_or_else(|| old[i].clone(), |j| old[j].clone());
                    let new = match assign {
                        Assign::To(v) => v.clone(),
                        Assign::IfNull(v) if before.is_null() => v.clone(),
                        Assign::IfNull(_) => before.clone(),
                    };
                    fixed(table, name, &before, &new)?;
                    old[i] = new.clone();
                    sets.push(format!("{} = ?", quote(name)));
                    params.push(param(&new));
                }
                if !sets.is_empty() {
                    params.push(SqlValue::Integer(rowid));
                    self.execute(
                        &format!(
                            "UPDATE {} SET {} WHERE rowid = ?",
                            quote(table.name),
                            sets.join(", ")
                        ),
                        params,
                    )?;
                }
            }
            Ok(((hits.len() as u64, planned), touched))
        })?;
        self.reindexed(table.name, planned);
        Ok(done)
    }

    fn delete(&self, delete: &Delete) -> Result<u64, DbError> {
        self.schema.check_delete(delete)?;
        let table = self.table(delete.table)?;
        let (done, planned) = self.change(table.name, || {
            let pointed_at = referenced(self.schema, table.name);
            let hits = self.hits(table, &delete.filter, &pointed_at)?;
            let mut touched = Touched::default();
            for (_, values) in &hits {
                for (name, value) in pointed_at.iter().zip(values) {
                    touched.left.push((*name, value.clone()));
                }
            }
            if !hits.is_empty() {
                for (constraint, kind) in [
                    (Constraint::Immutable, ConstraintKind::Immutable),
                    (Constraint::NoDelete, ConstraintKind::NoDelete),
                ] {
                    if table.constraints.contains(&constraint) {
                        return Err(refused(table, None, kind));
                    }
                }
            }
            let planned = hits
                .iter()
                .map(|&(rowid, _)| {
                    Ok(IndexChange {
                        rowid,
                        partition: self.partition_of(table, rowid)?,
                        action: IndexAction::Remove,
                    })
                })
                .collect::<Result<Vec<_>, DbError>>()?;
            for chunk in hits.chunks(500) {
                let marks = vec!["?"; chunk.len()];
                self.execute(
                    &format!(
                        "DELETE FROM {} WHERE rowid IN ({})",
                        quote(table.name),
                        marks.join(", ")
                    ),
                    chunk
                        .iter()
                        .map(|(rowid, _)| SqlValue::Integer(*rowid))
                        .collect(),
                )?;
            }
            Ok(((hits.len() as u64, planned), touched))
        })?;
        self.reindexed(table.name, planned);
        Ok(done)
    }
}
