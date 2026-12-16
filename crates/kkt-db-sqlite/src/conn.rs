//! [`kkt_db::BackendConnection`] over one SQLite connection: runs the SQL
//! [`crate::sql`] writes, reads rows back as kkt-db values, keeps search
//! indexes in step with their tables with the words kkt-db hands it, and
//! turns SQLite's errors into kkt-db's.

use crate::partition;
use crate::sql::{OnConflict, Sql, Statement, match_query, q, search_table};
use kkt_db::search::{Found, Reindex, Terms, Words};
use kkt_db::{
    BackendConnection, CheckedStep, ColumnType, ConstraintKind, Count, DbError, Delete, Group,
    Insert, Row, Schema, Select, Table, Update, Value,
};
use rusqlite::types::ValueRef;
use rusqlite::{ErrorCode, ffi};
use std::cell::RefCell;

pub(crate) struct SqliteConnection<'a> {
    conn: &'a rusqlite::Connection,
    schema: &'a Schema,
    write: bool,
    savepoints: bool,
    // A failed savepoint cleanup — or, during a migration's copy where
    // operations run without savepoints, any failed write — means this
    // transaction must not continue or commit. Keep the first error.
    failed_write: RefCell<Option<DbError>>,
}

/// SQLite's error as kkt-db's, for a change to `table` of `schema`.
pub(crate) fn constraint_error(error: rusqlite::Error, schema: &Schema, table: &str) -> DbError {
    if let rusqlite::Error::SqliteFailure(code, Some(message)) = &error
        && code.extended_code == ffi::SQLITE_CONSTRAINT_UNIQUE
        && let Some(declaration) = schema.table(table)
    {
        let names = |columns: &[&str]| {
            let columns: Vec<_> = columns
                .iter()
                .map(|column| format!("{table}.{column}"))
                .collect();
            format!("UNIQUE constraint failed: {}", columns.join(", "))
        };
        if message != &names(&declaration.primary_key)
            && !declaration.columns.iter().any(|column| column.unique && message == &names(&[column.name]))
            && schema.checked_steps(table).any(|step| {
                matches!(step, CheckedStep::AddUnique { columns, .. } if message == &names(columns))
            })
        {
            return DbError::Constraint { table: table.into(), column: None, kind: ConstraintKind::Unique };
        }
    }
    match db_error(error, table) {
        // A clash on the columns of a primary key kept as `UNIQUE` (beside
        // an increasing key) is a primary-key clash.
        DbError::Constraint {
            kind: ConstraintKind::Unique,
            column,
            ..
        } if schema
            .table(table)
            .is_some_and(|t| t.key().is_some_and(|k| t.primary_key != [k.name]))
            && column.as_deref().is_some_and(|c| {
                schema
                    .table(table)
                    .is_some_and(|t| t.primary_key.contains(&c))
            }) =>
        {
            DbError::Constraint {
                table: table.to_string(),
                column: None,
                kind: ConstraintKind::PrimaryKey,
            }
        }
        other => other,
    }
}

/// SQLite's error as kkt-db's, for a change to `table`.
pub(crate) fn db_error(error: rusqlite::Error, table: &str) -> DbError {
    if let rusqlite::Error::SqliteFailure(failure, message) = &error
        && failure.code == ErrorCode::ConstraintViolation
    {
        let message = message.clone().unwrap_or_default();
        if let Some(raised) = message.strip_prefix("kkt-db: ") {
            // Raised by a trigger of ours: `<kind> <table>[.<column>]`.
            let mut parts = raised.splitn(2, ' ');
            let kind = match parts.next() {
                Some("Immutable") => Some(ConstraintKind::Immutable),
                Some("NoDelete") => Some(ConstraintKind::NoDelete),
                Some("Fixed") => Some(ConstraintKind::Fixed),
                Some("Positive") => Some(ConstraintKind::Positive),
                Some("Reference") => Some(ConstraintKind::Reference),
                _ => None,
            };
            if let Some(kind) = kind {
                let at = parts.next().unwrap_or(table);
                let (table, column) = match at.split_once('.') {
                    Some((t, c)) => (t.to_string(), Some(c.to_string())),
                    None => (at.to_string(), None),
                };
                return DbError::Constraint {
                    table,
                    column,
                    kind,
                };
            }
        }
        let kind = match failure.extended_code {
            ffi::SQLITE_CONSTRAINT_PRIMARYKEY => Some(ConstraintKind::PrimaryKey),
            ffi::SQLITE_CONSTRAINT_UNIQUE => Some(ConstraintKind::Unique),
            ffi::SQLITE_CONSTRAINT_NOTNULL => Some(ConstraintKind::NotNull),
            ffi::SQLITE_CONSTRAINT_FOREIGNKEY => Some(ConstraintKind::Reference),
            _ => None,
        };
        if let Some(kind) = kind {
            // SQLite names the column as `table.column` after a colon,
            // except for foreign keys.
            let column = message
                .rsplit_once(": ")
                .and_then(|(_, at)| at.split(", ").next())
                .and_then(|at| at.split_once('.'))
                .map(|(_, c)| c.to_string());
            return DbError::Constraint {
                table: table.to_string(),
                column,
                kind,
            };
        }
    }
    DbError::Backend(error.to_string())
}

