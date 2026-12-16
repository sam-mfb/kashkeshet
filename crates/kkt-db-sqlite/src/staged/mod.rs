//! The staged upgrade: an upgrade of a database file made on a copy, which
//! then takes the original's place.
//!
//! The steps, for a database `<db>`:
//!
//! 1. Take the guard exclusive ([`crate::guard`]), finish any upgrade left
//!    unfinished, and take SQLite's own locks on the original
//!    ([`crate::locks`]), refusing if another program has it open.
//! 2. Copy the main file and its log, byte for byte, into `<db>.staging/`.
//!    SQLite never opens the original.
//! 3. Upgrade the copy, in rollback journal (DELETE) mode.
//! 4. Sync the copy and take SQLite's locks on it. They follow the file
//!    when it is renamed, so they keep other programs out of the new
//!    database until the end. Then write the `ready` marker.
//! 5. Set the original's `-wal`, `-journal` and `-shm` aside in the
//!    staging folder. SQLite applies whatever log sits beside a main file,
//!    so an old one must never be beside the new file.
//! 6. Rename the copy over the original and sync the folder. The rename is
//!    the moment the upgrade is made.
//! 7. Remove what was set aside, then the marker, then the folder.
//!
//! After an abrupt exit, the next open finishes the work ([`recover`]). The
//! copy still in the staging folder means the upgrade never replaced the
//! original: what was set aside goes back. The copy gone means it was
//! renamed over the original, or was never made: nothing goes back. Step
//! 7's order keeps that true if cleaning up is interrupted too.
//!
//! In between, a person may have restored a backup, or a program that does
//! not know the guard may have changed the database. A log applied to a
//! main file it was not made for breaks it. So the marker holds the
//! original's SHA-256, and a log goes back only beside a main file that
//! still has it, and only where there is no newer log. Otherwise the
//! database is left as it is, and the staging folder is moved out of the
//! way, whole, for a person to look at.
//!
//! The main file and the `-shm` are each opened once and stay open while
//! their locks are held, because closing any descriptor for a file ends the
//! process's locks on it.

#[cfg(test)]
mod tests;

use crate::guard::{Guard, Locking, real_path, unsupported};
use crate::locks;
use kkt_db::DbError;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// The copy's name in the staging folder.
const COPY: &str = "main.db";
/// Says that the copy is whole, and holds the original main file's SHA-256
/// in hex. It is written before anything is set aside.
const READY: &str = "ready";
/// What a staging folder is renamed to when its files do not belong to the
/// database in place, with a number after it.
const LEFT: &str = ".interrupted-upgrade-";

/// The files SQLite keeps beside a main file, by suffix, and the name each
/// has in the staging folder once set aside.
const SIDECARS: [(&str, &str); 3] = [
    (WAL, "original-wal"),
    (JOURNAL, "original-journal"),
    (SHM, "original-shm"),
];
const WAL: &str = "-wal";
const JOURNAL: &str = "-journal";
const SHM: &str = "-shm";

/// The sidecars that hold committed data, or what undoes an unfinished
/// change: the copy needs them. SQLite makes a `-shm` again by itself.
const LOGS: [&str; 2] = [WAL, JOURNAL];

/// A step of a staged upgrade that failed before the upgraded copy took the
/// original's place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpgradeStep {
    Copy,
    Upgrade,
    Sync,
    SetAside,
    Publish,
}

impl std::fmt::Display for UpgradeStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            UpgradeStep::Copy => "copying the database",
            UpgradeStep::Upgrade => "upgrading the copy",
            UpgradeStep::Sync => "saving the upgraded copy to disk",
            UpgradeStep::SetAside => "setting the old database's log aside",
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
    /// An earlier upgrade was interrupted, and what it left could not be
    /// put right.
    #[error(
        "an earlier upgrade was interrupted, and finishing it failed: {0}; the next start tries again"
    )]
    Unfinished(#[source] StepError),
    /// The original and the files beside it are as they were.
    #[error("the upgrade failed while {step}: {source}; the database was not changed")]
    NotChanged {
        step: UpgradeStep,
        #[source]
        source: StepError,
    },
    /// The original was not replaced, but files beside it are still set
    /// aside; the next open puts them back.
    #[error(
        "the upgrade failed while {step}: {source}; the database was not upgraded, and putting its files back failed too: {undo}; the next start puts them back, and no other program may open the database before then"
    )]
    NotUndone {
        step: UpgradeStep,
        #[source]
        source: StepError,
        undo: StepError,
    },
    /// The upgrade was made; what failed came after it.
    #[error(
        "the database was upgraded, but finishing the upgrade failed: {0}; the next start finishes it"
    )]
    Upgraded(#[source] StepError),
}

