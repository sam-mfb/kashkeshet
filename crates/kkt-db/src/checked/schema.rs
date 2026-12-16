//! Validate a replacement before any backend runs its migration.

use super::{CheckedMigration, CheckedStep, Pair, ReadOnly};
use crate::{ColumnType, Connection, Constraint, DbError, Schema, Step};

/// The schema during a replacement, its drop order, and the final schema.
pub struct Replacement {
    during: Schema,
    drops: Vec<&'static str>,
    after: Schema,
}

impl Replacement {
    /// The schema the copies and checks see.
    pub fn during(&self) -> &Schema {
        &self.during
    }

    /// The schema for one copy, with its old table's high-water mark.
    /// Read the counter at the start of the copy.
    pub fn copy_schema(&self, pair: &Pair, last_key: i64) -> Schema {
        if pair.carry_key {
            self.during.for_copy(pair.new, last_key)
        } else {
            self.during.clone()
        }
    }

    /// Runs a pair's check with the same counter given to its copy.
    pub fn check(
        &self,
        pair: &Pair,
        connection: &Connection,
        last_key: i64,
    ) -> Result<(), DbError> {
        (pair.check)(&ReadOnly {
            connection,
            last_key: pair.carry_key.then_some(last_key),
        })
    }

    /// Tables to remove after all checks succeed, children before parents.
    pub fn drops(&self) -> &[&'static str] {
        &self.drops
    }

    pub fn after(&self) -> &Schema {
        &self.after
    }

    pub(super) fn into_after(self) -> Schema {
        self.after
    }
}

impl CheckedMigration {
    /// Validate the declaration and work out the table drop order.
    pub fn prepare(&self, before: &Schema) -> Result<Replacement, DbError> {
        let mut during = before.clone();
        for step in &self.steps {
            step.apply_to(&mut during)?;
        }
        for step in &self.checked {
            step.apply_to(before, &mut during)?;
        }
        during.check_references()?;

        let mut old_names = Vec::new();
        let mut new_names = Vec::new();
        for pair in &self.pairs {
            let old = before.require(pair.old)?;
            let new = during.require(pair.new)?;
            if before.table(pair.new).is_some() {
                return Err(DbError::Schema(format!(
                    "replacement {} must be a new table",
                    pair.new
                )));
            }
            if old_names.contains(&pair.old) || new_names.contains(&pair.new) {
                return Err(DbError::Schema(format!(
                    "replacement {} to {} reuses a paired table",
                    pair.old, pair.new
                )));
            }
            if pair.carry_key && (old.key().is_none() || new.key().is_none()) {
                return Err(DbError::Schema(format!(
                    "{} and {} must both have increasing keys to carry a counter",
                    pair.old, pair.new
                )));
            }
            old_names.push(pair.old);
            new_names.push(pair.new);
        }

        let drops = drop_order(&during, &old_names)?;
        let mut after = during.clone();
        after.remove_tables(&drops);
        after.check_references()?;
        Ok(Replacement {
            during,
            drops,
            after,
        })
    }
}

fn drop_order(schema: &Schema, old_names: &[&'static str]) -> Result<Vec<&'static str>, DbError> {
    let mut remaining = old_names.to_vec();
    let mut drops = Vec::new();
    while !remaining.is_empty() {
        let next = remaining.iter().position(|name| {
            schema.tables().iter().all(|table| {
                table.name == *name
                    || drops.contains(&table.name)
                    || table.columns.iter().all(|column| {
                        column
                            .references
                            .as_ref()
                            .is_none_or(|reference| reference.table != *name)
                    })
            })
        });
        let Some(next) = next else {
            return Err(DbError::Schema(format!(
                "cannot drop tables still referenced: {}",
                remaining.join(", ")
            )));
        };
        drops.push(remaining.remove(next));
    }
    Ok(drops)
}

impl CheckedStep {
    /// The table this addition belongs to.
    pub(crate) fn table(&self) -> &'static str {
        match self {
            Self::AddUnique { table, .. }
            | Self::AddMatching { table, .. }
            | Self::AddSearch { table, .. } => table,
        }
    }

    fn apply_to(&self, before: &Schema, during: &mut Schema) -> Result<(), DbError> {
        let table = during.require(self.table())?;
        if before.table(table.name).is_some() {
            return Err(DbError::Schema(format!(
                "checked steps apply only to new tables: {}",
                table.name
            )));
        }

        match self {
            Self::AddUnique { columns, .. } => {
                if columns.is_empty() {
                    return Err(DbError::Schema(format!(
                        "{}: unique needs columns",
                        table.name
                    )));
                }
                for (i, column) in columns.iter().enumerate() {
                    table.require(column)?;
                    if columns[..i].contains(column) {
                        return Err(DbError::Schema(format!(
                            "{}: unique names {column} twice",
                            table.name
                        )));
                    }
                }
            }
            Self::AddMatching {
                reference, columns, ..
            } => {
                let target = table
                    .require(reference)?
                    .references
                    .as_ref()
                    .ok_or_else(|| {
                        DbError::Schema(format!("{}.{} is not a reference", table.name, reference))
                    })?;
                let target = during.require(target.table)?;
                if columns.is_empty() {
                    return Err(DbError::Schema(format!(
                        "{}: matching needs columns",
                        table.name
                    )));
                }
                for (i, (local, remote)) in columns.iter().enumerate() {
                    if columns[..i].iter().any(|(a, b)| a == local || b == remote) {
                        return Err(DbError::Schema(format!(
                            "{}: matching names a column twice",
                            table.name
                        )));
                    }
                    let local = table.require(local)?;
                    let remote = target.require(remote)?;
                    let kind = |ty| {
                        if ty == ColumnType::Key {
                            ColumnType::Int
                        } else {
                            ty
                        }
                    };
                    if kind(local.ty) != kind(remote.ty) {
                        return Err(DbError::Schema(format!(
                            "{}.{} cannot match {}.{}: their types differ",
                            table.name, local.name, target.name, remote.name
                        )));
                    }
                }
            }
            Self::AddSearch {
                table: name,
                column,
                partition,
            } => {
                let partition_column = table.require(partition)?;
                if partition_column.ty != ColumnType::Text
                    || partition_column.nullable
                    || partition_column.default.is_some()
                    || !table.constraints.contains(&Constraint::Fixed(partition))
                {
                    return Err(DbError::Schema(format!(
                        "{name}.{partition} must be fixed, non-null text with no default"
                    )));
                }
                Step::AddSearch {
                    table: name,
                    column,
                }
                .apply_to(during)?;
            }
        }
        during.add_checked_step(self.clone())
    }
}
