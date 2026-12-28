//! The guard: an operating-system lock (`flock`) on a file beside the
//! database, `<database>.guard`. Every open that may write the database
//! makes it if it is missing; every open holds it shared until the database
//! is closed, and a staged upgrade holds it
//! exclusive, so neither starts while the other runs. It is a file of its
//! own because an upgrade replaces the database file. A process that opened
//! it before a removal and one that made it again would hold different
//! locks, so each process, once it has locked the file, checks that the
//! file is still at the guard's name, and tries again if not. It is removed
//! only by an upgrade whose check refused it, and only if that upgrade made
//! it, while it still holds it ([`Guard::remove_made`]), so that a refusal
//! leaves the folder as it found it. A process makes the file only if none
//! is there, in one step, so it knows for certain whether it made it, even
//! when another process makes it between this one finding none and making
//! it. A process of an older kkt does not check, and could hold a guard
//! removed in that moment.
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
    file: File,
    path: PathBuf,
    /// Whether this process made the file.
    made: bool,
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
        "an earlier upgrade of this database was interrupted, and finishing it failed: {0}; each open tries this first, and stops until it succeeds"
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
    beside(db, GUARD)
}

/// The guard file of the database at `db`, beside the file SQLite opens
/// for it (symlinks followed): for a program that looks after its mode.
/// It may not be there yet.
pub fn guard_file(db: &Path) -> Result<PathBuf, StepError> {
    real_path(db).map(|real| guard_path(&real))
}

/// What the guard file's name adds to the database's.
pub(crate) const GUARD: &str = ".guard";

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

/// How the guard file is locked, without waiting: the operating system's
/// way, or a test's.
#[derive(Clone, Copy)]
pub(crate) struct Locking {
    pub(crate) shared: fn(&File) -> Result<(), TryLockError>,
    pub(crate) exclusive: fn(&File) -> Result<(), TryLockError>,
}

impl Locking {
    pub(crate) const SYSTEM: Locking = Locking {
        shared: File::try_lock_shared,
        exclusive: File::try_lock,
    };
}

/// Whether a lock failed because the file system has no such locks, rather
/// than because it is held or could not be had this time.
pub(crate) fn unsupported(e: &io::Error) -> bool {
    e.kind() == ErrorKind::Unsupported
}

/// Opens the guard file with `open`, making it if `make`, and locks it with
/// `lock`; `None` if another process holds it, or the file was removed or
/// replaced before it was locked, for the caller to try again. A file it
/// makes is noted in `made_here`, so that a later try that locks the same
/// file knows this process made it. Where there
/// are no such locks, a file made here is removed again, since it guards
/// nothing. `between` is called at each [`Step`] of making the file, for
/// tests of another process making or removing it in that moment.
fn take(
    path: &Path,
    open: &OpenOptions,
    make: bool,
    lock: fn(&File) -> Result<(), TryLockError>,
    made_here: &mut Option<std::fs::Metadata>,
    between: &dyn Fn(Step, &Path),
) -> io::Result<Option<Guard>> {
    let (file, made) = match open.open(path) {
        Err(e) if e.kind() == ErrorKind::NotFound && make => {
            between(Step::FoundNone, path);
            match new_guard_file(path, open, between)? {
                Some(made) => made,
                // Made by another process and removed again before it
                // could be opened: try again.
                None => return Ok(None),
            }
        }
        opened => (opened?, false),
    };
    if made {
        *made_here = Some(file.metadata()?);
    }
    match lock(&file) {
        Ok(()) if !still_there(&file, path)? => Ok(None),
        Ok(()) => {
            // Made by this process on this try, or on an earlier one that
            // another process locked first.
            let found = file.metadata()?;
            let made = made_here
                .as_ref()
                .is_some_and(|made| same_file(made, &found));
            Ok(Some(Guard {
                file,
                path: path.to_path_buf(),
                made,
            }))
        }
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => {
            if made && unsupported(&e) {
                std::fs::remove_file(path)?;
            }
            Err(e)
        }
    }
}

