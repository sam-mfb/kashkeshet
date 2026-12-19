//! The staged upgrade: an upgrade of a database file made on a copy, which
//! then takes the original's place.
//!
//! The steps, for a database `<db>`:
//!
//! 1. Take the guard exclusive ([`crate::guard`]), and clear away an upgrade
//!    left unfinished. Then refuse, before anything is made, a database
//!    that the upgraded copy could not take the place of ([`check`]).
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
//! Every file in the folder, and the folder, is this process's own. Before
//! each is removed it is given a list that lets its owner delete it, so
//! that neither a list copied from the original nor the database folder's
//! own list can keep the folder there.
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
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// The copy's name in the staging folder.
const COPY: &str = "main.db";
/// What [`check`] makes beside the database: a file given its access list,
/// and another renamed over it.
const CHECK: &str = ".replace-check";
const CHECK_OVER: &str = ".replace-check-new";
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
    /// Making sure the upgraded copy could take the original's place.
    Check,
    Copy,
    Upgrade,
    Sync,
    Publish,
}

impl std::fmt::Display for UpgradeStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            UpgradeStep::Check => "checking that the upgraded file could replace the database",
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
    /// The database, or its folder, is marked so that nobody may replace
    /// it.
    #[error(
        "{} is marked immutable or append-only, so no upgraded file can take its place; clear the flag (chflags on macOS, chattr on Linux), upgrade, then set it again",
        .0.display()
    )]
    Fixed(PathBuf),
    /// The database's access list, or its folder's, does not let this
    /// process replace it.
    #[error(
        "the access list (ACL) of {} or of its folder does not let kkt replace the file, which an upgrade must do: {source}; look at both with ls -led, remove the entry that denies it with chmod -a, upgrade, then add the entry again",
        path.display()
    )]
    NotReplaceable {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// A file or folder this process made cannot be removed, and each open
    /// stops until it is.
    #[error(transparent)]
    Stuck(Box<Stuck>),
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

/// What could not be removed, and what may stop it.
#[derive(Debug, thiserror::Error)]
#[error(
    "could not remove {}, which an upgrade made: {source}; {}; with kkt stopped, remove the entry that denies deleting it (chmod -a), or remove {} by hand",
    path.display(), folder_rules(folder, rules.as_deref()), path.display()
)]
pub struct Stuck {
    pub path: PathBuf,
    pub folder: PathBuf,
    /// The folder's access list, if it has one.
    pub rules: Option<String>,
    #[source]
    pub source: io::Error,
}

fn folder_rules(folder: &Path, rules: Option<&str>) -> String {
    match rules {
        Some(rules) => format!("the access list (ACL) of {} is: {rules}", folder.display()),
        None => format!(
            "look at the permissions and access list (ACL) of {} (ls -led)",
            folder.display()
        ),
    }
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
        "an earlier upgrade was interrupted, and finishing it failed: {0}; each start tries this first, and stops until it succeeds"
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
        "the upgrade failed while {step}: {source}; the database was not changed, but removing what it made failed too: {left}; each start tries this first, and stops until it succeeds"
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
    /// As [`UpgradeError::Upgraded`], and the new file lacks extended
    /// attributes the old one had ([`UpgradeError::not_kept`]).
    #[error(
        "the database was upgraded, but finishing the upgrade failed: {source}; the next start finishes it"
    )]
    UpgradedWithout {
        #[source]
        source: StepError,
        not_kept: Vec<AttributeNotKept>,
    },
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
            UpgradeError::Unfinished(_)
            | UpgradeError::Upgraded(_)
            | UpgradeError::UpgradedWithout { .. } => false,
        }
    }

    /// The extended attributes of the old file that the new one, in place,
    /// does not have, for the caller to report as it would after a success.
    pub fn not_kept(&self) -> &[AttributeNotKept] {
        match self {
            UpgradeError::UpgradedWithout { not_kept, .. } => not_kept,
            _ => &[],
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
    let Some(entries) = if_present(std::fs::read_dir(&staging))
        .map_err(|e| StepError::file("read", &staging, e))?
    else {
        return Ok(());
    };
    for entry in entries {
        let path = entry
            .map_err(|e| StepError::file("read", &staging, e))?
            .path();
        remove_own(&path, &staging, remove_file)?;
    }
    remove_own(&staging, folder(db), remove_dir)?;
    sync_folder(folder(db))
}

/// Removes `path`, a file or folder this process made in `folder`, with
/// `remove`, once nothing on it can stop that. Missing is fine.
fn remove_own(
    path: &Path,
    folder: &Path,
    remove: fn(&Path) -> io::Result<()>,
) -> Result<(), StepError> {
    // The removal says why, if this failing stops it.
    let allowed = access::let_owner_remove(path);
    if_present(remove(path)).map(drop).map_err(|source| {
        let source = match allowed {
            Err(e) if source.kind() == ErrorKind::PermissionDenied => e,
            _ => source,
        };
        StepError::Stuck(Box::new(Stuck {
            path: path.to_path_buf(),
            folder: folder.to_path_buf(),
            rules: access::list_text(folder),
            source,
        }))
    })
}

fn remove_file(path: &Path) -> io::Result<()> {
    std::fs::remove_file(path)
}

fn remove_dir(path: &Path) -> io::Result<()> {
    std::fs::remove_dir(path)
}

/// Removes what [`check`] makes beside `db`.
fn remove_checks(db: &Path) -> Result<(), StepError> {
    for suffix in [CHECK_OVER, CHECK] {
        remove_own(&beside(db, suffix), folder(db), remove_file)?;
    }
    Ok(())
}

/// Refuses, before anything is made, an upgrade whose new file could not
/// take the place of the database `locked` holds: one marked so that
/// nobody may replace it or change its folder, or one whose access list,
/// or its folder's, denies it. A file with the database's list is made
/// beside it, and another renamed over it, as the upgrade adds its copy to
/// the folder in the database's place; then both go. Once it has
/// passed, the upgrade does not check again. Nothing in this process may
/// hold SQLite's locks on the database, since it is opened and closed.
pub(crate) fn check(locked: &Locked) -> Result<(), UpgradeError> {
    check_replaceable(&locked.db)?;
    locked.checked.store(true, Ordering::Relaxed);
    Ok(())
}

fn check_replaceable(db: &Path) -> Result<(), UpgradeError> {
    let refused = |source| UpgradeError::NotChanged {
        step: UpgradeStep::Check,
        source,
    };
    for path in [db, folder(db)] {
        let fixed =
            access::fixed(path).map_err(|e| refused(StepError::file("look at", path, e)))?;
        if fixed {
            return Err(refused(StepError::Fixed(path.to_path_buf())));
        }
    }
    let original = File::open(db).map_err(|e| refused(StepError::file("open", db, e)))?;
    let tried = try_replacing(db, &original);
    let cleared = remove_checks(db);
    match (tried, cleared) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(source), Ok(())) | (Ok(()), Err(source)) => Err(refused(source)),
        (Err(source), Err(left)) => Err(UpgradeError::NotCleared {
            step: UpgradeStep::Check,
            source,
            left,
        }),
    }
}