/// A value SQLite returned, as the column type says it is.
fn decode(value: ValueRef<'_>, ty: ColumnType) -> Result<Value, DbError> {
    Ok(match (value, ty) {
        (ValueRef::Null, _) => Value::Null,
        (ValueRef::Integer(v), ColumnType::Bool) => Value::Bool(v != 0),
        (ValueRef::Integer(v), _) => Value::Int(v),
        (ValueRef::Text(v), _) => Value::Text(
            std::str::from_utf8(v)
                .map_err(|e| DbError::Backend(format!("text that is not UTF-8: {e}")))?
                .to_string(),
        ),
        (ValueRef::Blob(v), _) => Value::Bytes(v.to_vec()),
        (ValueRef::Real(v), _) => {
            return Err(DbError::Backend(format!(
                "a real number, {v}, where kkt-db has none"
            )));
        }
    })
}

impl<'a> SqliteConnection<'a> {
    pub(crate) fn new(conn: &'a rusqlite::Connection, schema: &'a Schema, write: bool) -> Self {
        Self {
            conn,
            schema,
            write,
            savepoints: true,
            failed_write: RefCell::new(None),
        }
    }

    /// A writable connection for a checked migration's `pair.copy`,
    /// which already runs inside the migration transaction: operations
    /// skip per-row savepoints and latch the first write error so the
    /// migration fails even if the copy handles it.
    pub(crate) fn for_copy(conn: &'a rusqlite::Connection, schema: &'a Schema) -> Self {
        Self {
            conn,
            schema,
            write: true,
            savepoints: false,
            failed_write: RefCell::new(None),
        }
    }

    fn rows(&self, sql: &Sql, table: &str) -> Result<Vec<Row>, DbError> {
        self.read_rows(sql, |error| db_error(error, table))
    }

    fn read_rows(
        &self,
        sql: &Sql,
        failed: impl Fn(rusqlite::Error) -> DbError,
    ) -> Result<Vec<Row>, DbError> {
        let mut statement = self.conn.prepare_cached(&sql.text).map_err(&failed)?;
        let mut rows = statement
            .query(rusqlite::params_from_iter(sql.params.iter()))
            .map_err(&failed)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(&failed)? {
            let mut values = Vec::with_capacity(sql.types.len());
            for (i, ty) in sql.types.iter().enumerate() {
                let value = row.get_ref(i).map_err(&failed)?;
                values.push(decode(value, *ty)?);
            }
            out.push(Row::new(values));
        }
        Ok(out)
    }

    fn execute(&self, sql: &Sql, table: &str) -> Result<usize, DbError> {
        let mut statement = self
            .conn
            .prepare_cached(&sql.text)
            .map_err(|e| db_error(e, table))?;
        statement
            .execute(rusqlite::params_from_iter(sql.params.iter()))
            .map_err(|e| constraint_error(e, self.schema, table))
    }

    fn writable(&self) -> Result<(), DbError> {
        if self.write {
            self.check_write()
        } else {
            Err(DbError::ReadOnly)
        }
    }

