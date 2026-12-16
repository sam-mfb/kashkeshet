//! Each search partition has its own contentless FTS5 table.

use crate::sql::q;
use crate::{conn::db_error, ddl};
use kkt_db::DbError;
use kkt_db::search::{Indexer, Words};
use rusqlite::Connection;
use std::collections::BTreeMap;
use std::fmt::Write;

fn prefix(table: &str) -> String {
    format!("kkt_fts_{table}_p")
}

pub(crate) fn name(table: &str, partition: &str) -> String {
    let mut name = prefix(table);
    for byte in partition.bytes() {
        // Writing into a String cannot fail.
        let _ = write!(name, "{byte:02x}");
    }
    name
}

pub(crate) fn exists(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)",
        [name],
        |row| row.get(0),
    )
}

pub(crate) fn indexes(conn: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    let prefix = prefix(table);
    let mut statement = conn.prepare(
        "SELECT name FROM sqlite_schema
         WHERE type = 'table' AND substr(name, 1, length(?1)) = ?1 ORDER BY name",
    )?;
    statement
        .query_map([&prefix], |row| row.get::<_, String>(0))?
        .filter_map(|row| match row {
            // The hexadecimal suffix distinguishes a partition from a
            // shadow table or an index belonging to a longer table name.
            Ok(name)
                if !name.strip_prefix(&prefix).is_some_and(|suffix| {
                    suffix.len().is_multiple_of(2) && suffix.bytes().all(|b| b.is_ascii_hexdigit())
                }) =>
            {
                None
            }
            other => Some(other),
        })
        .collect()
}

fn missing_table(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(_, Some(message)) if message.contains("no such table")
    )
}

/// Indexes a newly inserted row `rowid` in `index`, creating the
/// partition's FTS5 table only when the cached insert reports it
/// absent (never created, or removed by an earlier rollback). Callers
/// use this only when `rowid` was just inserted and cannot already have
/// an entry in `index`; updates and replacements go through [`set`].
pub(crate) fn insert_new(
    conn: &Connection,
    index: &str,
    rowid: i64,
    words: Option<&Words>,
) -> rusqlite::Result<()> {
    let words = words
        .map(|words| words.as_slice().join(" "))
        .unwrap_or_default();
    let sql = format!("INSERT INTO {} (rowid, words) VALUES (?1, ?2)", q(index));
    let try_insert = || {
        conn.prepare_cached(&sql)
            .and_then(|mut statement| statement.execute(rusqlite::params![rowid, &words]))
    };
    match try_insert() {
        Ok(_) => Ok(()),
        Err(error) if missing_table(&error) => {
            conn.execute(&ddl::fts_index(index), [])?;
            try_insert()?;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

pub(crate) fn set(
    conn: &Connection,
    index: &str,
    rowid: i64,
    words: Option<&Words>,
) -> rusqlite::Result<()> {
    if exists(conn, index)? {
        remove(conn, index, rowid)?;
    } else {
        conn.execute(&ddl::fts_index(index), [])?;
    }
    insert(conn, index, rowid, words)
}

pub(crate) fn keep(conn: &Connection, index: &str, rowid: i64) -> rusqlite::Result<()> {
    if !exists(conn, index)? {
        conn.execute(&ddl::fts_index(index), [])?;
    }
    let present: bool = conn.query_row(
        &format!(
            "SELECT EXISTS (SELECT 1 FROM {} WHERE rowid = ?1)",
            q(index)
        ),
        [rowid],
        |row| row.get(0),
    )?;
    if !present {
        insert(conn, index, rowid, None)?;
    }
    Ok(())
}

fn insert(
    conn: &Connection,
    index: &str,
    rowid: i64,
    words: Option<&Words>,
) -> rusqlite::Result<()> {
    // Even a row with no terms has an entry, so membership can be checked
    // independently of which terms a search matches.
    let words = words
        .map(|words| words.as_slice().join(" "))
        .unwrap_or_default();
    conn.execute(
        &format!("INSERT INTO {} (rowid, words) VALUES (?1, ?2)", q(index)),
        rusqlite::params![rowid, words],
    )?;
    Ok(())
}

pub(crate) fn remove(conn: &Connection, index: &str, rowid: i64) -> rusqlite::Result<()> {
    conn.execute(
        &format!("DELETE FROM {} WHERE rowid = ?1", q(index)),
        [rowid],
    )?;
    Ok(())
}

pub(crate) fn backfill(
    conn: &Connection,
    table: &str,
    column: &str,
    partition: &str,
) -> rusqlite::Result<()> {
    let rows: Vec<(i64, Option<String>, String)> = conn
        .prepare(&format!(
            "SELECT rowid, {}, {} FROM {}",
            q(column),
            q(partition),
            q(table)
        ))?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let indexer = Indexer::new();
    let mut created = std::collections::HashSet::new();
    for (rowid, text, partition) in rows {
        let index = name(table, &partition);
        if created.insert(index.clone()) {
            conn.execute(&ddl::fts_index(&index), [])?;
        }
        let words = text.as_ref().map(|text| indexer.words(text));
        insert(conn, &index, rowid, words.as_ref())?;
    }
    Ok(())
}

pub(crate) fn verify(conn: &Connection, table: &str, partition: &str) -> Result<(), DbError> {
    let failed = |error| db_error(error, table);
    let incorrect = || {
        DbError::Backend(format!(
            "the partitioned index of {table} disagrees with its rows"
        ))
    };

    let mut index_statements: Vec<(String, rusqlite::Statement<'_>)> = indexes(conn, table)
        .map_err(failed)?
        .into_iter()
        .map(|index| {
            let statement = conn
                .prepare(&format!("SELECT rowid FROM {} ORDER BY rowid", q(&index)))
                .map_err(failed)?;
            Ok((index, statement))
        })
        .collect::<Result<_, DbError>>()?;
    let mut cursors: BTreeMap<&str, rusqlite::Rows<'_>> = index_statements
        .iter_mut()
        .map(|(index, statement)| {
            let rows = statement.query([]).map_err(failed)?;
            Ok((index.as_str(), rows))
        })
        .collect::<Result<_, DbError>>()?;

    let mut statement = conn
        .prepare(&format!(
            "SELECT rowid, {} FROM {} ORDER BY rowid",
            q(partition),
            q(table)
        ))
        .map_err(failed)?;
    let mut rows = statement.query([]).map_err(failed)?;
    while let Some(row) = rows.next().map_err(failed)? {
        let rowid: i64 = row.get(0).map_err(failed)?;
        let value: String = row.get(1).map_err(failed)?;
        let index = name(table, &value);
        let Some(cursor) = cursors.get_mut(index.as_str()) else {
            return Err(incorrect());
        };
        let Some(indexed) = cursor.next().map_err(failed)? else {
            return Err(incorrect());
        };
        let indexed_rowid: i64 = indexed.get(0).map_err(failed)?;
        if indexed_rowid != rowid {
            return Err(incorrect());
        }
    }

    for cursor in cursors.values_mut() {
        if cursor.next().map_err(failed)?.is_some() {
            return Err(incorrect());
        }
    }
    Ok(())
}
