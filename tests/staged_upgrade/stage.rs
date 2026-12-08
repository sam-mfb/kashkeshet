//! The staged upgrade as Spike 1 tries it (plan 2.3): the least code the
//! spike's tests need, not the implementation step 1 will build.
//!
//! An upgrade takes the guard (`<database>.guard`) exclusive, refuses if
//! another process has the database open through SQLite's locks,
//! copies the main file and its `-wal` byte for byte into a staging folder
//! (`<database>.staging`), upgrades the copy, syncs it, sets the original's
//! `-wal` and `-shm` aside in the staging folder, renames the copy over the
//! original and syncs the folder (the commit point), and then removes the
//! staging folder.
//!
//! The guard is an advisory lock (`flock`, through `File::try_lock`) on a
//! file of its own, so it outlasts the database file being replaced. A
//! process that ignores the guard is found through the locks SQLite's
//! default unix locking takes (POSIX `fcntl` locks): such a connection
//! holds a read lock on the `-shm` file's "DMS" byte while it has a WAL
//! database open, and a read lock on the main file's shared range during a
//! transaction. The upgrade takes write locks on both, so it fails while
//! another process holds them, and a connection of another process that
//! takes them is refused while the upgrade holds them.
//!
//! Before the rename, the upgrade takes the same write locks on the copy,
//! which become the live file's when it is renamed, and holds them until
//! the upgrade has finished.
//!
//! Only kkt's opens, which take the guard, and other processes' SQLite
//! connections that take these locks are seen or fenced. A connection that
//! takes no lock is neither: one opened `immutable=1` or with no locking,
//! an idle connection of a DELETE-mode file, or one opened but not yet
//! used. Those programs must be stopped before an upgrade starts and kept
//! stopped, after an interrupted one, until a guard-aware kkt open has
//! finished recovery.
//!
//! The staging folder tells the next opener what to do after an abrupt
//! exit. With the copy still in it, the original was never replaced: any
//! sidecars set aside are moved back. With the copy gone, it was renamed
//! over the original (or never made, if the upgrade stopped while making
//! it): nothing set aside ever goes back, and the folder is removed, old
//! sidecars first, then the `ready` marker, then the folder.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Seek, SeekFrom};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

/// A step of the upgrade, as plan 2.3 numbers them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// 1. Take the guard exclusive, and find no process that ignores it.
    Guard,
    /// 2. Copy the main file and its `-wal` into the staging folder.
    Copy,
    /// 3. Upgrade the copy.
    Upgrade,
    /// 4. Close and sync the copy; no sidecar is left.
    CloseAndSync,
    /// 5. Set the original's `-wal` and `-shm` aside.
    SetAside,
    /// 6. Rename the copy over the original and sync the folder.
    Publish,
    /// 7. Remove what was set aside and the staging folder.
    Finish,
}

/// A moment the tests stop at: to kill the process with no cleanup, or to
/// pause it while another process tries the database.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Point {
    AfterCopy,
    /// Inside the checked migration's transaction on the copy, after it has
    /// copied rows and before it commits.
    DuringMigration,
    AfterSetAside,
    BeforeFolderSync,
    BeforeCleanup,
    /// Cleaning up a published upgrade: the old sidecars are removed, the
    /// marker is not.
    AfterOldSidecarsRemoved,
    /// Cleaning up a published upgrade: the marker is removed, the folder
    /// is not.
    AfterMarkerRemoved,
    /// Rolling back: the sidecars are back beside the original, the folder
    /// is not removed.
    AfterPutBack,
}

impl Point {
    /// The points an upgrade passes on its way to success.
    pub const UPGRADE: [Point; 7] = [
        Point::AfterCopy,
        Point::DuringMigration,
        Point::AfterSetAside,
        Point::BeforeFolderSync,
        Point::BeforeCleanup,
        Point::AfterOldSidecarsRemoved,
        Point::AfterMarkerRemoved,
    ];

    const ALL: [Point; 8] = [
        Point::AfterCopy,
        Point::DuringMigration,
        Point::AfterSetAside,
        Point::BeforeFolderSync,
        Point::BeforeCleanup,
        Point::AfterOldSidecarsRemoved,
        Point::AfterMarkerRemoved,
        Point::AfterPutBack,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Point::AfterCopy => "after-copy",
            Point::DuringMigration => "during-migration",
            Point::AfterSetAside => "after-set-aside",
            Point::BeforeFolderSync => "before-folder-sync",
            Point::BeforeCleanup => "before-cleanup",
            Point::AfterOldSidecarsRemoved => "after-old-sidecars-removed",
            Point::AfterMarkerRemoved => "after-marker-removed",
            Point::AfterPutBack => "after-put-back",
        }
    }

    pub fn named(name: &str) -> Option<Point> {
        Point::ALL.into_iter().find(|p| p.name() == name)
    }
}