/// A moment in an upgrade or a recovery at which a test can fail it, stop
/// it or kill it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Point {
    Copied,
    Upgraded,
    Synced,
    /// The first of the original's sidecars is set aside, the others not.
    FirstSetAside,
    SetAside,
    /// The copy has the original's name; the folder is not synced.
    Renamed,
    Published,
    OldSidecarsRemoved,
    MarkerRemoved,
    /// Undoing: the sidecars are back; the staging folder is still there.
    PutBack,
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

/// Finishes an upgrade of `db` that was left unfinished, if there is one.
/// The caller holds the guard exclusive.
pub(crate) fn recover(db: &Path) -> Result<(), StepError> {
    recover_at(db, &mut |_| Ok(()))
}

fn recover_at(db: &Path, at: At) -> Result<(), StepError> {
    let staging = staging_path(db);
    if !exists(&staging)? {
        Ok(())
    } else if !exists(&staging.join(COPY))? {
        finish(db, at)
    } else if set_aside_belongs(db)? {
        put_back(db, at)
    } else {
        leave(db)
    }
}

/// Whether putting back what was set aside gives the database that was
/// there when the upgrade was interrupted.
fn set_aside_belongs(db: &Path) -> Result<bool, StepError> {
    let staging = staging_path(db);
    let mut any = false;
    for (suffix, name) in SIDECARS {
        if !exists(&staging.join(name))? {
            continue;
        }
        any = true;
        // SQLite makes a `-shm` again from the log; a newer log holds
        // commits of its own.
        if LOGS.contains(&suffix) && exists(&beside(db, suffix))? {
            return Ok(false);
        }
    }
    if !any {
        return Ok(true);
    }
    let ready = staging.join(READY);
    let was = if_present(std::fs::read(&ready)).map_err(|e| StepError::file("read", &ready, e))?;
    let is = File::open(db)
        .and_then(|mut main| copy_hashed(&mut main, &mut io::sink()))
        .map_err(|e| StepError::file("read", db, e))?;
    Ok(was.is_some_and(|was| was == is.as_bytes()))
}

/// Moves a staging folder whose files do not belong to the database in
/// place to a name no open looks at.
fn leave(db: &Path) -> Result<(), StepError> {
    let staging = staging_path(db);
    let mut n = 1;
    let left = loop {
        let left = beside(db, &format!("{LEFT}{n}"));
        if !exists(&left)? {
            break left;
        }
        n += 1;
    };
    std::fs::rename(&staging, &left).map_err(|e| StepError::file("move", &staging, e))?;
    sync_folder(folder(db))
}

/// Copies every byte left in `from` to `to`, and returns their SHA-256 in
/// hex.
fn copy_hashed(from: &mut impl Read, to: &mut impl Write) -> io::Result<String> {
    let mut hash = kkt_hash::Sha256::start();
    let mut buffer = vec![0; 1 << 20];
    loop {
        let n = match from.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hash.add(&buffer[..n]);
        to.write_all(&buffer[..n])?;
    }
    Ok(hash.finish().iter().map(|b| format!("{b:02x}")).collect())
}

/// Undoes an upgrade whose copy never took the original's place. The caller
/// knows that what was set aside belongs to the main file in place: it has
/// held the locks throughout, or has asked [`set_aside_belongs`].
fn put_back(db: &Path, at: At) -> Result<(), StepError> {
    let staging = staging_path(db);
    for (suffix, name) in SIDECARS {
        let (original, aside) = (beside(db, suffix), staging.join(name));
        // Only a `-shm` can be there already, and any will do.
        if exists(&aside)? && !exists(&original)? {
            std::fs::rename(&aside, &original)
                .map_err(|e| StepError::file("put back", &original, e))?;
        }
    }
    sync_folder(folder(db))?;
    at(Point::PutBack)?;
    remove_staging(db)
}