/// The moments in making the guard file at which another process may act.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// No file was found, and none is made yet.
    FoundNone,
    /// Another process made the file first, and it is not opened yet.
    FoundAnother,
}

/// Makes the guard file, and whether this call made it: the file is made
/// only if none is there, in one step (`O_CREAT | O_EXCL`), so a file
/// another process made first is opened with `open` and is not counted as
/// made here. `None` if that file was removed before it could be opened,
/// for the caller to try again. It holds nothing, and its mode gives
/// permission bits to its owner alone (on Unix), as for kkt's other
/// private files.
fn new_guard_file(
    path: &Path,
    open: &OpenOptions,
    between: &dyn Fn(Step, &Path),
) -> io::Result<Option<(File, bool)>> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(GUARD_MODE);
    }
    match options.open(path) {
        Ok(file) => Ok(Some((file, true))),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            between(Step::FoundAnother, path);
            match open.open(path) {
                Ok(file) => Ok(Some((file, false))),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e),
    }
}

/// The mode a new guard file is made with.
#[cfg(unix)]
const GUARD_MODE: u32 = 0o600;

/// Whether `path` names `file`: not removed or replaced since it was
/// opened.
fn still_there(file: &File, path: &Path) -> io::Result<bool> {
    let named = match std::fs::metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        named => named?,
    };
    Ok(same_file(&file.metadata()?, &named))
}

#[cfg(unix)]
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

#[cfg(not(unix))]
fn same_file(_: &std::fs::Metadata, _: &std::fs::Metadata) -> bool {
    true
}

#[expect(
    clippy::disallowed_methods,
    reason = "a short, bounded wait for another process's lock, inside a blocking open that has no Clock; SQLite's busy timeout waits the same way"
)]
fn pause() {
    std::thread::sleep(BETWEEN_TRIES);
}

/// Why the guard file at `path` could not be had. Permission refused for
/// one that is not there means its folder refuses new files.
fn locking_failed(path: &Path, source: io::Error) -> StepError {
    match path.try_exists() {
        Ok(false) if source.kind() == ErrorKind::PermissionDenied => {
            StepError::making(path, source)
        }
        _ => StepError::file("lock", path, source),
    }
}

impl Guard {
    /// Removes the guard file, while it is still held, if this process made
    /// it, then lets it go. For an upgrade refused before it made anything,
    /// so that the folder is as it found it. Missing is fine.
    pub(crate) fn remove_made(self) -> Result<(), StepError> {
        if self.made {
            match std::fs::remove_file(&self.path) {
                Err(e) if e.kind() != ErrorKind::NotFound => {
                    return Err(StepError::file("remove", &self.path, e));
                }
                _ => {}
            }
        }
        drop(self.file);
        Ok(())
    }

    /// The guard exclusive, or `None` if it is still held after the wait.
    /// `db` is a [`real_path`].
    pub(crate) fn exclusive(db: &Path, locking: Locking) -> Result<Option<Guard>, StepError> {
        let mut made_here = None;
        for _ in 0..TRIES {
            if let Some(guard) = Guard::try_exclusive(db, locking, &mut made_here, &|_, _| {})? {
                return Ok(Some(guard));
            }
            pause();
        }
        Ok(None)
    }

    /// `made_here` is the file an earlier try made, if one did; `between`
    /// is [`take`]'s.
    fn try_exclusive(
        db: &Path,
        locking: Locking,
        made_here: &mut Option<std::fs::Metadata>,
        between: &dyn Fn(Step, &Path),
    ) -> Result<Option<Guard>, StepError> {
        let path = guard_path(db);
        take(
            &path,
            OpenOptions::new().read(true).write(true),
            true,
            locking.exclusive,
            made_here,
            between,
        )
        .map_err(|source| locking_failed(&path, source))
    }

