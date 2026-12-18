//! The staged upgrade: an upgrade of a database file made on a copy, which
//! then takes the original's place.
//!
//! The steps, for a database `<db>`:
//!
//! 1. Take the guard exclusive ([`crate::guard`]), and clear away an upgrade
//!    left unfinished.
//! 2. Make the main file the whole database. If a log beside it holds
//!    anything, SQLite opens the original, as any program would: it undoes
//!    an unfinished transaction, writes the log into the main file and
//!    removes the log. Then take SQLite's own locks on the main file
//!    ([`crate::locks`]), refusing if another program has it open, and look
//!    again for a log, since a program may have come and gone before the
//!    locks were taken.
//! 3. Copy the main file, byte for byte, into `<db>.staging/`. Only its
//!    owner can use the copy until step 5.
//! 4. Upgrade the copy, in rollback journal (DELETE) mode.
//! 5. Give the copy the original's access ([`access`]), now that nothing
//!    writes to it again: a write can take some of it away. Then sync the
//!    copy and take SQLite's locks on it. They follow the file
//!    when it is renamed, so they keep other programs out of the new
//!    database until the end.
//! 6. Rename the copy over the original and sync the folder. The rename is
//!    the moment the upgrade is made.
//! 7. Remove the folder.
//!
//! SQLite applies whatever log sits beside a main file. Step 2 is what
//! makes that safe here: no log of the old file can end up beside the new
//! one, and none has to be kept or put back. So after an abrupt exit the
//! file in place is a whole database, the old one or the new, to this crate
//! and to any other program, and all that is left to do is to remove the
//! folder ([`recover`]). A log found beside the database later was made
//! later, by a program that used it, and is SQLite's to deal with.
//!
//! While the locks on the main file or the copy are held, nothing here opens
//! it again, because closing any descriptor for a file ends the process's
//! locks on it.

mod access;
#[cfg(test)]
mod tests;

pub use access::AccessError;

use crate::guard::{Guard, Locking, real_path, unsupported};
use crate::locks;
use kkt_db::DbError;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The copy's name in the staging folder.
const COPY: &str = "main.db";
/// The files SQLite keeps beside a main file, by suffix.
const SIDECARS: [&str; 3] = [WAL, JOURNAL, SHM];
const WAL: &str = "-wal";
const JOURNAL: &str = "-journal";
const SHM: &str = "-shm";

/// How many times an upgrade has SQLite write a log into the main file, when
/// another program keeps leaving a new one.
const SETTLE_TRIES: u32 = 5;

/// A step of a staged upgrade that failed before the upgraded copy took the
/// original's place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpgradeStep {
    Copy,
    Upgrade,
    Sync,
    Publish,
}

impl std::fmt::Display for UpgradeStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            UpgradeStep::Copy => "copying the database",
            UpgradeStep::Upgrade => "upgrading the copy",
            UpgradeStep::Sync => "saving the upgraded copy to disk",
            UpgradeStep::Publish => "putting the upgraded copy in place",
        })
    }
}

/// Why a step failed.
#[derive(Debug, thiserror::Error)]
pub enum StepError {
    #[error("could not {action} {}: {source}", path.display())]
    File {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// The upgrade itself, or SQLite on the copy.
    #[error("{0}")]
    Database(#[from] DbError),
    /// The copy is still in use after the upgrade closed it.
    #[error("{} is still in use", .0.display())]
    CopyInUse(PathBuf),
    /// Each time a log was written into the main file, another was there.
    #[error("another program keeps writing {}", .0.display())]
    LogKeepsComing(PathBuf),
    /// What was just made for the copy might be open to others.
    #[error("could not keep others out of {}: {source}", path.display())]
    NotPrivate {
        path: PathBuf,
        #[source]
        source: AccessError,
    },
    /// The copy would be open to others than the database at `path` is.
    #[error(
        "could not give the new file the same access as {}: {source}; look at that file's owner, permissions and access list (getfacl, or ls -le on macOS), and remove what cannot be copied, then upgrade again",
        path.display()
    )]
    Access {
        path: PathBuf,
        #[source]
        source: AccessError,
    },
}

