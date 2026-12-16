//! For tests: [`MemoryPlace`], a database held in memory that keeps the
//! contract, plainly and slowly; [`FastPlace`], a fast stand-in on SQLite in
//! memory, for stores' tests; [`conformance`], the checks every backend must pass; and
//! [`FaultyBackend`], which wraps a backend and makes a change fail on
//! purpose.

mod checked;
mod conformance;
#[cfg(test)]
mod differential;
mod fast;
mod memory;
mod partition_index;
mod partitioned;

pub use checked::{CheckedPlace, conformance_checked};
pub use conformance::{Place, conformance};
pub use fast::FastPlace;
pub use memory::MemoryPlace;
pub use partition_index::IndexCorruption;
pub use partitioned::conformance_partitioned;

use crate::search::{Found, Reindex, Terms};
use crate::{
    Backend, BackendConnection, Count, DbError, Delete, Done, Group, Insert, Pair, Row, Select,
    Update, Work,
};
use std::sync::{Arc, Mutex};

fn recorded_versions<'a>(
    backend: &impl crate::EvolveChecked,
    plans: &'a [crate::Plan],
) -> Result<Vec<(&'a crate::Plan, u32)>, DbError> {
    plans
        .iter()
        .map(|plan| Ok((plan, backend.version(plan.name)?)))
        .collect()
}

fn pending_plans(
    backend: &impl crate::EvolveChecked,
    plans: &[crate::Plan],
) -> Result<Vec<crate::Upgrade>, DbError> {
    crate::pending_plans(&recorded_versions(backend, plans)?)
}

fn migrate_plans(
    backend: &impl crate::EvolveChecked,
    plans: &[crate::Plan],
) -> Result<Vec<crate::Upgrade>, DbError> {
    let (upgrades, migrations) = crate::plan_migrations(&recorded_versions(backend, plans)?)?;
    for next in migrations {
        match next.migration {
            crate::Migration::Ordinary(steps) => {
                backend.apply(next.set, next.version, &next.before, &next.after, steps)?;
            }
            crate::Migration::Checked(migration) => {
                backend.apply_checked(
                    next.set,
                    next.version,
                    &next.before,
                    &next.after,
                    migration,
                )?;
            }
        }
    }
    Ok(upgrades)
}

fn counter_not_carried(pair: &Pair) -> DbError {
    DbError::Backend(format!(
        "{} did not carry {}'s key counter",
        pair.new, pair.old
    ))
}

/// The tables whose next change fails, shared by a backend's clones.
#[derive(Clone, Default)]
struct Faults(Arc<Mutex<Vec<&'static str>>>);

fn drop_failure(table: &str) -> DbError {
    DbError::Backend(format!("dropping {table} failed on purpose"))
}

impl Faults {
    fn schedule(&self, table: &'static str) {
        if let Ok(mut tables) = self.0.lock() {
            tables.push(table);
        }
    }

    fn dropping(&self, table: &str) -> Result<(), DbError> {
        if self.take(table) {
            Err(drop_failure(table))
        } else {
            Ok(())
        }
    }

    /// Whether a change to `table` fails now; if so, only this once.
    fn take(&self, table: &str) -> bool {
        let Ok(mut tables) = self.0.lock() else {
            return true;
        };
        match tables.iter().position(|t| *t == table) {
            Some(i) => {
                tables.remove(i);
                true
            }
            None => false,
        }
    }
}

/// A backend that wraps another and fails the next change to a table on
/// cue. Cloning shares both the backend and the cues.
#[derive(Clone)]
pub struct FaultyBackend {
    inner: Arc<dyn Backend>,
    faults: Faults,
}

impl FaultyBackend {
    pub fn new(inner: Arc<dyn Backend>) -> FaultyBackend {
        FaultyBackend {
            inner,
            faults: Faults::default(),
        }
    }

    /// Makes the next insert, save, update or delete on `table`, in any
    /// write through this backend or its clones, fail with
    /// [`DbError::Backend`], as if the database had failed.
    pub fn fail_next_change_to(&self, table: &'static str) {
        self.faults.schedule(table);
    }

    fn wrap(&self, work: Work) -> Work {
        let faults = self.faults.clone();
        Box::new(move |connection| {
            let faulty = Faulty::new(connection.backend(), &faults);
            work(&faulty.connection(connection.schema()))
        })
    }
}

impl Backend for FaultyBackend {
    fn read(&self, work: Work) -> Done<'_> {
        self.inner.read(self.wrap(work))
    }

    fn write(&self, work: Work) -> Done<'_> {
        self.inner.write(self.wrap(work))
    }
}