fn try_replacing(db: &Path, original: &File) -> Result<(), StepError> {
    let (target, over) = (beside(db, CHECK), beside(db, CHECK_OVER));
    let listed = new_private_file(&target)?;
    if access::has_list(original).map_err(|source| StepError::Access {
        path: db.to_path_buf(),
        source,
    })? {
        access::give_list(original, &listed).map_err(|source| StepError::Access {
            path: db.to_path_buf(),
            source,
        })?;
    }
    drop(listed);
    drop(new_private_file(&over)?);
    std::fs::rename(&over, &target).map_err(|source| match source.kind() {
        ErrorKind::PermissionDenied => StepError::NotReplaceable {
            path: db.to_path_buf(),
            source,
        },
        _ => StepError::file("rename", &over, source),
    })
}

/// Clears away an upgrade of `db` that was left unfinished, if there is one.
/// The caller holds the guard exclusive.
pub(crate) fn recover(db: &Path) -> Result<(), StepError> {
    remove_checks(db)?;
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
    /// Whether [`check`] has passed.
    checked: AtomicBool,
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
    Ok(Locked {
        db,
        checked: AtomicBool::new(false),
        _guard: guard,
    })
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
    if !locked.checked.load(Ordering::Relaxed) {
        check(locked)?;
    }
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
    let finished = at(Point::Renamed)
        .and_then(|()| sync_folder(folder(db)))
        .and_then(|()| at(Point::Published))
        .and_then(|()| remove_staging(db));
    after_publishing(finished, not_kept)
}

/// The upgrade's answer once the copy has taken the original's place: what
/// the new file lacks is said whether or not the rest succeeded.
fn after_publishing(
    finished: Result<(), StepError>,
    not_kept: Vec<AttributeNotKept>,
) -> Result<Vec<AttributeNotKept>, UpgradeError> {
    match finished {
        Ok(()) => Ok(not_kept),
        Err(source) if not_kept.is_empty() => Err(UpgradeError::Upgraded(source)),
        Err(source) => Err(UpgradeError::UpgradedWithout { source, not_kept }),
    }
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

/// Copies the original into a new staging folder.
fn copy_original(db: &Path, original: &File, copy: &Path) -> Result<(), StepError> {
    make_staging(db)?;
    let mut to = new_private_file(copy)?;
    let mut from = original;
    from.seek(SeekFrom::Start(0))
        .and_then(|_| io::copy(&mut from, &mut to))
        .map_err(|e| StepError::file("copy", db, e))?;
    Ok(())
}

/// Makes the staging folder, which only its owner can enter.
fn make_staging(db: &Path) -> Result<PathBuf, StepError> {
    let staging = staging_path(db);
    let mut folder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut folder, 0o700);
    folder
        .create(&staging)
        .map_err(|e| StepError::file("make", &staging, e))?;
    #[cfg(unix)]
    File::open(&staging)
        .map_err(|e| StepError::file("open", &staging, e))
        .and_then(|folder| only_the_owner(&folder, &staging))?;
    Ok(staging)
}

/// Makes a file in the staging folder, which only its owner can use.
fn new_private_file(path: &Path) -> Result<File, StepError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options
        .open(path)
        .map_err(|e| StepError::file("make", path, e))?;
    only_the_owner(&file, path)?;
    Ok(file)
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