/// Cleans up after an upgrade whose copy has taken the original's place.
fn finish(db: &Path, at: At) -> Result<(), StepError> {
    let staging = staging_path(db);
    for (_, name) in SIDECARS {
        remove(&staging.join(name))?;
    }
    sync_folder(&staging)?;
    at(Point::OldSidecarsRemoved)?;
    remove(&staging.join(READY))?;
    sync_folder(&staging)?;
    at(Point::MarkerRemoved)?;
    remove_staging(db)
}

/// The original, open and locked against every other program that takes
/// SQLite's locks, until this is dropped.
struct Original {
    main: File,
    _shm: Option<File>,
}

impl Original {
    fn lock(db: &Path) -> Result<Original, UpgradeError> {
        let open = |path: &Path| OpenOptions::new().read(true).write(true).open(path);
        let failed = |path: &Path, e| UpgradeError::NotStarted(StepError::file("lock", path, e));
        let main = open(db).map_err(|e| failed(db, e))?;
        if !locks::lock_main(&main).map_err(|e| failed(db, e))? {
            return Err(UpgradeError::InUse(db.to_path_buf()));
        }
        let path = beside(db, SHM);
        let shm = if_present(open(&path)).map_err(|e| failed(&path, e))?;
        if let Some(file) = &shm
            && !locks::lock_shm(file).map_err(|e| failed(&path, e))?
        {
            return Err(UpgradeError::InUse(path));
        }
        Ok(Original { main, _shm: shm })
    }
}

/// Upgrades the database at `path` with `work`, which is given the path of
/// a copy and must have closed it when it returns. On an error, what the
/// error says of the original holds.
pub(crate) fn upgrade(
    path: &Path,
    locking: Locking,
    work: impl FnOnce(&Path) -> Result<(), DbError>,
) -> Result<(), UpgradeError> {
    upgrade_at(path, locking, work, &mut |_| Ok(()))
}

fn upgrade_at(
    path: &Path,
    locking: Locking,
    work: impl FnOnce(&Path) -> Result<(), DbError>,
    at: At,
) -> Result<(), UpgradeError> {
    let db = &real_path(path).map_err(UpgradeError::NotStarted)?;
    // Dropped last, after the locks.
    let guard = Guard::exclusive(db, locking).map_err(|e| match e {
        StepError::File { source, .. } if unsupported(&source) => {
            UpgradeError::NoFileLocks(db.clone())
        }
        e => UpgradeError::NotStarted(e),
    })?;
    let Some(_guard) = guard else {
        return Err(UpgradeError::GuardHeld);
    };
    recover(db).map_err(UpgradeError::Unfinished)?;
    let original = Original::lock(db)?;

    let published = stage(db, &original, work, at).and_then(|copy| {
        std::fs::rename(staging_path(db).join(COPY), db)
            .map_err(|e| (UpgradeStep::Publish, StepError::file("replace", db, e)))?;
        Ok(copy)
    });
    // Its locks hold until the upgrade has finished.
    let _new = match published {
        Ok(copy) => copy,
        Err((step, source)) => {
            return Err(match put_back(db, at) {
                Ok(()) => UpgradeError::NotChanged { step, source },
                Err(undo) => UpgradeError::NotUndone { step, source, undo },
            });
        }
    };
    at(Point::Renamed)
        .and_then(|()| sync_folder(folder(db)))
        .and_then(|()| at(Point::Published))
        .and_then(|()| finish(db, at))
        .map_err(UpgradeError::Upgraded)
}

