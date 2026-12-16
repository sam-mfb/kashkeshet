//! The backups made before an upgrade, while the upgrade is not known to
//! have succeeded. Each is marked with a file in its folder that names the
//! database, so that starts that keep failing or being killed do not fill
//! the disk, and no backup somebody may need is removed for it.
//!
//! The caller holds the lock that keeps every other upgrade of the same
//! database out, so nobody is writing or using what is marked for it. Two
//! databases in one folder share their backups' folder and not that lock:
//! what names another database, or has no mark, is never touched.

use crate::{BackupError, Backups};
use std::path::{Path, PathBuf};

/// What an upgrade does with the backups marked for its database. A
/// database is named by its canonical path.
pub trait UnfinishedBackups: Backups {
    /// The partial backups in `folder` marked for `database`, in name
    /// order: what a start killed while it made its backup left. Only a
    /// folder a backup's partial name is on counts, and not a symlink. A
    /// missing folder has none. One whose mark cannot be read is an error
    /// in its place, and does not hide the others.
    fn marked_partial(
        &self,
        folder: &Path,
        database: &Path,
    ) -> Result<Vec<Result<PathBuf, BackupError>>, BackupError>;
    /// The finished backups in `folder` marked for `database`, in name
    /// order, found as the partial ones are.
    fn marked(
        &self,
        folder: &Path,
        database: &Path,
    ) -> Result<Vec<Result<PathBuf, BackupError>>, BackupError>;
    /// Whether two finished backups hold the same database, byte for byte.
    fn same_database(&self, one: &Path, other: &Path) -> Result<bool, BackupError>;
    /// Takes the mark off a finished backup, which is then like any other.
    /// A mark already gone is fine: two starts may both take it off.
    fn unmark(&self, backup: &Path) -> Result<(), BackupError>;
    /// Removes a marked backup, finished or partial. If this is cut short,
    /// what is left is a partial backup that is still marked.
    fn remove_marked(&self, backup: &Path) -> Result<(), BackupError>;

    /// Before a start makes its own backup: removes the partial ones marked
    /// for `database`, which are of no use, so that starts that are killed
    /// while they make one leave at most one. One that cannot be removed
    /// does not keep the others.
    fn remove_partial(&self, folder: &Path, database: &Path) -> Result<Tidied, BackupError> {
        Ok(Tidied::each(
            self.marked_partial(folder, database)?,
            |backup| self.remove_marked(backup).map(|()| true),
        ))
    }

    /// Once a start has its own finished backup, `new`: removes each earlier
    /// one marked for `database` that holds exactly the same. One that
    /// differs may be the only copy of what it holds, as after the person
    /// restored an older backup, so it stays, still marked, which keeps it
    /// from being pruned.
    fn remove_same(
        &self,
        folder: &Path,
        database: &Path,
        new: &Path,
    ) -> Result<Tidied, BackupError> {
        Ok(Tidied::each(self.marked(folder, database)?, |earlier| {
            if earlier == new || !self.same_database(earlier, new)? {
                return Ok(false);
            }
            self.remove_marked(earlier).map(|()| true)
        }))
    }

    /// Once the database is up to date and old backups are pruned: takes
    /// the mark off every backup marked for it.
    fn unmark_all(&self, folder: &Path, database: &Path) -> Result<Tidied, BackupError> {
        Ok(Tidied::each(self.marked(folder, database)?, |backup| {
            self.unmark(backup).map(|()| true)
        }))
    }
}

/// What was done to a folder's marked backups, and what could not be.
#[derive(Debug, Default)]
pub struct Tidied {
    /// The backups removed, or unmarked, as was asked.
    pub done: Vec<PathBuf>,
    pub failed: Vec<BackupError>,
}

impl Tidied {
    /// Does `one` to each of `marked`, going on past a failure. `one` says
    /// whether it changed the backup.
    fn each(
        marked: Vec<Result<PathBuf, BackupError>>,
        one: impl Fn(&Path) -> Result<bool, BackupError>,
    ) -> Tidied {
        let mut tidied = Tidied::default();
        for backup in marked {
            match backup.and_then(|backup| one(&backup).map(|done| (backup, done))) {
                Ok((backup, true)) => tidied.done.push(backup),
                Ok((_, false)) => {}
                Err(e) => tidied.failed.push(e),
            }
        }
        tidied
    }
}
