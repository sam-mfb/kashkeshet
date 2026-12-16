//! The stand-ins' partitioned index and its integrity checks.

use crate::DbError;
use crate::search::{Terms, Words};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, Default)]
pub(super) struct PartitionIndex {
    partitions: HashMap<String, BTreeMap<i64, Option<Words>>>,
    #[cfg(test)]
    visited: Arc<std::sync::atomic::AtomicUsize>,
}

impl PartitionIndex {
    pub(super) fn put(&mut self, partition: &str, row: i64, words: Option<Words>) {
        self.partitions
            .entry(partition.into())
            .or_default()
            .insert(row, words);
    }

    pub(super) fn remove(&mut self, partition: &str, row: i64) {
        if let Some(rows) = self.partitions.get_mut(partition) {
            rows.remove(&row);
        }
    }

    pub(super) fn matching<'a>(
        &'a self,
        partition: &str,
        terms: &'a Terms,
    ) -> impl Iterator<Item = i64> + 'a {
        self.partitions
            .get(partition)
            .into_iter()
            .flat_map(|rows| rows.iter())
            .filter_map(move |(&row, words)| {
                #[cfg(test)]
                self.visited
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                words
                    .as_ref()
                    .filter(|words| words.matches(terms))
                    .map(|_| row)
            })
    }

    pub(super) fn verify<'a>(
        &self,
        table: &str,
        rows: impl IntoIterator<Item = (&'a str, i64)>,
    ) -> Result<(), DbError> {
        let mut total = 0;
        for (partition, row) in rows {
            total += 1;
            if !self
                .partitions
                .get(partition)
                .is_some_and(|entries| entries.contains_key(&row))
            {
                return Err(inconsistent(table));
            }
        }
        if self.partitions.values().map(BTreeMap::len).sum::<usize>() != total {
            return Err(inconsistent(table));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn postings_visited(&self) -> usize {
        self.visited.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn corrupt(&mut self, corruption: IndexCorruption) -> Result<(), DbError> {
        let Some((partition, row, words)) = self.partitions.iter().find_map(|(partition, rows)| {
            rows.first_key_value()
                .map(|(&row, words)| (partition.clone(), row, words.clone()))
        }) else {
            return Err(DbError::Backend(
                "no partitioned index row to corrupt".into(),
            ));
        };
        match corruption {
            IndexCorruption::MissingRow => self.remove(&partition, row),
            IndexCorruption::WrongPartition => {
                self.put(&format!("{partition}\0"), row, words);
            }
        }
        Ok(())
    }
}

fn inconsistent(table: &str) -> DbError {
    DbError::Backend(format!(
        "the partitioned index of {table} disagrees with its rows"
    ))
}

/// The damage a test arranges before a backend verifies a new index.
#[derive(Clone, Copy, Debug)]
pub enum IndexCorruption {
    MissingRow,
    WrongPartition,
}

#[derive(Clone, Default)]
pub(super) struct IndexFaults(Arc<Mutex<Option<(&'static str, IndexCorruption)>>>);

impl IndexFaults {
    pub(super) fn schedule(&self, table: &'static str, corruption: IndexCorruption) {
        if let Ok(mut cue) = self.0.lock() {
            *cue = Some((table, corruption));
        }
    }

    pub(super) fn apply(&self, table: &str, index: &mut PartitionIndex) -> Result<(), DbError> {
        let mut cue = self
            .0
            .lock()
            .map_err(|_| DbError::Backend("the index fault cue was lost".into()))?;
        if let Some((target, corruption)) = *cue
            && target == table
        {
            *cue = None;
            index.corrupt(corruption)?;
        }
        Ok(())
    }
}
