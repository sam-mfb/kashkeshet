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
    let mut statement = conn
        .prepare(&format!(
            "SELECT rowid, {} FROM {} ORDER BY rowid",
            q(partition),
            q(table)
        ))
        .map_err(failed)?;
    let mut expected = BTreeMap::<String, Vec<i64>>::new();
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(failed)?;
    for row in rows {
        let (rowid, partition) = row.map_err(failed)?;
        expected
            .entry(name(table, &partition))
            .or_default()
            .push(rowid);
    }

    let incorrect = || {
        DbError::Backend(format!(
            "the partitioned index of {table} disagrees with its rows"
        ))
    };
    for index in indexes(conn, table).map_err(failed)? {
        let mut statement = conn
            .prepare(&format!("SELECT rowid FROM {} ORDER BY rowid", q(&index)))
            .map_err(failed)?;
        let indexed = statement
            .query_map([], |row| row.get(0))
            .map_err(failed)?
            .collect::<rusqlite::Result<Vec<i64>>>()
            .map_err(failed)?;
        if indexed != expected.remove(&index).unwrap_or_default() {
            return Err(incorrect());
        }
    }
    if !expected.is_empty() {
        return Err(incorrect());
    }
    Ok(())
}