    /// The guard shared, for an open of the database at `path`, once no
    /// upgrade is running or left unfinished. `None` when the open goes on
    /// without one: a read with no guard file, or any open where the file
    /// system has no such locks, since no upgrade can run there.
    pub(crate) fn for_open(
        path: &Path,
        if_missing: IfMissing,
        locking: Locking,
    ) -> Result<Option<Guard>, GuardError> {
        let db = real_path(path).map_err(GuardError::Guard)?;
        let unfinished = || staged::unfinished(&db).map_err(GuardError::Guard);
        for _ in 0..TRIES {
            if unfinished()? {
                // Another open may finish it first and hold the guard
                // shared from then on, so each try looks again.
                if let Some(_guard) = Guard::try_exclusive(&db, locking, &mut None, &|_, _| {})
                    .map_err(GuardError::Guard)?
                {
                    staged::recover(&db).map_err(|e| match e {
                        StepError::InTheWay(_) | StepError::FolderInTheWay(_) => {
                            GuardError::Guard(e)
                        }
                        e => GuardError::Unfinished(e),
                    })?;
                    continue;
                }
            } else {
                let path = guard_path(&db);
                let make = if_missing == IfMissing::Make;
                match take(
                    &path,
                    OpenOptions::new().read(true),
                    make,
                    locking.shared,
                    &mut None,
                    &|_, _| {},
                ) {
                    // An upgrade may have started and been killed since the
                    // look above. None can start while this guard is held.
                    Ok(Some(guard)) => {
                        if !unfinished()? {
                            return Ok(Some(guard));
                        }
                    }
                    Ok(None) => {}
                    Err(e) if unsupported(&e) => return Ok(None),
                    // Not to be made, or its folder is missing, which
                    // SQLite says when it opens the database.
                    Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
                    Err(e) => return Err(GuardError::Guard(locking_failed(&path, e))),
                }
            }
            pause();
        }
        Err(GuardError::Upgrading)
    }
}

#[cfg(test)]
mod tests {
    use super::{Guard, IfMissing, Locking, Step, guard_path, still_there, take};

    /// A guard file removed or replaced after a process opened it is not
    /// the guard any more.
    #[test]
    fn a_guard_file_is_the_one_still_at_its_name() {
        let dir = kkt_scratch::Dir::new("guard-still-there");
        let path = dir.join("kkt.db.guard");
        std::fs::write(&path, "").expect("a guard file");
        let opened = std::fs::File::open(&path).expect("open it");
        assert!(still_there(&opened, &path).expect("look"));

        std::fs::remove_file(&path).expect("remove it");
        assert!(!still_there(&opened, &path).expect("look"));
        std::fs::write(&path, "").expect("another at its name");
        assert!(!still_there(&opened, &path).expect("look"));
    }

    /// A guard file this process made counts as its own when a later try
    /// locks it, after another process locked it first.
    #[test]
    fn a_guard_made_on_an_earlier_try_is_removed_after_a_refusal() {
        use std::fs::{File, TryLockError};
        use std::sync::atomic::{AtomicBool, Ordering};
        static FIRST: AtomicBool = AtomicBool::new(true);
        fn held_once(file: &File) -> Result<(), TryLockError> {
            if FIRST.swap(false, Ordering::SeqCst) {
                return Err(TryLockError::WouldBlock);
            }
            file.try_lock()
        }
        let dir = kkt_scratch::Dir::new("guard-made-earlier");
        let db = dir.join("kkt.db");
        std::fs::write(&db, "").expect("a database file");
        let db = db.canonicalize().expect("its real path");
        let locking = Locking {
            shared: File::try_lock_shared,
            exclusive: held_once,
        };

        let guard = Guard::exclusive(&db, locking).expect("take").expect("free");
        assert!(!FIRST.load(Ordering::SeqCst), "the first try was refused");
        guard.remove_made().expect("remove");

        assert!(!guard_path(&db).exists());
    }