    pub(crate) fn check_write(&self) -> Result<(), DbError> {
        match &*self.failed_write.borrow() {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    fn search_rows(
        &self,
        table: &str,
        filter: &kkt_db::Condition,
    ) -> Result<Vec<SearchRow>, DbError> {
        let sql = Statement::new(self.schema).rowids(table, filter)?;
        self.rows(&sql, table)?
            .into_iter()
            .map(SearchRow::decode)
            .collect()
    }

    fn inserted_partition(
        &self,
        table: &Table,
        insert: &Insert,
        column: &str,
        rowid: i64,
    ) -> Result<String, DbError> {
        let supplied = insert
            .values
            .iter()
            .find(|(name, _)| *name == column)
            .map(|(_, value)| value)
            .or_else(|| table.column(column).and_then(|c| c.default.as_ref()));
        if let Some(Value::Text(partition)) = supplied {
            return Ok(partition.clone());
        }
        let sql = format!(
            "SELECT {} FROM {} WHERE rowid = ?1",
            q(column),
            q(table.name)
        );
        self.conn
            .query_row(&sql, [rowid], |row| row.get(0))
            .map_err(|error| db_error(error, table.name))
    }

    fn index_inserted(
        &self,
        table: &Table,
        insert: &Insert,
        rowid: i64,
        index: &Reindex,
    ) -> Result<(), DbError> {
        if table.search.is_none() {
            return Ok(());
        }
        let words = added(index);
        if let Some(column) = self.schema.search_partition(table.name) {
            let partition = self.inserted_partition(table, insert, column, rowid)?;
            let fts = partition::name(table.name, &partition);
            return partition::insert_new(self.conn, &fts, rowid, words)
                .map_err(|error| db_error(error, table.name));
        }
        self.reindex(
            table,
            &[SearchRow {
                rowid,
                partition: None,
            }],
            words,
            false,
        )
    }

    /// Runs the SQL of one write operation. Ordinary writes keep a
    /// partitioned table's row and FTS changes together with a
    /// savepoint, even if a caller handles an error inside a larger
    /// write. In a checked migration's copy (`!self.savepoints`),
    /// savepoints are omitted and the first SQL write error is latched
    /// so the migration fails even if the copy handles it.
    fn sql_write<T>(
        &self,
        table: &str,
        run: impl FnOnce() -> Result<T, DbError>,
    ) -> Result<T, DbError> {
        if !self.savepoints {
            let result = run();
            if let Err(error) = &result {
                self.failed_write
                    .borrow_mut()
                    .get_or_insert_with(|| error.clone());
            }
            return result;
        }
        if self.schema.search_partition(table).is_none() {
            return run();
        }
        let failed = |error| db_error(error, table);
        self.conn
            .execute_batch("SAVEPOINT kkt_partition_write")
            .map_err(failed)?;
        let result = run().and_then(|value| {
            self.conn
                .execute_batch("RELEASE kkt_partition_write")
                .map_err(failed)?;
            Ok(value)
        });
        if let Err(error) = &result
            && self
                .conn
                .execute_batch("ROLLBACK TO kkt_partition_write; RELEASE kkt_partition_write")
                .is_err()
        {
            // Even if the work handles this error, refuse later writes and
            // the commit. Running another statement could use autocommit.
            *self.failed_write.borrow_mut() = Some(error.clone());
        }
        result
    }

    fn reindex(
        &self,
        table: &Table,
        rows: &[SearchRow],
        words: Option<&Words>,
        deleted: bool,
    ) -> Result<(), DbError> {
        if table.search.is_none() {
            return Ok(());
        }
        let failed = |e| db_error(e, table.name);
        for row in rows {
            if let Some(value) = &row.partition {
                let index = partition::name(table.name, value);
                if deleted {
                    partition::remove(self.conn, &index, row.rowid).map_err(failed)?;
                } else {
                    partition::set(self.conn, &index, row.rowid, words).map_err(failed)?;
                }
            } else {
                let index = q(&search_table(table.name));
                self.conn
                    .execute(
                        &format!("DELETE FROM {index} WHERE rowid = ?1"),
                        [row.rowid],
                    )
                    .map_err(failed)?;
                if let Some(words) = words {
                    index_words(self.conn, table.name, row.rowid, words).map_err(failed)?;
                }
            }
        }
        Ok(())
    }

    fn save_partitioned(
        &self,
        table: &Table,
        insert: &Insert,
        index: &Reindex,
        column: &'static str,
    ) -> Result<(), DbError> {
        let mut insert = insert.clone();
        let previous = if let Some(key) = primary_key(table, &insert) {
            self.search_rows(table.name, &key)?.into_iter().next()
        } else {
            None
        };
        if let Some(partition) = previous.and_then(|row| row.partition)
            && !insert.values.iter().any(|(name, _)| *name == column)
        {
            insert = insert.value(column, partition);
        }
        let mut sql = Statement::new(self.schema).insert(&insert, OnConflict::Replace)?;
        sql.text
            .push_str(&format!(" RETURNING rowid, {}", q(column)));
        sql.types.extend([ColumnType::Int, ColumnType::Text]);
        self.sql_write(table.name, || {
            let rows = self.read_rows(&sql, |error| {
                constraint_error(error, self.schema, table.name)
            })?;
            for row in rows {
                let row = SearchRow::decode(row)?;
                match index {
                    Reindex::Set(words) => self.reindex(table, &[row], words.as_ref(), false)?,
                    _ => {
                        if let Some(value) = row.partition {
                            let index = partition::name(table.name, &value);
                            partition::keep(self.conn, &index, row.rowid)
                                .map_err(|error| db_error(error, table.name))?;
                        }
                    }
                }
            }
            Ok(())
        })
    }

    fn found(&self, sql: &Sql, table: &str) -> Result<Vec<Found>, DbError> {
        Ok(self
            .rows(sql, table)?
            .into_iter()
            .map(|row| {
                let mut values = row.into_values();
                let text = match values.pop() {
                    Some(Value::Text(text)) => text,
                    _ => String::new(),
                };
                Found {
                    row: Row::new(values),
                    text,
                }
            })
            .collect())
    }
}

struct SearchRow {
    rowid: i64,
    partition: Option<String>,
}

impl SearchRow {
    fn decode(row: Row) -> Result<Self, DbError> {
        Ok(Self {
            rowid: row.get(0)?,
            partition: if row.values().len() > 1 {
                Some(row.get(1)?)
            } else {
                None
            },
        })
    }
}

fn primary_key(table: &Table, insert: &Insert) -> Option<kkt_db::Condition> {
    let conditions: Option<Vec<_>> = table
        .primary_key
        .iter()
        .map(|column| {
            let value = insert
                .values
                .iter()
                .find(|(name, _)| name == column)
                .map(|(_, value)| value)
                .or_else(|| table.column(column)?.default.as_ref())?;
            Some(kkt_db::Condition::Eq(kkt_db::col(column), value.clone()))
        })
        .collect();
    conditions.map(kkt_db::Condition::All)
}

/// The words a new row gets: what `index` sets, or none.
fn added(index: &Reindex) -> Option<&Words> {
    match index {
        Reindex::Set(words) => words.as_ref(),
        Reindex::Keep | Reindex::SetIfNull(_) => None,
    }
}

/// Indexes `words` for row `rowid` of `table`.
pub(crate) fn index_words(
    conn: &rusqlite::Connection,
    table: &str,
    rowid: i64,
    words: &Words,
) -> rusqlite::Result<()> {
    let words = words.as_slice();
    conn.execute(
        &format!(
            "INSERT INTO {} (rowid, words) VALUES (?1, ?2)",
            q(&search_table(table))
        ),
        rusqlite::params![rowid, words.join(" ")],
    )?;
    Ok(())
}

impl BackendConnection for SqliteConnection<'_> {
    fn select(&self, select: &Select) -> Result<Vec<Row>, DbError> {
        let sql = Statement::new(self.schema).select(select)?;
        self.rows(&sql, select.table)
    }

    fn count(&self, count: &Count) -> Result<i64, DbError> {
        let sql = Statement::new(self.schema).count(count)?;
        match self.rows(&sql, count.table)?.first() {
            Some(row) => row.get(0),
            None => Ok(0),
        }
    }

    fn group(&self, group: &Group) -> Result<Vec<Row>, DbError> {
        let sql = Statement::new(self.schema).group(group)?;
        self.rows(&sql, group.table)
    }

    fn search(&self, select: &Select, terms: &Terms) -> Result<Vec<Found>, DbError> {
        let sql = Statement::new(self.schema).search(select, match_query(terms.as_slice()))?;
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        self.found(&sql, select.table)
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
        let Value::Text(value) = partition else {
            return Err(DbError::Schema("a search partition must be text".into()));
        };
        let index = partition::name(select.table, value);
        if terms.is_empty()
            || !partition::exists(self.conn, &index)
                .map_err(|error| db_error(error, select.table))?
        {
            return Ok(Vec::new());
        }
        let select = select.clone().filter(kkt_db::Condition::Eq(
            kkt_db::col(column),
            partition.clone(),
        ));
        let sql = Statement::new(self.schema).search_index(
            &select,
            &index,
            match_query(terms.as_slice()),
        )?;
        self.found(&sql, select.table)
    }

    fn insert(&self, insert: &Insert, index: &Reindex) -> Result<Option<i64>, DbError> {
        self.writable()?;
        let sql = Statement::new(self.schema).insert(insert, OnConflict::Fail)?;
        let table = self.schema.require(insert.table)?;
        self.sql_write(table.name, || {
            self.execute(&sql, table.name)?;
            let rowid = self.conn.last_insert_rowid();
            self.index_inserted(table, insert, rowid, index)?;
            Ok(table.key().map(|_| rowid))
        })
    }

    fn insert_unless_present(&self, insert: &Insert, index: &Reindex) -> Result<bool, DbError> {
        self.writable()?;
        let sql = Statement::new(self.schema).insert(insert, OnConflict::Keep)?;
        let table = self.schema.require(insert.table)?;
        self.sql_write(table.name, || {
            let inserted = self.execute(&sql, table.name)? > 0;
            if inserted {
                let rowid = self.conn.last_insert_rowid();
                self.index_inserted(table, insert, rowid, index)?;
            }
            Ok(inserted)
        })
    }

    fn save(&self, insert: &Insert, index: &Reindex) -> Result<(), DbError> {
        self.writable()?;
        let table = self.schema.require(insert.table)?;
        if let Some(column) = self.schema.search_partition(table.name) {
            return self.save_partitioned(table, insert, index, column);
        }
        let sql = Statement::new(self.schema).insert(insert, OnConflict::Replace)?;
        self.sql_write(table.name, || {
            self.execute(&sql, insert.table)?;
            if let Reindex::Set(words) = index
                && table.search.is_some()
            {
                // Ordinary search preserves the legacy selection of the saved row.
                let key = kkt_db::Condition::All(
                    table
                        .primary_key
                        .iter()
                        .filter_map(|c| {
                            insert
                                .values
                                .iter()
                                .find(|(n, _)| n == c)
                                .map(|(_, v)| kkt_db::Condition::Eq(kkt_db::col(c), v.clone()))
                        })
                        .collect(),
                );
                let rows = self.search_rows(table.name, &key)?;
                self.reindex(table, &rows, words.as_ref(), false)?;
            }
            Ok(())
        })
    }

    fn update(&self, update: &Update, index: &Reindex) -> Result<u64, DbError> {
        self.writable()?;
        let sql = Statement::new(self.schema).update(update)?;
        let table = self.schema.require(update.table)?;
        self.sql_write(table.name, || {
            let (rows, words) = match (index, table.search) {
                (Reindex::Set(words), Some(_)) => (
                    self.search_rows(table.name, &update.filter)?,
                    words.as_ref(),
                ),
                (Reindex::SetIfNull(words), Some(column)) => {
                    let was_null = kkt_db::Condition::All(vec![
                        update.filter.clone(),
                        kkt_db::Condition::IsNull(kkt_db::col(column)),
                    ]);
                    (self.search_rows(table.name, &was_null)?, Some(words))
                }
                _ => (Vec::new(), None),
            };
            let changed = self.execute(&sql, update.table)?;
            self.reindex(table, &rows, words, false)?;
            Ok(changed as u64)
        })
    }

    fn delete(&self, delete: &Delete) -> Result<u64, DbError> {
        self.writable()?;
        let sql = Statement::new(self.schema).delete(delete)?;
        let table = self.schema.require(delete.table)?;
        self.sql_write(table.name, || {
            let rows = if table.search.is_some() {
                self.search_rows(table.name, &delete.filter)?
            } else {
                Vec::new()
            };
            let removed = self.execute(&sql, delete.table)?;
            self.reindex(table, &rows, None, true)?;
            Ok(removed as u64)
        })
    }
}
