//! SQLite's checked replacement within a migration transaction.

use crate::conn::{SqliteConnection, constraint_error, db_error};
use crate::open::{apply_steps, check_references, record};
use crate::sql::{q, search_table};
use crate::{ddl, partition};
use kkt_db::{
    BackendConnection, CheckedMigration, CheckedStep, ConstraintKind, DbError, Schema, Table,
};
use rusqlite::{Connection, OptionalExtension};

pub(crate) fn apply(
    conn: &Connection,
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

    apply_steps(conn, before, &migration.steps)?;
    let during = replacement.during();
    for step in &migration.checked {
        make(conn, during, step)?;
    }
    let mut counters = Vec::new();
    for pair in &migration.pairs {
        let counter = if pair.carry_key {
            last_key(conn, pair.old)?
        } else {
            0
        };
        let schema = replacement.copy_schema(pair, counter);
        let connection = SqliteConnection::for_copy(conn, &schema);
        let copied = (pair.copy)(&connection.connection(&schema));
        connection.check_write()?;
        copied?;
        counters.push(counter);
    }
    for (pair, &counter) in migration.pairs.iter().zip(&counters) {
        if pair.carry_key {
            carry(conn, pair.new, counter)?;
            if last_key(conn, pair.new)? != counter || last_key(conn, pair.old)? != counter {
                return Err(DbError::Backend(format!(
                    "{} did not carry {}'s key counter",
                    pair.new, pair.old
                )));
            }
        }
    }
    check_references(conn)?;
    for step in &migration.checked {
        if let CheckedStep::AddSearch {
            table,
            partition: column,
            ..
        } = step
        {
            partition::verify(conn, table, column)?;
        }
    }

    let connection = SqliteConnection::new(conn, during, false);
    let read = connection.connection(during);
    for (pair, counter) in migration.pairs.iter().zip(counters) {
        replacement.check(pair, &read, counter)?;
    }
    for table in replacement.drops() {
        drop_table(conn, during, during.require(table)?)?;
    }
    record(conn, set, version)
}

fn last_key(conn: &Connection, table: &str) -> Result<i64, DbError> {
    let failed = |error| db_error(error, table);
    let last = conn
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = ?1",
            [table],
            |row| row.get(0),
        )
        .optional()
        .map_err(failed)?;
    Ok(last.unwrap_or(0))
}

fn carry(conn: &Connection, table: &str, counter: i64) -> Result<(), DbError> {
    let failed = |error| db_error(error, table);
    let changed = conn
        .execute(
            "UPDATE sqlite_sequence SET seq = max(seq, ?2) WHERE name = ?1",
            rusqlite::params![table, counter],
        )
        .map_err(failed)?;
    if changed == 0 {
        conn.execute(
            "INSERT INTO sqlite_sequence (name, seq) VALUES (?1, ?2)",
            rusqlite::params![table, counter],
        )
        .map_err(failed)?;
    }
    Ok(())
}