/// An extended attribute of the database, such as a label, that the
/// upgraded file does not have. None of them is an access list: without
/// that, nothing is upgraded.
#[derive(Debug, thiserror::Error)]
pub enum AttributeNotKept {
    #[error(
        "the upgraded database does not have the old file's extended attribute {name}: {source}"
    )]
    One {
        name: String,
        #[source]
        source: io::Error,
    },
    #[error(
        "the upgraded database may lack extended attributes the old file had, which could not be listed: {0}"
    )]
    Unlisted(#[source] io::Error),
}

impl StepError {
    pub(crate) fn file(action: &'static str, path: &Path, source: io::Error) -> StepError {
        StepError::File {
            action,
            path: path.to_path_buf(),
            source,
        }
    }
}

/// Why a staged upgrade did not succeed. Each message says whether the
/// database was changed.
#[derive(Debug, thiserror::Error)]
pub enum UpgradeError {
    /// Another process holds the guard.
    #[error(
        "another kkt process has the database open; stop it first; the database was not changed"
    )]
    GuardHeld,
    /// Another process holds SQLite's locks on this file.
    #[error(
        "another program has the database open (it holds a lock on {}); stop it first; the database was not changed",
        .0.display()
    )]
    InUse(PathBuf),
    /// The guard cannot be held: its file system has no such locks.
    #[error(
        "the upgrade needs file locks (flock), and the disk that holds {} does not support them; move the database to a local disk first; the database was not changed",
        .0.display()
    )]
    NoFileLocks(PathBuf),
    /// Nothing was tried.
    #[error("the upgrade could not start: {0}; the database was not changed")]
    NotStarted(#[source] StepError),
    /// An earlier upgrade was interrupted, and its folder could not be
    /// removed.
    #[error(
        "an earlier upgrade was interrupted, and finishing it failed: {0}; the next start tries again"
    )]
    Unfinished(#[source] StepError),
    /// The original holds what it held.
    #[error("the upgrade failed while {step}: {source}; the database was not changed")]
    NotChanged {
        step: UpgradeStep,
        #[source]
        source: StepError,
    },
    /// The original holds what it held, but the folder with the unfinished
    /// copy is still there; the next open removes it.
    #[error(
        "the upgrade failed while {step}: {source}; the database was not changed, but removing the unfinished copy failed too: {left}; the next start removes it"
    )]
    NotCleared {
        step: UpgradeStep,
        #[source]
        source: StepError,
        left: StepError,
    },
    /// The upgrade was made; what failed came after it.
    #[error(
        "the database was upgraded, but finishing the upgrade failed: {0}; the next start finishes it"
    )]
    Upgraded(#[source] StepError),
}

impl UpgradeError {
    /// Whether the database is known to hold what it held before.
    pub fn unchanged(&self) -> bool {
        match self {
            UpgradeError::GuardHeld
            | UpgradeError::InUse(_)
            | UpgradeError::NoFileLocks(_)
            | UpgradeError::NotStarted(_)
            | UpgradeError::NotChanged { .. }
            | UpgradeError::NotCleared { .. } => true,
            UpgradeError::Unfinished(_) | UpgradeError::Upgraded(_) => false,
        }
    }
}

/// A moment in an upgrade at which a test can fail it, stop it or kill it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Point {
    /// There is a log, and nothing is locked.
    LogFound,
    /// SQLite has the original open and has written its log into it.
    Settling,
    /// SQLite has closed the original; nothing is locked yet.
    Settled,
    Copied,
    Upgraded,
    Synced,
    /// The copy has the original's name; the folder is not synced.
    Renamed,
    Published,
}