/// What a test injects into an upgrade.
pub struct Inject<'a> {
    /// Fail at the end of this step, after its work (step 5: between moving
    /// the `-wal` and the `-shm`).
    pub fail: Option<Step>,
    /// Called at each point.
    pub at: &'a mut dyn FnMut(Point),
}

/// Why an upgrade was not started; nothing was changed.
#[derive(Debug)]
pub enum Refusal {
    /// Another process holds the guard: a kkt process has the database open,
    /// or another upgrade is running.
    GuardHeld,
    /// Another process holds SQLite's locks on the database;
    /// with which of SQLite's locks showed it.
    InUse(&'static str),
}

/// Why an upgrade failed.
#[derive(Debug)]
pub enum UpgradeError {
    Refused(Refusal),
    /// Failed before the upgrade was published: the original and its
    /// sidecars are as they were.
    NotChanged {
        step: Step,
        cause: String,
    },
    /// Failed before publication, and putting things back failed too; the
    /// next open finishes putting them back.
    NotUndone {
        step: Step,
        cause: String,
        undo: String,
    },
    /// Failed after the upgrade was published: the database is upgraded.
    Upgraded {
        cause: String,
    },
}

impl std::fmt::Display for UpgradeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpgradeError::Refused(Refusal::GuardHeld) => write!(
                f,
                "another kkt process has the database open; the database was not changed"
            ),
            UpgradeError::Refused(Refusal::InUse(lock)) => write!(
                f,
                "another program has the database open ({lock}); stop it first; the database was not changed"
            ),
            UpgradeError::NotChanged { step, cause } => write!(
                f,
                "the upgrade failed at {step:?}: {cause}; the database was not changed"
            ),
            UpgradeError::NotUndone { step, cause, undo } => write!(
                f,
                "the upgrade failed at {step:?}: {cause}; putting the database back failed too ({undo}); the next start finishes it"
            ),
            UpgradeError::Upgraded { cause } => write!(
                f,
                "the database was upgraded, but finishing failed: {cause}"
            ),
        }
    }
}

/// Runs a migration on the copy at the path it is given; calls the point
/// callback at `Point::DuringMigration`.
pub type Migration<'a> = &'a dyn Fn(&Path, &mut dyn FnMut(Point)) -> Result<(), String>;

pub fn guard_path(db: &Path) -> PathBuf {
    beside(db, ".guard")
}

pub fn staging_path(db: &Path) -> PathBuf {
    beside(db, ".staging")
}

pub fn wal(db: &Path) -> PathBuf {
    beside(db, "-wal")
}

pub fn shm(db: &Path) -> PathBuf {
    beside(db, "-shm")
}

fn beside(db: &Path, suffix: &str) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

const COPY: &str = "main.db";
const READY: &str = "ready";
const OLD_WAL: &str = "original-wal";
const OLD_SHM: &str = "original-shm";

