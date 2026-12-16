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
    /// missing folder has none.
    fn marked_partial(&self, folder: &Path, database: &Path) -> Result<Vec<PathBuf>, BackupError>;
    /// The finished backups in `folder` marked for `database`, in name
    /// order, found as the partial ones are.
    fn marked(&self, folder: &Path, database: &Path) -> Result<Vec<PathBuf>, BackupError>;
    /// Whether two finished backups hold the same database, byte for byte.
    fn same_database(&self, one: &Path, other: &Path) -> Result<bool, BackupError>;
    /// Takes the mark off a finished backup, which is then like any other.
    /// A mark already gone is fine: two starts may both take it off.
    fn unmark(&self, backup: &Path) -> Result<(), BackupError>;
    /// Removes a marked backup, finished or partial. If this is cut short,
    /// what is left is a partial backup that is still marked.
    fn remove_marked(&self, backup: &Path) -> Result<(), BackupError>;

    /// Before a start makes its own backup: removes the partial ones marked for
    /// `database`, which are of no use, so that starts that are killed while
    /// they make one leave at most one.
    fn remove_partial(&self, folder: &Path, database: &Path) -> Result<Vec<PathBuf>, BackupError> {
        let partial = self.marked_partial(folder, database)?;
        for backup in &partial {
            self.remove_marked(backup)?;
        }
        Ok(partial)
    }

    /// Once a start has its own finished backup, `new`: removes each earlier one
    /// marked for `database` that holds exactly the same. One that differs may
    /// be the only copy of what it holds, as after the person restored an older
    /// backup, so it loses its mark and stays.
    fn settle_marked(
        &self,
        folder: &Path,
        database: &Path,
        new: &Path,
    ) -> Result<Settled, BackupError> {
        let mut settled = Settled::default();
        for earlier in self.marked(folder, database)? {
            if earlier == new {
                continue;
            }
            if self.same_database(&earlier, new)? {
                self.remove_marked(&earlier)?;
                settled.removed.push(earlier);
            } else {
                self.unmark(&earlier)?;
                settled.kept.push(earlier);
            }
        }
        Ok(settled)
    }

    /// Once the database is up to date: takes the mark off every backup marked
    /// for it, and returns them.
    fn unmark_all(&self, folder: &Path, database: &Path) -> Result<Vec<PathBuf>, BackupError> {
        let marked = self.marked(folder, database)?;
        for backup in &marked {
            self.unmark(backup)?;
        }
        Ok(marked)
    }
}

/// What became of the backups earlier starts left marked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settled {
    pub removed: Vec<PathBuf>,
    /// No longer marked, and kept.
    pub kept: Vec<PathBuf>,
}