/// Called at each [`Point`]; an error fails the work there.
type At<'a> = &'a mut dyn FnMut(Point) -> Result<(), StepError>;

/// `db`'s path with `suffix` on its name.
pub(crate) fn beside(db: &Path, suffix: &str) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

pub(crate) fn staging_path(db: &Path) -> PathBuf {
    beside(db, ".staging")
}

/// Whether an upgrade of `db` is running or was left unfinished.
pub(crate) fn unfinished(db: &Path) -> Result<bool, StepError> {
    exists(&staging_path(db))
}

fn exists(path: &Path) -> Result<bool, StepError> {
    path.try_exists()
        .map_err(|e| StepError::file("look for", path, e))
}

/// Makes a folder's renames and removals last. Other systems have no such
/// call, and no staged upgrade.
fn sync_folder(folder: &Path) -> Result<(), StepError> {
    if cfg!(unix) {
        File::open(folder)
            .and_then(|f| f.sync_all())
            .map_err(|e| StepError::file("sync", folder, e))?;
    }
    Ok(())
}

/// The folder `db` is in; `db` is a [`real_path`], so it has one.
fn folder(db: &Path) -> &Path {
    db.parent().unwrap_or(Path::new("."))
}

/// What `done` gave, or `None` if the file was not there.
fn if_present<T>(done: io::Result<T>) -> io::Result<Option<T>> {
    match done {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn remove(path: &Path) -> Result<(), StepError> {
    if_present(std::fs::remove_file(path))
        .map(drop)
        .map_err(|e| StepError::file("remove", path, e))
}

fn remove_staging(db: &Path) -> Result<(), StepError> {
    let staging = staging_path(db);
    // Missing when making it was what failed.
    if_present(std::fs::remove_dir_all(&staging))
        .map_err(|e| StepError::file("remove", &staging, e))?;
    sync_folder(folder(db))
}

/// Clears away an upgrade of `db` that was left unfinished, if there is one.
/// The caller holds the guard exclusive.
pub(crate) fn recover(db: &Path) -> Result<(), StepError> {
    if unfinished(db)? {
        remove_staging(db)?;
    }
    Ok(())
}

/// Makes the main file the whole database, with no file beside it, and
/// returns it open and locked against every other program that takes
/// SQLite's locks.
fn settle(db: &Path, at: At) -> Result<File, UpgradeError> {
    let not_started = UpgradeError::NotStarted;
    for _ in 0..SETTLE_TRIES {
        let main = lock_original(db)?;
        if !holds_log(db).map_err(not_started)? {
            for suffix in SIDECARS {
                remove(&beside(db, suffix)).map_err(not_started)?;
            }
            sync_folder(folder(db)).map_err(not_started)?;
            return Ok(main);
        }
        // SQLite's own locks, on the same file in the same process, would
        // end with these.
        drop(main);
        at(Point::LogFound).map_err(not_started)?;
        write_log_into_main(db, at).map_err(not_started)?;
        at(Point::Settled).map_err(not_started)?;
    }
    Err(not_started(StepError::LogKeepsComing(db.to_path_buf())))
}

fn lock_original(db: &Path) -> Result<File, UpgradeError> {
    let open = |path: &Path| OpenOptions::new().read(true).write(true).open(path);
    let failed = |path: &Path, e| UpgradeError::NotStarted(StepError::file("lock", path, e));
    let main = open(db).map_err(|e| failed(db, e))?;
    if !locks::lock_main(&main).map_err(|e| failed(db, e))? {
        return Err(UpgradeError::InUse(db.to_path_buf()));
    }
    // A second way to see a program that has the database open. While the
    // main file is locked, no other can open it, so this lock need not last.
    let path = beside(db, SHM);
    if let Some(shm) = if_present(open(&path)).map_err(|e| failed(&path, e))?
        && !locks::lock_shm(&shm).map_err(|e| failed(&path, e))?
    {
        return Err(UpgradeError::InUse(path));
    }
    Ok(main)
}

/// Whether a file beside `db` holds what its main file does not.
fn holds_log(db: &Path) -> Result<bool, StepError> {
    let mut first = [0];
    for suffix in [WAL, JOURNAL] {
        let path = beside(db, suffix);
        let read = if_present(File::open(&path).and_then(|mut f| f.read(&mut first)))
            .map_err(|e| StepError::file("read", &path, e))?;
        // SQLite empties a log it is done with, or blanks a journal's start.
        if read == Some(1) && (suffix == WAL || first != [0]) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Has SQLite open the original as any program would, which undoes a
/// transaction left unfinished, write the whole log into the main file, and
/// close it, which removes the log. If another program has come, the log
/// stays, and the caller finds that program or that log.
fn write_log_into_main(db: &Path, at: At) -> Result<(), StepError> {
    let settled: Result<Connection, rusqlite::Error> = (|| {
        let conn = Connection::open_with_flags(
            db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(Duration::ZERO)?;
        // SQLite looks at the files beside the database at its first read.
        conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))?;
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(conn)
    })();
    match settled {
        Ok(conn) => {
            at(Point::Settling)?;
            conn.close().map_err(|(_, e)| sqlite_failed(e))
        }
        Err(e) if e.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) => Ok(()),
        Err(e) => Err(sqlite_failed(e)),
    }
}

fn sqlite_failed(e: rusqlite::Error) -> StepError {
    StepError::Database(DbError::Backend(e.to_string()))
}

/// A database that only the holder may open through this crate, with no
/// unfinished upgrade beside it.
pub(crate) struct Locked {
    db: PathBuf,
    _guard: Guard,
}

/// Step 1.
pub(crate) fn lock(path: &Path, locking: Locking) -> Result<Locked, UpgradeError> {
    let db = real_path(path).map_err(UpgradeError::NotStarted)?;
    let guard = Guard::exclusive(&db, locking).map_err(|e| match e {
        StepError::File { source, .. } if unsupported(&source) => {
            UpgradeError::NoFileLocks(db.clone())
        }
        e => UpgradeError::NotStarted(e),
    })?;
    let Some(guard) = guard else {
        return Err(UpgradeError::GuardHeld);
    };
    recover(&db).map_err(UpgradeError::Unfinished)?;
    Ok(Locked { db, _guard: guard })
}

/// Steps 2 to 7: upgrades the database with `work`, which is given the path
/// of a copy and must have closed it when it returns. On an error, what the
/// error says of the original holds. Returns the attributes of the original
/// the new file does not have.
pub(crate) fn upgrade(
    locked: &Locked,
    work: impl FnOnce(&Path) -> Result<(), DbError>,
) -> Result<Vec<AttributeNotKept>, UpgradeError> {
    upgrade_at(locked, work, &mut |_| Ok(()))
}

/// `locked` is the caller's, so it goes last, after SQLite's locks.
fn upgrade_at(
    locked: &Locked,
    work: impl FnOnce(&Path) -> Result<(), DbError>,
    at: At,
) -> Result<Vec<AttributeNotKept>, UpgradeError> {
    let db = &locked.db;
    let original = settle(db, at)?;

    let published = stage(db, &original, work, at).and_then(|copy| {
        std::fs::rename(staging_path(db).join(COPY), db)
            .map_err(|e| (UpgradeStep::Publish, StepError::file("replace", db, e)))?;
        Ok(copy)
    });
    // Its locks hold until the upgrade has finished.
    let (_new, not_kept) = match published {
        Ok(published) => published,
        Err((step, source)) => {
            return Err(match recover(db) {
                Ok(()) => UpgradeError::NotChanged { step, source },
                Err(left) => UpgradeError::NotCleared { step, source, left },
            });
        }
    };
    at(Point::Renamed)
        .and_then(|()| sync_folder(folder(db)))
        .and_then(|()| at(Point::Published))
        .and_then(|()| remove_staging(db))
        .map(|()| not_kept)
        .map_err(UpgradeError::Upgraded)
}

/// Steps 3 to 5. Returns the upgraded copy, open and locked, and the
/// attributes it does not have.
fn stage(
    db: &Path,
    original: &File,
    work: impl FnOnce(&Path) -> Result<(), DbError>,
    at: At,
) -> Result<(File, Vec<AttributeNotKept>), (UpgradeStep, StepError)> {
    let copy = staging_path(db).join(COPY);
    let during = |step| move |e| (step, e);

    copy_original(db, original, &copy)
        .and_then(|()| at(Point::Copied))
        .map_err(during(UpgradeStep::Copy))?;

    // `work` may have opened the copy as any database is opened, in WAL
    // mode, so it is switched back after.
    use_rollback_journal(&copy)
        .and_then(|()| Ok(work(&copy)?))
        .and_then(|()| use_rollback_journal(&copy))
        .and_then(|()| at(Point::Upgraded))
        .map_err(during(UpgradeStep::Upgrade))?;

    finish(db, original, &copy)
        .and_then(|finished| at(Point::Synced).map(|()| finished))
        .map_err(during(UpgradeStep::Sync))
}

/// Copies the original into a new staging folder. Only its owner can enter
/// the folder or use the copy.
fn copy_original(db: &Path, original: &File, copy: &Path) -> Result<(), StepError> {
    let staging = staging_path(db);
    let mut folder = std::fs::DirBuilder::new();
    let mut file = OpenOptions::new();
    file.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        folder.mode(0o700);
        file.mode(0o600);
    }
    folder
        .create(&staging)
        .map_err(|e| StepError::file("make", &staging, e))?;
    #[cfg(unix)]
    File::open(&staging)
        .map_err(|e| StepError::file("open", &staging, e))
        .and_then(|folder| only_the_owner(&folder, &staging))?;
    let mut to = file
        .open(copy)
        .map_err(|e| StepError::file("make", copy, e))?;
    only_the_owner(&to, copy)?;
    let mut from = original;
    from.seek(SeekFrom::Start(0))
        .and_then(|_| io::copy(&mut from, &mut to))
        .map_err(|e| StepError::file("copy", db, e))?;
    Ok(())
}

fn only_the_owner(file: &File, path: &Path) -> Result<(), StepError> {
    access::only_the_owner(file).map_err(|source| StepError::NotPrivate {
        path: path.to_path_buf(),
        source,
    })
}

fn use_rollback_journal(copy: &Path) -> Result<(), StepError> {
    let conn = Connection::open(copy).map_err(sqlite_failed)?;
    let mode: String = conn
        .pragma_update_and_check(None, "journal_mode", "DELETE", |r| r.get(0))
        .map_err(sqlite_failed)?;
    if mode != "delete" {
        return Err(StepError::CopyInUse(copy.to_path_buf()));
    }
    Ok(())
}

/// Step 5. Nothing in this process opens the copy again until the file
/// returned is closed. Also returns the attributes it could not give it.
fn finish(
    db: &Path,
    original: &File,
    copy: &Path,
) -> Result<(File, Vec<AttributeNotKept>), StepError> {
    let failed = |e| StepError::file("sync", copy, e);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(copy)
        .map_err(failed)?;
    let not_kept = access::keep(original, &file).map_err(|source| StepError::Access {
        path: db.to_path_buf(),
        source,
    })?;
    file.sync_all().map_err(failed)?;
    if !locks::lock_main(&file).map_err(|e| StepError::file("lock", copy, e))? {
        return Err(StepError::CopyInUse(copy.to_path_buf()));
    }
    for suffix in SIDECARS {
        let left = beside(copy, suffix);
        if exists(&left)? {
            return Err(StepError::CopyInUse(left));
        }
    }
    Ok((file, not_kept))
}