    /// A start that finds no guard file, then loses the race to make it to
    /// another start that makes it, locks it and lets it go, opens that
    /// file without counting it as its own, and leaves it after a refusal.
    #[test]
    fn a_guard_another_start_made_after_this_one_found_none_is_not_removed() {
        let dir = kkt_scratch::Dir::new("guard-made-by-another");
        let db = dir.join("kkt.db");
        std::fs::write(&db, b"").expect("db");
        let path = guard_path(&db);
        let another_start = |step: Step, path: &std::path::Path| {
            if step != Step::FoundNone {
                return;
            }
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(path)
                .expect("the other start makes the guard");
            file.lock().expect("and locks it");
            drop(file);
        };
        let guard = Guard::try_exclusive(&db, Locking::SYSTEM, &mut None, &another_start)
            .expect("try")
            .expect("free once the other start let it go");
        guard.remove_made().expect("let go");
        assert!(path.exists(), "the other start's guard file is left");
    }

    /// A guard file another start made, and removed again (as a refused
    /// upgrade does) before this start could open it, is no guard and no
    /// error: this try ends for the caller to try again, whether it wants
    /// the guard exclusive (an upgrade) or shared (an open that may write).
    #[test]
    fn a_guard_another_start_made_and_removed_before_this_one_opened_it_is_tried_again() {
        let dir = kkt_scratch::Dir::new("guard-made-and-removed");
        let db = dir.join("kkt.db");
        std::fs::write(&db, b"").expect("db");
        let path = guard_path(&db);
        let another_start = |step: Step, path: &std::path::Path| match step {
            Step::FoundNone => {
                std::fs::write(path, b"").expect("the other start makes the guard");
            }
            Step::FoundAnother => {
                std::fs::remove_file(path).expect("and removes it after its refusal");
            }
        };
        let tried = Guard::try_exclusive(&db, Locking::SYSTEM, &mut None, &another_start)
            .expect("no error");
        assert!(tried.is_none(), "tried again");
        let shared = take(
            &path,
            std::fs::OpenOptions::new().read(true),
            true,
            Locking::SYSTEM.shared,
            &mut None,
            &another_start,
        )
        .expect("no error");
        assert!(shared.is_none(), "tried again");
        // The next try, with no other start, makes the guard as its own.
        let guard = Guard::exclusive(&db, Locking::SYSTEM)
            .expect("try")
            .expect("the guard");
        guard.remove_made().expect("remove");
        assert!(!path.exists(), "its own guard file is removed");
    }

    /// An open that may write a database whose folder is missing goes on
    /// with no guard, for SQLite to say so, and is not tried again.
    #[test]
    fn an_open_in_a_missing_folder_goes_on_without_a_guard() {
        let dir = kkt_scratch::Dir::new("guard-missing-folder");
        let db = dir.join("not-there").join("kkt.db");
        let guard = Guard::for_open(&db, IfMissing::Make, Locking::SYSTEM).expect("no error");
        assert!(guard.is_none());
        assert!(!dir.join("not-there").exists());
    }

    /// Only a guard this process made is removed after a refusal.
    #[test]
    fn a_refusal_removes_only_a_guard_it_made() {
        let dir = kkt_scratch::Dir::new("guard-remove-made");
        let db = dir.join("kkt.db");
        std::fs::write(&db, "").expect("a database file");
        let db = db.canonicalize().expect("its real path");

        let made = Guard::exclusive(&db, Locking::SYSTEM)
            .expect("take")
            .expect("free");
        assert!(guard_path(&db).exists());
        made.remove_made().expect("remove");
        assert!(!guard_path(&db).exists());

        std::fs::write(guard_path(&db), "").expect("a guard file there before");
        let found = Guard::exclusive(&db, Locking::SYSTEM)
            .expect("take")
            .expect("free");
        found.remove_made().expect("let go");
        assert!(guard_path(&db).exists());
    }
}