/// Steps 2 to 5. Returns the upgraded copy, open and locked.
fn stage(
    db: &Path,
    original: &Original,
    work: impl FnOnce(&Path) -> Result<(), DbError>,
    at: At,
) -> Result<File, (UpgradeStep, StepError)> {
    let copy = staging_path(db).join(COPY);
    let during = |step| move |e| (step, e);

    let original_hash = copy_original(db, original, &copy)
        .and_then(|hash| at(Point::Copied).map(|()| hash))
        .map_err(during(UpgradeStep::Copy))?;

    // DELETE mode moves what the copied `-wal` holds into the copy. `work`
    // may have opened the copy as any database is opened, in WAL mode, so
    // it is switched back after.
    use_rollback_journal(&copy)
        .and_then(|()| Ok(work(&copy)?))
        .and_then(|()| use_rollback_journal(&copy))
        .and_then(|()| at(Point::Upgraded))
        .map_err(during(UpgradeStep::Upgrade))?;

    let locked = sync_and_lock(db, &copy, &original_hash)
        .and_then(|file| at(Point::Synced).map(|()| file))
        .map_err(during(UpgradeStep::Sync))?;

    set_aside(db, at).map_err(during(UpgradeStep::SetAside))?;
    Ok(locked)
}

/// Copies the original into a new staging folder only its owner can enter,
/// with the original's owner and permissions. Returns the original main
/// file's SHA-256 in hex.
fn copy_original(db: &Path, original: &Original, copy: &Path) -> Result<String, StepError> {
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
    let mut to = file
        .open(copy)
        .map_err(|e| StepError::file("make", copy, e))?;
    let mut from = &original.main;
    let hash = from
        .seek(SeekFrom::Start(0))
        .and_then(|_| copy_hashed(&mut from, &mut to))
        .map_err(|e| StepError::file("copy", db, e))?;
    from.metadata()
        .and_then(|as_was| keep_access(&to, &as_was))
        .map_err(|e| StepError::file("set the owner and permissions of", copy, e))?;
    for suffix in LOGS {
        let log = beside(db, suffix);
        if_present(std::fs::copy(&log, beside(copy, suffix)))
            .map_err(|e| StepError::file("copy", &log, e))?;
    }
    Ok(hash)
}

/// Gives `file` the owner and permissions in `as_was`, so that whoever
/// could use the original, and nobody else, can use what replaces it.
fn keep_access(file: &File, as_was: &std::fs::Metadata) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, fchown};
        let now = file.metadata()?;
        if (now.uid(), now.gid()) != (as_was.uid(), as_was.gid()) {
            fchown(file, Some(as_was.uid()), Some(as_was.gid()))?;
        }
    }
    file.set_permissions(as_was.permissions())
}

fn use_rollback_journal(copy: &Path) -> Result<(), StepError> {
    let failed = |e: rusqlite::Error| DbError::Backend(e.to_string());
    let conn = rusqlite::Connection::open(copy).map_err(failed)?;
    let mode: String = conn
        .pragma_update_and_check(None, "journal_mode", "DELETE", |r| r.get(0))
        .map_err(failed)?;
    if mode != "delete" {
        return Err(StepError::CopyInUse(copy.to_path_buf()));
    }
    Ok(())
}

/// Step 4. Nothing in this process opens the copy again until the file
/// returned is closed.
fn sync_and_lock(db: &Path, copy: &Path, original_hash: &str) -> Result<File, StepError> {
    let failed = |e| StepError::file("sync", copy, e);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(copy)
        .map_err(failed)?;
    file.sync_all().map_err(failed)?;
    if !locks::lock_main(&file).map_err(|e| StepError::file("lock", copy, e))? {
        return Err(StepError::CopyInUse(copy.to_path_buf()));
    }
    for (suffix, _) in SIDECARS {
        let left = beside(copy, suffix);
        if exists(&left)? {
            return Err(StepError::CopyInUse(left));
        }
    }
    let staging = staging_path(db);
    let ready = staging.join(READY);
    File::create_new(&ready)
        .and_then(|mut f| {
            f.write_all(original_hash.as_bytes())?;
            f.sync_all()
        })
        .map_err(|e| StepError::file("make", &ready, e))?;
    sync_folder(&staging)?;
    Ok(file)
}

/// Step 5.
fn set_aside(db: &Path, at: At) -> Result<(), StepError> {
    let staging = staging_path(db);
    for (i, (suffix, name)) in SIDECARS.into_iter().enumerate() {
        let original = beside(db, suffix);
        if_present(std::fs::rename(&original, staging.join(name)))
            .map_err(|e| StepError::file("set aside", &original, e))?;
        if i == 0 {
            at(Point::FirstSetAside)?;
        }
    }
    sync_folder(&staging)?;
    sync_folder(folder(db))?;
    at(Point::SetAside)
}
