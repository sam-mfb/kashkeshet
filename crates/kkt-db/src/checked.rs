//! A product built on the shared crates can replace tables in a transaction.
//! Each replacement requires a check before the backend can drop the original.

use crate::{Connection, Count, DbError, Evolve, Group, Row, Schema, Select, Step, Upgrade};

mod plans;
mod schema;

pub use plans::{PlannedMigration, pending_plans, plan_migrations};
pub use schema::Replacement;

#[derive(Clone, Debug)]
pub struct Pair {
    pub old: &'static str,
    pub new: &'static str,
    /// Fills the replacement. When carrying the key counter, an insert
    /// into this replacement may give the old row's key explicitly. It
    /// must be positive, unique, and no higher than `Connection::last_key`.
    pub copy: fn(&Connection) -> Result<(), DbError>,
    /// Confirms the replacement after every copy and backend check, while
    /// both tables are still readable. Returning an error rolls back.
    pub check: fn(&ReadOnly) -> Result<(), DbError>,
    /// Preserve the high water mark even if the last row was deleted.
    pub carry_key: bool,
}

/// Applied to newly created tables before copying rows.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CheckedStep {
    /// Makes the selected columns unique together. Rows with null in any
    /// of the selected columns do not clash. A clash is
    /// [`crate::ConstraintKind::Unique`] with no column.
    AddUnique {
        table: &'static str,
        columns: Vec<&'static str>,
    },
    /// Each local column must agree with its counterpart in the referenced row.
    /// `reference` names the local column that contains the reference.
    /// A null reference or its declared exempt value has no row to compare.
    /// For a reference to a row, null matches only null. A mismatch is a
    /// [`crate::ConstraintKind::Reference`] error on the reference column.
    AddMatching {
        table: &'static str,
        reference: &'static str,
        columns: Vec<(&'static str, &'static str)>,
    },
    /// Indexes `column` separately for each value of `partition` (which must
    /// be fixed, non-null text with no default). An update that would change
    /// the row ID of `table` is refused before anything is written, with a
    /// [`DbError::Schema`] error naming `table`.
    AddSearch {
        table: &'static str,
        column: &'static str,
        partition: &'static str,
    },
}

#[derive(Clone, Debug)]
pub struct CheckedMigration {
    pub steps: Vec<Step>,
    pub checked: Vec<CheckedStep>,
    pub pairs: Vec<Pair>,
}

#[derive(Clone, Debug)]
pub enum Migration {
    Ordinary(Vec<Step>),
    Checked(CheckedMigration),
}

#[derive(Clone, Debug)]
pub struct Plan {
    pub name: &'static str,
    pub migrations: Vec<Migration>,
}

impl Plan {
    /// Names in creation order, including tables since replaced.
    pub fn tables(&self) -> Vec<&'static str> {
        self.migrations
            .iter()
            .flat_map(|migration| match migration {
                Migration::Ordinary(steps) => steps,
                Migration::Checked(migration) => &migration.steps,
            })
            .filter_map(|step| match step {
                Step::AddTable(table) => Some(table.name),
                _ => None,
            })
            .collect()
    }
}

/// The check sees uncommitted rows but has no write operations.
pub struct ReadOnly<'a> {
    connection: &'a Connection<'a>,
    last_key: Option<i64>,
}

impl<'a> ReadOnly<'a> {
    pub fn new(connection: &'a Connection<'a>) -> Self {
        Self {
            connection,
            last_key: None,
        }
    }
    /// The old table's high-water mark in a check that carries its counter.
    pub fn last_key(&self) -> Result<i64, DbError> {
        self.last_key.ok_or_else(no_last_key)
    }

    pub fn select(&self, select: &Select) -> Result<Vec<Row>, DbError> {
        self.connection.select(select)
    }
    pub fn first(&self, select: &Select) -> Result<Option<Row>, DbError> {
        self.connection.first(select)
    }
    pub fn count(&self, count: &Count) -> Result<i64, DbError> {
        self.connection.count(count)
    }
    pub fn group(&self, group: &Group) -> Result<Vec<Row>, DbError> {
        self.connection.group(group)
    }
}

pub(crate) fn no_last_key() -> DbError {
    DbError::Schema("last_key requires a replacement carrying its key counter".into())
}

pub trait EvolveChecked: Evolve {
    /// Apply the ordinary steps, then the checked steps. Copy all pairs,
    /// transfer counters, and verify the transferred counters and any new
    /// partitioned indexes. Run every pair's check before dropping the old
    /// tables, children before parents. Commit the version with these changes
    /// or roll everything back on any error.
    fn apply_checked(
        &self,
        set: &'static str,
        version: u32,
        before: &Schema,
        after: &Schema,
        migration: &CheckedMigration,
    ) -> Result<(), DbError>;
    /// Reports the upgrades the plans would make, without applying them.
    /// An ordinary `Evolve::pending` call with an older set refuses a file
    /// already upgraded to a newer plan version.
    fn pending_plans(&self, plans: &[Plan]) -> Result<Vec<Upgrade>, DbError>;

    /// Brings the database to the plans' latest versions and reports the
    /// upgrades it applied. Each migration uses its own transaction.
    fn migrate_plans(&self, plans: &[Plan]) -> Result<Vec<Upgrade>, DbError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Column, Table};

    #[test]
    fn plan_includes_both_sides_of_a_replacement() {
        let add = |name| Step::AddTable(Table::new(name, vec![Column::key("id")], vec!["id"]));
        let plan = Plan {
            name: "example",
            migrations: vec![
                Migration::Ordinary(vec![add("items")]),
                Migration::Checked(CheckedMigration {
                    steps: vec![add("items_v2")],
                    checked: vec![],
                    pairs: vec![Pair {
                        old: "items",
                        new: "items_v2",
                        copy: |_| Ok(()),
                        check: |_| Ok(()),
                        carry_key: true,
                    }],
                }),
            ],
        };
        assert_eq!(plan.tables(), ["items", "items_v2"]);
    }
}
