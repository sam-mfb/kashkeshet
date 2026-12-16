//! A product built on the shared crates can replace tables in a transaction.
//! Each replacement requires a check before the backend can drop the original.

use crate::{Connection, Count, DbError, Evolve, Group, Row, Schema, Select, Step, Upgrade};

#[derive(Clone, Debug)]
pub struct Pair {
    pub old: &'static str,
    pub new: &'static str,
    pub copy: fn(&Connection) -> Result<(), DbError>,
    pub check: fn(&ReadOnly) -> Result<(), DbError>,
    /// Preserve the high water mark even if the last row was deleted.
    pub carry_key: bool,
}

/// Applied to newly created tables before copying rows.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum CheckedStep {
    AddUnique {
        table: &'static str,
        columns: Vec<&'static str>,
    },
    /// Each local column must agree with its counterpart in the referenced row.
    AddMatching {
        table: &'static str,
        reference: &'static str,
        columns: Vec<(&'static str, &'static str)>,
    },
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
pub struct ReadOnly<'a>(&'a Connection<'a>);

impl<'a> ReadOnly<'a> {
    pub fn new(connection: &'a Connection<'a>) -> Self {
        Self(connection)
    }
    pub fn select(&self, select: &Select) -> Result<Vec<Row>, DbError> {
        self.0.select(select)
    }
    pub fn first(&self, select: &Select) -> Result<Option<Row>, DbError> {
        self.0.first(select)
    }
    pub fn count(&self, count: &Count) -> Result<i64, DbError> {
        self.0.count(count)
    }
    pub fn group(&self, group: &Group) -> Result<Vec<Row>, DbError> {
        self.0.group(group)
    }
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
    fn pending_plans(&self, plans: &[Plan]) -> Result<Vec<Upgrade>, DbError>;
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