/// A connection whose changes fail where [`Faults`] says.
struct Faulty<'a> {
    inner: &'a dyn BackendConnection,
    faults: &'a Faults,
}

impl<'a> Faulty<'a> {
    fn new(inner: &'a dyn BackendConnection, faults: &'a Faults) -> Faulty<'a> {
        Faulty { inner, faults }
    }

    fn check(&self, table: &str) -> Result<(), DbError> {
        if self.faults.take(table) {
            return Err(DbError::Backend(format!(
                "a change to {table} failed on purpose"
            )));
        }
        Ok(())
    }
}

impl BackendConnection for Faulty<'_> {
    fn select(&self, select: &Select) -> Result<Vec<Row>, DbError> {
        self.inner.select(select)
    }

    fn count(&self, count: &Count) -> Result<i64, DbError> {
        self.inner.count(count)
    }

    fn group(&self, group: &Group) -> Result<Vec<Row>, DbError> {
        self.inner.group(group)
    }

    fn search(&self, select: &Select, terms: &Terms) -> Result<Vec<Found>, DbError> {
        self.inner.search(select, terms)
    }

    fn search_partition(
        &self,
        select: &Select,
        partition: &crate::Value,
        terms: &Terms,
    ) -> Result<Vec<Found>, DbError> {
        self.inner.search_partition(select, partition, terms)
    }

    fn insert(&self, insert: &Insert, index: &Reindex) -> Result<Option<i64>, DbError> {
        self.check(insert.table)?;
        self.inner.insert(insert, index)
    }

    fn insert_unless_present(&self, insert: &Insert, index: &Reindex) -> Result<bool, DbError> {
        self.check(insert.table)?;
        self.inner.insert_unless_present(insert, index)
    }

    fn save(&self, insert: &Insert, index: &Reindex) -> Result<(), DbError> {
        self.check(insert.table)?;
        self.inner.save(insert, index)
    }

    fn update(&self, update: &Update, index: &Reindex) -> Result<u64, DbError> {
        self.check(update.table)?;
        self.inner.update(update, index)
    }

    fn delete(&self, delete: &Delete) -> Result<u64, DbError> {
        self.check(delete.table)?;
        self.inner.delete(delete)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_memory_database_visits_only_its_partitions_postings() {
        let place = MemoryPlace::new();
        partitioned::visits_own_postings(
            &place,
            || place.postings_visited("new_notes"),
            |_| async {
                place.load_search_fixture(
                    "new_notes",
                    partitioned::OTHER_IDS.map(|id| {
                        vec![
                            id.into(),
                            partitioned::OTHER_PARTITION.into(),
                            partitioned::OTHER_TEXT.into(),
                        ]
                    }),
                );
            },
        )
        .await;
    }

    #[tokio::test]
    async fn the_fast_database_visits_only_its_partitions_postings() {
        let place = FastPlace::new().expect("a fast database");
        partitioned::visits_own_postings(
            &place,
            || place.postings_visited("new_notes"),
            partitioned::write_other_partition,
        )
        .await;
    }

    #[tokio::test]
    async fn the_memory_database_keeps_the_partitioned_contract() {
        conformance_partitioned(|| Box::new(MemoryPlace::new())).await;
    }

    #[tokio::test]
    async fn the_fast_database_keeps_the_partitioned_contract() {
        conformance_partitioned(|| Box::new(FastPlace::new().expect("a fast database"))).await;
    }

    #[tokio::test]
    async fn the_memory_database_keeps_the_checked_contract() {
        conformance_checked(|| Box::new(MemoryPlace::new())).await;
    }

    #[tokio::test]
    async fn the_fast_database_keeps_the_checked_contract() {
        conformance_checked(|| Box::new(FastPlace::new().expect("a fast database"))).await;
    }

    #[tokio::test]
    async fn the_memory_database_keeps_the_contract() {
        conformance(|| Box::new(MemoryPlace::new())).await;
    }

    #[tokio::test]
    async fn the_fast_database_keeps_the_contract() {
        conformance(|| Box::new(FastPlace::new().expect("a fast database"))).await;
    }
}