fn make(conn: &Connection, schema: &Schema, step: &CheckedStep) -> Result<(), DbError> {
    match step {
        CheckedStep::AddUnique { table, columns } => {
            let index = constraint_name(schema, table, step, "unique")?;
            let statement = ddl::unique_index(table, &index, columns);
            conn.execute(&statement, [])
                .map_err(|error| constraint_error(error, schema, table))?;
        }
        CheckedStep::AddMatching {
            table,
            reference,
            columns,
        } => {
            let declaration = schema.require(table)?.require(reference)?;
            let link = declaration.references.as_ref().ok_or_else(|| {
                DbError::Schema(format!("{table}.{reference} is not a reference"))
            })?;
            let base = constraint_name(schema, table, step, "matching")?;
            let matches = |local: &str, remote: &str| {
                columns
                    .iter()
                    .map(|(from, to)| format!("{local}.{} IS {remote}.{}", q(from), q(to)))
                    .collect::<Vec<_>>()
                    .join(" AND ")
            };
            let applies = |alias: &str| {
                let reference = q(reference);
                let mut predicate = format!("{alias}.{reference} IS NOT NULL");
                if let Some(except) = &link.except {
                    predicate.push_str(&format!(
                        " AND {alias}.{reference} IS NOT {}",
                        ddl::literal(except)
                    ));
                }
                predicate
            };
            let owner = q(link.table);
            let key = q(link.column);
            let local_reference = q(reference);
            let source = q(table);
            let invalid = |local: &str| {
                format!(
                    "{} AND NOT EXISTS (SELECT 1 FROM {owner} AS r WHERE r.{key} = {local}.{local_reference} AND {})",
                    applies(local),
                    matches(local, "r")
                )
            };
            let failed = |error| db_error(error, table);
            let broken: bool = conn
                .query_row(
                    &format!(
                        "SELECT EXISTS (SELECT 1 FROM {source} AS c WHERE {})",
                        invalid("c")
                    ),
                    [],
                    |row| row.get(0),
                )
                .map_err(failed)?;
            if broken {
                return Err(DbError::Constraint {
                    table: table.to_string(),
                    column: Some(reference.to_string()),
                    kind: ConstraintKind::Reference,
                });
            }

            let refuse = ddl::raise("Reference", table, Some(reference));
            for (event, suffix) in [("INSERT", "insert"), ("UPDATE", "update")] {
                let name = q(&format!("{base}_{suffix}"));
                conn.execute(
                    &format!(
                        "CREATE TRIGGER {name} AFTER {event} ON {source} WHEN {} {refuse}",
                        invalid("NEW")
                    ),
                    [],
                )
                .map_err(failed)?;
            }
            // The referenced row may change without an update to the row
            // that names it. Read both sides after the change, including
            // when a row refers to itself.
            let inbound = q(&format!("{base}_owner"));
            let mut watched = vec![link.column];
            for &(_, column) in columns {
                if !watched.contains(&column) {
                    watched.push(column);
                }
            }
            let watched = watched.into_iter().map(q).collect::<Vec<_>>().join(", ");
            conn.execute(
                &format!(
                    "CREATE TRIGGER {inbound} AFTER UPDATE OF {watched} ON {owner}
                 WHEN EXISTS (SELECT 1 FROM {source} AS c WHERE {}
                   AND c.{local_reference} = NEW.{key} AND NOT ({})) {refuse}",
                    applies("c"),
                    matches("c", "NEW")
                ),
                [],
            )
            .map_err(failed)?;
        }
        CheckedStep::AddSearch {
            table,
            column,
            partition: field,
        } => {
            partition::backfill(conn, table, column, field)
                .map_err(|error| db_error(error, table))?;
        }
        _ => {
            return Err(DbError::Schema(
                "that checked migration step is unsupported by SQLite".into(),
            ));
        }
    }
    Ok(())
}

fn constraint_name(
    schema: &Schema,
    table: &str,
    step: &CheckedStep,
    kind: &str,
) -> Result<String, DbError> {
    let ordinal = schema
        .checked_steps(table)
        .position(|declared| declared == step)
        .ok_or_else(|| DbError::Schema(format!("no checked step for {table}")))?;
    Ok(format!("kkt_{}_{}_{kind}_{ordinal}", table.len(), table))
}

fn drop_table(conn: &Connection, schema: &Schema, table: &Table) -> Result<(), DbError> {
    let failed = |error| db_error(error, table.name);
    for column in &table.columns {
        if column
            .references
            .as_ref()
            .is_some_and(|link| link.except.is_some())
        {
            for event in ["delete", "rename"] {
                let name = ddl::reference_trigger_name(table.name, column.name, event);
                conn.execute(&format!("DROP TRIGGER IF EXISTS {name}"), [])
                    .map_err(failed)?;
            }
        }
    }
    for step in schema.checked_steps(table.name) {
        if matches!(step, CheckedStep::AddMatching { .. }) {
            let name = constraint_name(schema, table.name, step, "matching")?;
            conn.execute(
                &format!("DROP TRIGGER IF EXISTS {}", q(&format!("{name}_owner"))),
                [],
            )
            .map_err(failed)?;
        }
    }
    if schema.search_partition(table.name).is_some() {
        for index in partition::indexes(conn, table.name).map_err(failed)? {
            conn.execute(&format!("DROP TABLE {}", q(&index)), [])
                .map_err(failed)?;
        }
    } else if table.search.is_some() {
        conn.execute(&format!("DROP TABLE {}", q(&search_table(table.name))), [])
            .map_err(failed)?;
    }
    conn.execute(&format!("DROP TABLE {}", q(table.name)), [])
        .map_err(failed)?;
    Ok(())
}
