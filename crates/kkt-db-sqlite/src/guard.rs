//! The guard: an operating-system lock (`flock`) on a file beside the
//! database, `<database>.guard`. Every open that may write the database
//! makes it if it is missing; every open holds it shared until the database
//! is closed, and a staged upgrade holds it
//! exclusive, so neither starts while the other runs. It is a file of its
//! own because an upgrade replaces the database file. It is never removed:
//! a process that opened it before the removal and one that made it again
//! would hold different locks.
//!
//! An open that finds an unfinished upgrade finishes it first, under the
//! exclusive guard, before SQLite sees the database.

use crate::staged::{self, StepError, beside};
use kkt_db::DbError;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How many times a process tries for the guard, and how long it waits
/// between tries: about a second in all. A `flock` belongs to the open
/// file, and a process that forks to start a child shares its open files
/// with the child until the child's `exec` closes them, so a guard just
/// released can stay held for a moment.
const TRIES: u32 = 100;
const BETWEEN_TRIES: Duration = Duration::from_millis(10);

/// The guard, held until this value is dropped.
pub(crate) struct Guard {
    _file: File,
}

/// What an open does when there is no guard file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IfMissing {
    /// An open that may write the database makes it.
    Make,
    /// A read leaves nothing beside the database, so it goes on without a
    /// guard. Then an upgrade that starts during the read is not refused by
    /// the guard, only by SQLite's locks if the read takes them
    /// ([`crate::locks`]).
    GoOn,
}

/// Why an open could not have the guard.
#[derive(Debug, thiserror::Error)]
pub(crate) enum GuardError {
    #[error("another kkt process is upgrading this database; try again once it has finished")]
    Upgrading,
    #[error(
        "an earlier upgrade of this database was interrupted, and finishing it failed: {0}; the next open tries again"
    )]
    Unfinished(#[source] StepError),
    #[error(transparent)]
    Guard(StepError),
}

impl From<GuardError> for DbError {
    fn from(e: GuardError) -> DbError {
        DbError::Backend(e.to_string())
    }
}

pub(crate) fn guard_path(db: &Path) -> PathBuf {
    beside(db, ".guard")
}

/// The file SQLite opens for `db`, with symlinks followed, as SQLite
/// follows them: its `-wal`, and so its guard and staging folder, sit
/// beside that file. A database that is not there yet is named in its real
/// folder; if the folder is missing too, `db` is returned as it is, for
/// SQLite to refuse.
pub(crate) fn real_path(db: &Path) -> Result<PathBuf, StepError> {
    let failed = |source| StepError::file("find", db, source);
    match db.canonicalize() {
        Ok(real) => return Ok(real),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(failed(e)),
    }
    let folder = match db.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if let Ok(target) = std::fs::read_link(db) {
        return real_path(&folder.join(target));
    }
    match (folder.canonicalize(), db.file_name()) {
        (Ok(folder), Some(name)) => Ok(folder.join(name)),
        (Err(e), _) if e.kind() != ErrorKind::NotFound => Err(failed(e)),
        _ => Ok(db.to_path_buf()),
    }
}

/// The guard file, open; `None` when the open goes on without one.
fn shared_file(db: &Path, if_missing: IfMissing) -> io::Result<Option<File>> {
    let path = guard_path(db);
    let opened = match File::open(&path) {
        Err(e) if e.kind() == ErrorKind::NotFound && if_missing == IfMissing::Make => {
            exclusive_file(&path)
        }
        opened => opened,
    };
    match opened {
        Ok(file) => Ok(Some(file)),
        // Not to be made, or its folder is missing, which SQLite says when
        // it opens the database.
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn exclusive_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}

fn held(file: File, locked: Result<(), TryLockError>) -> io::Result<Option<Guard>> {
    match locked {
        Ok(()) => Ok(Some(Guard { _file: file })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "a short, bounded wait for another process's lock, inside a blocking open that has no Clock; SQLite's busy timeout waits the same way"
)]
fn pause() {
    std::thread::sleep(BETWEEN_TRIES);
}

impl Guard {
    /// The guard exclusive, or `None` if it is still held after the wait.
    /// `db` is a [`real_path`].
    pub(crate) fn exclusive(db: &Path) -> Result<Option<Guard>, StepError> {
        for _ in 0..TRIES {
            if let Some(guard) = Guard::try_exclusive(db)? {
                return Ok(Some(guard));
            }
            pause();
        }
        Ok(None)
    }

    fn try_exclusive(db: &Path) -> Result<Option<Guard>, StepError> {
        let path = guard_path(db);
        exclusive_file(&path)
            .and_then(|file| {
                let locked = file.try_lock();
                held(file, locked)
            })
            .map_err(|source| StepError::file("lock", &path, source))
    }

    /// The guard shared, for an open of the database at `path`, once no
    /// upgrade is running or left unfinished. `None` when the open goes on
    /// without one.
    pub(crate) fn for_open(
        path: &Path,
        if_missing: IfMissing,
    ) -> Result<Option<Guard>, GuardError> {
        let db = real_path(path).map_err(GuardError::Guard)?;
        let unfinished = || staged::unfinished(&db).map_err(GuardError::Guard);
        for _ in 0..TRIES {
            if unfinished()? {
                // Another open may finish it first and hold the guard
                // shared from then on, so each try looks again.
                if let Some(_guard) = Guard::try_exclusive(&db).map_err(GuardError::Guard)? {
                    staged::recover(&db).map_err(GuardError::Unfinished)?;
                    continue;
                }
            } else {
                let failed =
                    |source| GuardError::Guard(StepError::file("lock", &guard_path(&db), source));
                let Some(file) = shared_file(&db, if_missing).map_err(failed)? else {
                    return Ok(None);
                };
                let locked = file.try_lock_shared();
                // An upgrade may have started and been killed since the
                // look above. None can start while this guard is held.
                if let Some(guard) = held(file, locked).map_err(failed)?
                    && !unfinished()?
                {
                    return Ok(Some(guard));
                }
            }
            pause();
        }
        Err(GuardError::Upgrading)
    }
}
