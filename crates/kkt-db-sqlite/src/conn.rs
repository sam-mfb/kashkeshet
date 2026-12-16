//! [`kkt_db::BackendConnection`] over one SQLite connection: runs the SQL
//! [`crate::sql`] writes, reads rows back as kkt-db values, keeps search
//! indexes in step with their tables with the words kkt-db hands it, and
//! turns SQLite's errors into kkt-db's.

use crate::sql::{OnConflict, Sql, Statement, match_query, q, search_table};
use kkt_db::search::{Found, Reindex, Terms, Words};
use kkt_db::{
    BackendConnection, ColumnType, ConstraintKind, Count, DbError, Delete, Group, Insert, Row,
    Schema, Select, Table, Update, Value,
};
use rusqlite::types::ValueRef;
use rusqlite::{ErrorCode, ffi};

pub(crate) struct SqliteConnection<'a> {
    pub(crate) conn: &'a rusqlite::Connection,
    pub(crate) schema: &'a Schema,
    pub(crate) write: bool,
}

/// SQLite's error as kkt-db's, for a change to `table` of `schema`.
pub(crate) fn constraint_error(error: rusqlite::Error, schema: &Schema, table: &str) -> DbError {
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

impl SqliteConnection<'_> {
    fn rows(&self, sql: &Sql, table: &str) -> Result<Vec<Row>, DbError> {
        let mut statement = self
            .conn
            .prepare_cached(&sql.text)
            .map_err(|e| db_error(e, table))?;
        let mut rows = statement
            .query(rusqlite::params_from_iter(sql.params.iter()))
            .map_err(|e| db_error(e, table))?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(|e| db_error(e, table))? {
            let mut values = Vec::with_capacity(sql.types.len());
            for (i, ty) in sql.types.iter().enumerate() {
                let value = row.get_ref(i).map_err(|e| db_error(e, table))?;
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
            Ok(())
        } else {
            Err(DbError::ReadOnly)
        }
    }

    fn rowids(&self, table: &str, filter: &kkt_db::Condition) -> Result<Vec<i64>, DbError> {
        let sql = Statement::new(self.schema).rowids(table, filter)?;
        self.rows(&sql, table)?
            .into_iter()
            .map(|r| r.get::<i64>(0))
            .collect()
    }

    /// Brings the search index of `table` up to date for these rows: drops
    /// their entries, and gives each of them `words` if there are any.
    fn reindex(&self, table: &Table, rowids: &[i64], words: Option<&Words>) -> Result<(), DbError> {
        if table.search.is_none() {
            return Ok(());
        }
        let index = q(&search_table(table.name));
        let failed = |e| db_error(e, table.name);
        for rowid in rowids {
            self.conn
                .execute(&format!("DELETE FROM {index} WHERE rowid = ?1"), [rowid])
                .map_err(failed)?;
            if let Some(words) = words {
                index_words(self.conn, table.name, *rowid, words).map_err(failed)?;
            }
        }
        Ok(())
    }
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
        self.rows(&sql, select.table)?
            .into_iter()
            .map(|row| {
                let mut values = row.into_values();
                let text = match values.pop() {
                    Some(Value::Text(text)) => text,
                    _ => String::new(),
                };
                Ok(Found {
                    row: Row::new(values),
                    text,
                })
            })
            .collect()
    }

    fn search_partition(
        &self,
        _select: &Select,
        _partition: &Value,
        _terms: &Terms,
    ) -> Result<Vec<Found>, DbError> {
        Err(DbError::Schema("partitioned search is unavailable".into()))
    }

    fn insert(&self, insert: &Insert, index: &Reindex) -> Result<Option<i64>, DbError> {
        self.writable()?;
        let sql = Statement::new(self.schema).insert(insert, OnConflict::Fail)?;
        self.execute(&sql, insert.table)?;
        let table = self.schema.require(insert.table)?;
        let rowid = self.conn.last_insert_rowid();
        self.reindex(table, &[rowid], added(index))?;
        Ok(table.key().map(|_| rowid))
    }

    fn insert_unless_present(&self, insert: &Insert, index: &Reindex) -> Result<bool, DbError> {
        self.writable()?;
        let sql = Statement::new(self.schema).insert(insert, OnConflict::Keep)?;
        let inserted = self.execute(&sql, insert.table)? > 0;
        if inserted {
            let table = self.schema.require(insert.table)?;
            self.reindex(table, &[self.conn.last_insert_rowid()], added(index))?;
        }
        Ok(inserted)
    }

    fn save(&self, insert: &Insert, index: &Reindex) -> Result<(), DbError> {
        self.writable()?;
        let table = self.schema.require(insert.table)?;
        let sql = Statement::new(self.schema).insert(insert, OnConflict::Replace)?;
        self.execute(&sql, insert.table)?;
        // A save that leaves the searchable column alone keeps the row's
        // entry: an existing row's text is unchanged, and a new row's is
        // null.
        if let Reindex::Set(words) = index
            && table.search.is_some()
        {
            // The row inserted or updated, found by its primary key.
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
            let rowids = self.rowids(table.name, &key)?;
            self.reindex(table, &rowids, words.as_ref())?;
        }
        Ok(())
    }

    fn update(&self, update: &Update, index: &Reindex) -> Result<u64, DbError> {
        self.writable()?;
        let table = self.schema.require(update.table)?;
        // The rows whose entries change, found before the update changes
        // what the filter sees.
        let (rowids, words) = match (index, table.search) {
            (Reindex::Set(words), Some(_)) => {
                (self.rowids(table.name, &update.filter)?, words.as_ref())
            }
            (Reindex::SetIfNull(words), Some(column)) => {
                let was_null = kkt_db::Condition::All(vec![
                    update.filter.clone(),
                    kkt_db::Condition::IsNull(kkt_db::col(column)),
                ]);
                (self.rowids(table.name, &was_null)?, Some(words))
            }
            _ => (Vec::new(), None),
        };
        let sql = Statement::new(self.schema).update(update)?;
        let changed = self.execute(&sql, update.table)?;
        self.reindex(table, &rowids, words)?;
        Ok(changed as u64)
    }

    fn delete(&self, delete: &Delete) -> Result<u64, DbError> {
        self.writable()?;
        let table = self.schema.require(delete.table)?;
        let rowids = if table.search.is_some() {
            self.rowids(table.name, &delete.filter)?
        } else {
            Vec::new()
        };
        let sql = Statement::new(self.schema).delete(delete)?;
        let removed = self.execute(&sql, delete.table)?;
        self.reindex(table, &rowids, None)?;
        Ok(removed as u64)
    }
}