/// The guard, held for as long as this value lives.
pub struct Guard(#[expect(dead_code, reason = "held only for its lock")] File);

fn guard_file(db: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(guard_path(db))
}

/// How long a process waits for the guard before it refuses. A `flock`
/// belongs to the open file, and a process that forks to spawn a child
/// lends the child its descriptors until the child's `exec` closes them: a
/// guard just released can stay held for that moment.
pub const GUARD_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

/// Tries `take` until it gives the guard or `GUARD_WAIT` has passed.
#[expect(
    clippy::disallowed_methods,
    reason = "a bounded wait for another process's lock, in real time"
)]
fn waiting(take: impl Fn() -> io::Result<Option<Guard>>) -> io::Result<Option<Guard>> {
    let start = std::time::Instant::now();
    loop {
        if let Some(guard) = take()? {
            return Ok(Some(guard));
        }
        if start.elapsed() > GUARD_WAIT {
            return Ok(None);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

impl Guard {
    /// The guard exclusive, waiting up to `GUARD_WAIT`; `None` if another
    /// process holds it.
    pub fn exclusive_waiting(db: &Path) -> io::Result<Option<Guard>> {
        waiting(|| Guard::exclusive(db))
    }

    /// The guard shared, waiting up to `GUARD_WAIT`; `None` if a process
    /// holds it exclusive.
    pub fn shared_waiting(db: &Path) -> io::Result<Option<Guard>> {
        waiting(|| Guard::shared(db))
    }

    /// The guard exclusive, or `None` if another process holds it.
    pub fn exclusive(db: &Path) -> io::Result<Option<Guard>> {
        let file = guard_file(db)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Guard(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }

    /// The guard shared, or `None` if a process holds it exclusive.
    pub fn shared(db: &Path) -> io::Result<Option<Guard>> {
        let file = guard_file(db)?;
        match file.try_lock_shared() {
            Ok(()) => Ok(Some(Guard(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => Err(e),
        }
    }
}

/// SQLite's unix locking: the main file's lock bytes (the pending byte,
/// the reserved byte and the shared range) and the `-shm` file's lock
/// bytes, of which the last is "DMS", held by every open WAL connection.
const MAIN_LOCKS: (i64, i64) = (0x4000_0000, 2 + 510);
const SHM_LOCKS: (i64, i64) = (120, 9);

/// Write locks on SQLite's own lock bytes, held until dropped: no SQLite
/// connection of another process can have the database open or open it.
/// POSIX locks belong to the process and end when any of its descriptors
/// for the file closes, so nothing else in this process may open the main
/// file or the `-shm` while this is held.
struct SqliteLocks {
    main: File,
    _shm: Option<File>,
}

fn write_lock(file: &File, (start, len): (i64, i64)) -> io::Result<bool> {
    // SAFETY: `flock` is plain data, zeroed then filled; `fcntl` with
    // F_SETLK reads it and does not keep the pointer.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as _;
    lock.l_whence = libc::SEEK_SET as _;
    lock.l_start = start as libc::off_t;
    lock.l_len = len as libc::off_t;
    // SAFETY: a valid descriptor and a valid `flock`.
    let done = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) };
    if done == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EAGAIN) | Some(libc::EACCES) => Ok(false),
        _ => Err(error),
    }
}

impl SqliteLocks {
    fn take(db: &Path) -> Result<SqliteLocks, UpgradeError> {
        let io = |e: io::Error| UpgradeError::NotChanged {
            step: Step::Guard,
            cause: e.to_string(),
        };
        let main = OpenOptions::new()
            .read(true)
            .write(true)
            .open(db)
            .map_err(io)?;
        if !write_lock(&main, MAIN_LOCKS).map_err(io)? {
            return Err(UpgradeError::Refused(Refusal::InUse(
                "it holds a lock on the database file",
            )));
        }
        let shm = match OpenOptions::new().read(true).write(true).open(shm(db)) {
            Ok(file) => Some(file),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(io(e)),
        };
        if let Some(file) = &shm
            && !write_lock(file, SHM_LOCKS).map_err(io)?
        {
            return Err(UpgradeError::Refused(Refusal::InUse(
                "it holds a lock on the shared-memory file",
            )));
        }
        Ok(SqliteLocks { main, _shm: shm })
    }
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

fn parent(db: &Path) -> &Path {
    db.parent().unwrap_or(Path::new("."))
}

/// Moves `from` to `to` if `from` exists; whether it did.
fn remove_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn move_if_present(from: &Path, to: &Path) -> io::Result<bool> {
    match std::fs::rename(from, to) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// What the next opener found of an unfinished upgrade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovered {
    Nothing,
    /// The upgrade was not published: the original is as it was.
    RolledBack,
    /// The upgrade was published: what was set aside is removed.
    RolledForward,
    /// The copy and the marker were gone: a published upgrade's last
    /// cleanup, or an upgrade that stopped before making its copy. The
    /// folder is removed; nothing goes back.
    Cleared,
}

/// Finishes an unfinished upgrade, rolling it back or forward. The caller
/// holds the guard exclusive.
pub fn recover(db: &Path) -> io::Result<Recovered> {
    recover_with(db, &mut |_| {})
}

/// As `recover`, calling `at` at each point of its own cleanup.
pub fn recover_with(db: &Path, at: &mut dyn FnMut(Point)) -> io::Result<Recovered> {
    let staging = staging_path(db);
    if !staging.exists() {
        return Ok(Recovered::Nothing);
    }
    if staging.join(COPY).exists() {
        put_back(db, at)?;
        return Ok(Recovered::RolledBack);
    }
    let marked = staging.join(READY).exists();
    finish(db, at)?;
    Ok(if marked {
        Recovered::RolledForward
    } else {
        Recovered::Cleared
    })
}

/// Removes a published upgrade's staging folder: the old sidecars first,
/// then the marker, then the folder, so an interruption never leaves old
/// sidecars without the record that they are old.
fn finish(db: &Path, at: &mut dyn FnMut(Point)) -> io::Result<()> {
    let staging = staging_path(db);
    remove_if_present(&staging.join(OLD_WAL))?;
    remove_if_present(&staging.join(OLD_SHM))?;
    sync_dir(&staging)?;
    at(Point::AfterOldSidecarsRemoved);
    remove_if_present(&staging.join(READY))?;
    sync_dir(&staging)?;
    at(Point::AfterMarkerRemoved);
    std::fs::remove_dir_all(&staging)?;
    sync_dir(parent(db))
}

/// Moves the set-aside sidecars back and removes the staging folder.
fn put_back(db: &Path, at: &mut dyn FnMut(Point)) -> io::Result<()> {
    let staging = staging_path(db);
    for (aside, original) in [(OLD_WAL, wal(db)), (OLD_SHM, shm(db))] {
        let aside = staging.join(aside);
        if aside.exists() {
            if original.exists() {
                return Err(io::Error::other(format!(
                    "both {} and its set-aside copy exist",
                    original.display()
                )));
            }
            std::fs::rename(&aside, &original)?;
        }
    }
    sync_dir(parent(db))?;
    at(Point::AfterPutBack);
    std::fs::remove_dir_all(&staging)?;
    sync_dir(parent(db))
}

/// Runs the staged upgrade of the database at `db` with `migration`.
pub fn upgrade(db: &Path, migration: Migration, inject: Inject) -> Result<(), UpgradeError> {
    let not_changed = |step| {
        move |e: io::Error| UpgradeError::NotChanged {
            step,
            cause: e.to_string(),
        }
    };
    let Some(guard) = Guard::exclusive_waiting(db).map_err(not_changed(Step::Guard))? else {
        return Err(UpgradeError::Refused(Refusal::GuardHeld));
    };
    recover(db).map_err(not_changed(Step::Guard))?;
    let locks = SqliteLocks::take(db)?;
    let staged = stage(db, &locks, migration, inject.fail, inject.at);
    // Held from before the rename until the upgrade has finished.
    let _fence = match staged {
        Ok(fence) => fence,
        Err((step, cause)) => {
            return Err(match put_back(db, inject.at) {
                Ok(()) => UpgradeError::NotChanged { step, cause },
                Err(undo) => UpgradeError::NotUndone {
                    step,
                    cause,
                    undo: undo.to_string(),
                },
            });
        }
    };
    // 6. Publish: the rename is the commit point.
    let staging = staging_path(db);
    if let Err(e) = std::fs::rename(staging.join(COPY), db) {
        let cause = e.to_string();
        return Err(match put_back(db, inject.at) {
            Ok(()) => UpgradeError::NotChanged {
                step: Step::Publish,
                cause,
            },
            Err(undo) => UpgradeError::NotUndone {
                step: Step::Publish,
                cause,
                undo: undo.to_string(),
            },
        });
    }
    (inject.at)(Point::BeforeFolderSync);
    let upgraded = |e: io::Error| UpgradeError::Upgraded {
        cause: e.to_string(),
    };
    sync_dir(parent(db)).map_err(upgraded)?;
    // 7. Finish.
    (inject.at)(Point::BeforeCleanup);
    if inject.fail == Some(Step::Finish) {
        return Err(UpgradeError::Upgraded {
            cause: "injected failure while finishing".into(),
        });
    }
    finish(db, inject.at).map_err(upgraded)?;
    drop(locks);
    drop(guard);
    Ok(())
}

/// Steps 2 to 5; an error names the step that failed. Returns the copy,
/// open with SQLite's write locks on it, for the caller to hold through
/// publication.
fn stage(
    db: &Path,
    locks: &SqliteLocks,
    migration: Migration,
    fail: Option<Step>,
    at: &mut dyn FnMut(Point),
) -> Result<File, (Step, String)> {
    let staging = staging_path(db);
    let copy = staging.join(COPY);
    let failed = |step| move |e: io::Error| (step, e.to_string());
    let injected = |step: Step| -> Result<(), (Step, String)> {
        if fail == Some(step) {
            return Err((step, "injected failure".into()));
        }
        Ok(())
    };

    // 2. Copy, reading the main file through the descriptor that holds the
    // lock: opening and closing another would end it.
    std::fs::create_dir(&staging).map_err(failed(Step::Copy))?;
    {
        let mut source = &locks.main;
        source
            .seek(SeekFrom::Start(0))
            .map_err(failed(Step::Copy))?;
        let mut out = File::create_new(&copy).map_err(failed(Step::Copy))?;
        io::copy(&mut source, &mut out).map_err(failed(Step::Copy))?;
        if wal(db).exists() {
            std::fs::copy(wal(db), staging.join(format!("{COPY}-wal")))
                .map_err(failed(Step::Copy))?;
        }
    }
    injected(Step::Copy)?;
    at(Point::AfterCopy);

    // 3. Upgrade the copy. Opening it replays its `-wal`; DELETE mode
    // checkpoints it into the copy and removes it.
    let sqlite = |e: rusqlite::Error| (Step::Upgrade, e.to_string());
    {
        let conn = rusqlite::Connection::open(&copy).map_err(sqlite)?;
        let mode: String = conn
            .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
            .map_err(sqlite)?;
        if mode != "delete" {
            return Err((Step::Upgrade, format!("the copy stayed in {mode} mode")));
        }
    }
    migration(&copy, at).map_err(|cause| (Step::Upgrade, cause))?;
    {
        // kkt-db-sqlite's open leaves a file in WAL mode.
        let conn = rusqlite::Connection::open(&copy).map_err(sqlite)?;
        conn.query_row("PRAGMA journal_mode = DELETE", [], |r| {
            r.get::<_, String>(0)
        })
        .map_err(sqlite)?;
    }
    injected(Step::Upgrade)?;

    // 4. Sync the copy; no sidecar may be left beside it.
    File::open(&copy)
        .and_then(|f| f.sync_all())
        .map_err(failed(Step::CloseAndSync))?;
    // The fence: SQLite's write locks on the copy, which follow it when it
    // is renamed over the original. Nothing in this process opens the copy
    // again while they are held.
    let fence = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&copy)
        .map_err(failed(Step::CloseAndSync))?;
    if !write_lock(&fence, MAIN_LOCKS).map_err(failed(Step::CloseAndSync))? {
        return Err((Step::CloseAndSync, "the copy is locked".into()));
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let left = staging.join(format!("{COPY}{suffix}"));
        if left.exists() {
            return Err((
                Step::CloseAndSync,
                format!("{} was left beside the copy", left.display()),
            ));
        }
    }
    File::create_new(staging.join(READY))
        .and_then(|f| f.sync_all())
        .map_err(failed(Step::CloseAndSync))?;
    sync_dir(&staging).map_err(failed(Step::CloseAndSync))?;
    injected(Step::CloseAndSync)?;

    // 5. Set the original's sidecars aside.
    move_if_present(&wal(db), &staging.join(OLD_WAL)).map_err(failed(Step::SetAside))?;
    injected(Step::SetAside)?;
    move_if_present(&shm(db), &staging.join(OLD_SHM)).map_err(failed(Step::SetAside))?;
    sync_dir(&staging).map_err(failed(Step::SetAside))?;
    sync_dir(parent(db)).map_err(failed(Step::SetAside))?;
    at(Point::AfterSetAside);
    Ok(fence)
}

/// Why a guarded open was refused.
#[derive(Debug)]
pub enum OpenRefused {
    /// An upgrade holds the guard.
    Upgrading,
    /// An unfinished upgrade is there while others have the database open.
    Unfinished,
    Io(#[expect(dead_code, reason = "shown through Debug when a test fails")] io::Error),
}

/// How every kkt-db-sqlite open would take the guard: exclusive first if
/// an upgrade was left unfinished, to finish it, then shared for as long
/// as the database is open. Returns the shared guard and what recovery
/// did.
pub fn guarded(db: &Path) -> Result<(Guard, Recovered), OpenRefused> {
    let recovered = if staging_path(db).exists() {
        let Some(exclusive) = Guard::exclusive_waiting(db).map_err(OpenRefused::Io)? else {
            return Err(OpenRefused::Upgrading);
        };
        let recovered = recover(db).map_err(OpenRefused::Io)?;
        drop(exclusive);
        recovered
    } else {
        Recovered::Nothing
    };
    let Some(shared) = Guard::shared_waiting(db).map_err(OpenRefused::Io)? else {
        return Err(OpenRefused::Upgrading);
    };
    if staging_path(db).exists() {
        return Err(OpenRefused::Unfinished);
    }
    Ok((shared, recovered))
}
