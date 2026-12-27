//! The staged upgrade: an upgrade of a database file made on a copy, which
//! is then written back into the original file.
//!
//! The steps, for a database `<db>`:
//!
//! 1. Take the guard exclusive ([`crate::guard`]), and clear away an upgrade
//!    left unfinished. Then refuse, before anything is made, a database
//!    that could not be written to, or whose folder could not hold the
//!    copy ([`check`]).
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
//! 5. Sync the copy.
//! 6. Write the copy back into the original file, as one transaction of
//!    SQLite's on it in WAL mode ([`write_back`]), first putting it in WAL
//!    mode by one write of its header if it is in a rollback journal mode
//!    ([`into_wal`]). The commit is the moment
//!    the upgrade is made. The original keeps its owner, permissions,
//!    access list and attributes, as it is the same file.
//! 7. Remove the folder.
//!
//! Every file in the folder, and the folder, is this process's own. Before
//! each is removed it is given a list that lets its owner delete it, so
//! that the database folder's own list cannot keep the folder there.
//!
//! SQLite applies whatever log sits beside a main file. Step 2 is what
//! makes that safe here: no log of the old database is left beside the
//! file when the copy is written back. The write-back's own log is the
//! only one, and it is the new database's: until its commit SQLite reads
//! past it, and after the commit it holds the new pages. So after an abrupt
//! exit the main file with its log is a whole database, the old one or the
//! new, to this crate and to any other program that opens it by this path,
//! read-only or not (a read-only open may have to create the `-shm`). A
//! hard link does not find the log, so a kill in the checkpoint that writes
//! it into the main file leaves the file whole only by this path until the
//! next open. What is left to do is to write that log into the main file
//! and remove the folder ([`recover`]), which waits for any other program
//! that keeps it from doing so. A log found beside the database later was made later, by
//! a program that used it, and is SQLite's to deal with.
//!
//! A program that waits for the lock during the write-back gets it once the
//! new database is in the file: it reads the same file, now holding the
//! new pages, with no log of the old one beside it.
//!
//! While the locks on the main file are held, nothing here opens it again
//! but the write-back's own connection, which takes no locks of its own,
//! because closing any descriptor for a file ends the process's locks on
//! it. That connection is the last descriptor for the file closed while
//! the locks matter.

mod access;
#[cfg(test)]
mod tests;

pub use access::AccessError;

use crate::guard::{Guard, Locking, real_path, unsupported};
use crate::locks;
use kkt_db::DbError;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// The copy's name in the staging folder.
const COPY: &str = "main.db";
/// What an earlier version's check made in the staging folder: a file given
/// the database's access list, and another renamed over it. A folder that
/// holds them is still kkt's.
const CHECK: &str = "replace-check";
/// What the file [`check`] makes at the staging folder's name holds, so
/// that a file there is removed only if kkt made it.
const PROBE_MARK: &[u8] = b"kkt upgrade check: kkt removes this file\n";
const CHECK_OVER: &str = "replace-check-new";

/// The file in a staging folder that says kkt made the folder, and what it
/// holds.
const MARK_FILE: &str = "made-by-kkt";
const FOLDER_MARK: &[u8] = b"kkt upgrade: kkt made this folder and removes it\n";
/// The files SQLite keeps beside a main file, by suffix.
const SIDECARS: [&str; 3] = [WAL, JOURNAL, SHM];
const WAL: &str = "-wal";
const JOURNAL: &str = "-journal";
const SHM: &str = "-shm";

/// How many times an upgrade has SQLite write a log into the main file, when
/// another program keeps leaving a new one.
const SETTLE_TRIES: u32 = 5;

/// The pages the write-back copies at a time, and the most SQLite keeps in
/// memory for it before it writes them to the log.
#[cfg(not(test))]
const WRITE_BACK_PAGES: i32 = 4096;
#[cfg(not(test))]
const WRITE_BACK_CACHE_PAGES: i64 = 4096;
/// Small enough that the write-back of a small test database is in the log,
/// uncommitted, at [`Point::WritingBack`].
#[cfg(test)]
const WRITE_BACK_PAGES: i32 = 2;
#[cfg(test)]
const WRITE_BACK_CACHE_PAGES: i64 = 1;

/// A step of a staged upgrade that failed before the upgraded copy was
/// written back into the original.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpgradeStep {
    /// Making sure the upgraded copy could be written into the database.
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
    /// An interrupted upgrade's log could not be written into the database,
    /// because another program has it open.
    #[error(
        "another program has {} open, so the log an interrupted upgrade left beside it cannot be written into it yet; stop the programs that use the database, then start again",
        .0.display()
    )]
    LogKept(PathBuf),
    /// What was just made for the copy might be open to others.
    #[error("could not keep others out of {}: {source}", path.display())]
    NotPrivate {
        path: PathBuf,
        #[source]
        source: AccessError,
    },
    /// The database, or its folder, is marked so that nobody may change
    /// it.
    #[error(
        "{} is marked immutable or append-only, so the upgrade cannot be written into it; clear the flag (chflags on macOS, chattr on Linux), upgrade, then set it again",
        .0.display()
    )]
    Fixed(PathBuf),
    /// The database's permissions or access list, or its folder's, do not
    /// let this process write to it, or make and remove the copy beside it.
    #[error(transparent)]
    NotReplaceable(Box<NotReplaceable>),
    /// A file or folder this process made cannot be removed, and each open
    /// stops until it is.
    #[error(transparent)]
    Stuck(Box<Stuck>),
    /// The database's folder does not let this process make a file there.
    #[error(transparent)]
    FolderRefused(Box<FolderRefused>),
    /// Something kkt did not make has the staging folder's name.
    #[error(transparent)]
    InTheWay(InTheWay),
    /// A folder at the staging folder's name holds what kkt did not make.
    #[error(transparent)]
    FolderInTheWay(Box<FolderInTheWay>),
    /// The copy would be open to others than the database at `path` is.
    /// An upgrade no longer copies access onto a file, so this is not
    /// returned.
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

/// An entry of an access list that denies something.
#[derive(Debug)]
pub struct Denial {
    /// The file or folder whose list has it.
    pub path: PathBuf,
    /// As the system prints it and `chmod -a` takes it, such as
    /// `everyone deny delete`.
    pub entry: String,
    /// What it forbids, where the system's words are a file's for what a
    /// folder means otherwise, such as `write` for adding files.
    pub meaning: Option<String>,
}

/// The entries that deny something on each of `paths`.
fn denials(paths: &[&Path]) -> Vec<Denial> {
    paths
        .iter()
        .flat_map(|path| {
            let folder = path.is_dir();
            access::denials(path).into_iter().map(move |entry| Denial {
                path: path.to_path_buf(),
                meaning: folder.then(|| in_a_folder(&entry)).flatten(),
                entry,
            })
        })
        .collect()
}

/// What an entry such as `everyone deny write,delete_child` forbids on a
/// folder, where macOS prints a file's word for the same permission:
/// `write` is adding files, `append` adding folders, `read` listing it and
/// `execute` searching it.
fn in_a_folder(entry: &str) -> Option<String> {
    let what = entry.rsplit(' ').next()?;
    let meant: Vec<&str> = what
        .split(',')
        .filter_map(|word| match word {
            "write" => Some("add files"),
            "append" => Some("add folders"),
            "read" => Some("list what is in it"),
            "execute" => Some("look up what is in it"),
            _ => None,
        })
        .collect();
    (!meant.is_empty()).then(|| format!("for a folder, kkt may not {}", meant.join(" or ")))
}

/// The commands that show a file's permissions and access list.
const LOOK: &str = if cfg!(target_os = "macos") {
    "ls -led"
} else {
    "ls -ld, and getfacl"
};

/// What may be stopping kkt, said for a person.
fn what_denies(denials: &[Denial], look_at: &Path) -> String {
    if denials.is_empty() {
        return format!(
            "look at the permissions and access list (ACL) of {} ({LOOK})",
            look_at.display()
        );
    }
    let entries: Vec<String> = denials
        .iter()
        .map(|d| {
            let meaning = d
                .meaning
                .as_ref()
                .map(|m| format!(" ({m})"))
                .unwrap_or_default();
            format!(
                "the access list (ACL) of {} has \"{}\"{meaning}",
                d.path.display(),
                d.entry
            )
        })
        .collect();
    format!("{}; chmod -a removes an entry", entries.join(", and "))
}

/// Why the database could not be written to, or the upgraded copy made and
/// removed beside it.
#[derive(Debug, thiserror::Error)]
#[error(
    "kkt could not write to {} and make and remove its upgraded copy beside it, which an upgrade must do: {source}; {}; change that, upgrade, then change it back",
    path.display(), what_denies(denials, folder)
)]
pub struct NotReplaceable {
    /// The database.
    pub path: PathBuf,
    /// Its folder.
    pub folder: PathBuf,
    /// The entries on either that deny something.
    pub denials: Vec<Denial>,
    #[source]
    pub source: io::Error,
}

/// What could not be removed or read, and what may stop it.
#[derive(Debug, thiserror::Error)]
#[error(
    "could not {action} {}, which an upgrade made: {source}; {}; with kkt stopped, change that, or remove {} by hand",
    path.display(), what_denies(denials, look_at), path.display()
)]
pub struct Stuck {
    /// `remove`, or `read` for the staging folder.
    pub action: &'static str,
    pub path: PathBuf,
    /// Whose permissions decide it: the folder it is in, or the staging
    /// folder itself for a read.
    pub look_at: PathBuf,
    /// The entries on that one that deny something.
    pub denials: Vec<Denial>,
    #[source]
    pub source: io::Error,
}

/// A file at the staging folder's name that kkt did not make.
#[derive(Debug, thiserror::Error)]
#[error(
    "{} is in the way of kkt's upgrade, and kkt did not make it, so it leaves it there; move it elsewhere, then start kkt again",
    .0.display()
)]
pub struct InTheWay(pub PathBuf);

/// A folder at the staging folder's name that kkt did not make, as it has
/// no mark of kkt's, or that holds something kkt did not make.
#[derive(Debug, thiserror::Error)]
#[error(
    "{}, so kkt leaves the folder as it is; move {} elsewhere, then start kkt again",
    match holds {
        None => format!(
            "{} is in the way of kkt's upgrade, and kkt cannot tell whether it made it: it has no mark of kkt's, as when a start is killed while making it",
            path.display()
        ),
        Some(entry) => format!("{} holds {}, which kkt did not make", path.display(), entry.display()),
    },
    path.display()
)]
pub struct FolderInTheWay {
    /// The folder.
    pub path: PathBuf,
    /// The first entry in it that is not kkt's, or `None` if the folder has
    /// no mark of kkt's.
    pub holds: Option<PathBuf>,
}

/// A file kkt must make beside the database that its folder refuses.
#[derive(Debug, thiserror::Error)]
#[error(
    "could not make {}: {source}; kkt must be able to make and remove files in {}, the database's folder; {}",
    path.display(), folder.display(), what_denies(denials, folder)
)]
pub struct FolderRefused {
    pub path: PathBuf,
    pub folder: PathBuf,
    /// The entries on the folder that deny something.
    pub denials: Vec<Denial>,
    #[source]
    pub source: io::Error,
}

impl StepError {
    /// Making `path` beside the database failed: if permission was
    /// refused, its folder does not let kkt make files there.
    pub(crate) fn making(path: &Path, source: io::Error) -> StepError {
        if source.kind() != ErrorKind::PermissionDenied {
            return StepError::file("make", path, source);
        }
        let folder = folder(path).to_path_buf();
        StepError::FolderRefused(Box::new(FolderRefused {
            path: path.to_path_buf(),
            denials: denials(&[&folder]),
            folder,
            source,
        }))
    }
}

/// An extended attribute of the database, such as a label, that the
/// upgraded file does not have. The upgrade is written into the same file,
/// which keeps every attribute, so none is returned.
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
        "the database was upgraded, but finishing the upgrade failed: {0}; each start tries to finish it first, and stops until it succeeds"
    )]
    Upgraded(#[source] StepError),
    /// As [`UpgradeError::Upgraded`], and the new file lacks extended
    /// attributes the old one had ([`UpgradeError::not_kept`]).
    #[error(
        "the database was upgraded, but finishing the upgrade failed: {source}; each start tries to finish it first, and stops until it succeeds"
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
    /// The original's header says WAL mode, with nothing else changed.
    InWal,
    /// Part of the copy is in the original's log, uncommitted.
    WritingBack,
    /// The write-back is committed in the original's log, and not yet
    /// written into its main file.
    Committed,
    /// The write-back is in the original's main file; the folder is still
    /// there.
    WrittenBack,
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

/// How a folder at the staging name is known to be kkt's.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Known {
    /// This process made it.
    Made,
    /// Only by its mark, which must be there before anything is changed.
    ByMark,
}

fn remove_staging(db: &Path, known: Known) -> Result<(), StepError> {
    let staging = staging_path(db);
    // Missing when making it was what failed.
    let Some(made) = if_present(std::fs::symlink_metadata(&staging))
        .map_err(|e| StepError::file("look at", &staging, e))?
    else {
        return Ok(());
    };
    if made.is_dir() {
        let in_the_way = |holds| {
            StepError::FolderInTheWay(Box::new(FolderInTheWay {
                path: staging.clone(),
                holds,
            }))
        };
        if known == Known::ByMark && !is_marked(&staging)? {
            return Err(in_the_way(None));
        }
        // So that no list it was given keeps it from being read.
        let allowed = access::let_owner_remove(&staging);
        let unreadable = |source| stuck("read", &staging, &staging, &allowed, source);
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(&staging).map_err(unreadable)? {
            entries.push(entry.map_err(unreadable)?.path());
        }
        // Nothing is removed unless all of it is kkt's.
        for entry in &entries {
            if !is_own(entry)? {
                return Err(in_the_way(Some(entry.clone())));
            }
        }
        // The mark goes last, so that a folder it has gone from is empty.
        let mark = staging.join(MARK_FILE);
        for entry in entries.iter().filter(|entry| **entry != mark) {
            remove_own(entry, &staging, remove_file)?;
        }
        remove_own(&mark, &staging, remove_file)?;
        remove_own(&staging, folder(db), remove_dir)?;
    } else if is_probe(&staging, &made)? {
        remove_own(&staging, folder(db), remove_file)?;
    } else {
        return Err(StepError::InTheWay(InTheWay(staging)));
    }
    sync_folder(folder(db))
}

/// Whether the staging folder holds kkt's mark, which is read without
/// changing anything. A mark that permission keeps from being read is
/// named, with the folder's permissions to look at.
fn is_marked(staging: &Path) -> Result<bool, StepError> {
    let mark = staging.join(MARK_FILE);
    let unreadable = |source| stuck("read", &mark, staging, &Ok(()), source);
    let Some(found) = if_present(std::fs::symlink_metadata(&mark)).map_err(unreadable)? else {
        return Ok(false);
    };
    if !found.is_file() || found.len() != FOLDER_MARK.len() as u64 {
        return Ok(false);
    }
    Ok(std::fs::read(&mark).map_err(unreadable)? == FOLDER_MARK)
}

/// The names kkt makes in the staging folder: its mark, the copy, the
/// files SQLite keeps beside it and the guard an open of it takes, and
/// what an earlier version's check made.
fn own_names() -> impl Iterator<Item = String> {
    let copies = [""]
        .into_iter()
        .chain(SIDECARS)
        .chain([crate::guard::GUARD])
        .map(|suffix| format!("{COPY}{suffix}"));
    copies.chain([MARK_FILE, CHECK, CHECK_OVER].map(str::to_owned))
}

/// Whether `entry`, in the staging folder, is a file of a name kkt makes
/// there.
fn is_own(entry: &Path) -> Result<bool, StepError> {
    let named = entry
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| own_names().any(|own| own == name));
    if !named {
        return Ok(false);
    }
    let found =
        std::fs::symlink_metadata(entry).map_err(|e| StepError::file("look at", entry, e))?;
    Ok(found.is_file())
}

/// Whether `path`, which is not a folder, is the file [`check`] makes.
fn is_probe(path: &Path, made: &std::fs::Metadata) -> Result<bool, StepError> {
    if !made.is_file() || made.len() != PROBE_MARK.len() as u64 {
        return Ok(false);
    }
    let held = std::fs::read(path).map_err(|e| StepError::file("read", path, e))?;
    Ok(held == PROBE_MARK)
}

/// `path` could not be removed or read, which the permissions of `look_at`
/// decide. A failure to let its owner remove it says why, if permission
/// was refused.
fn stuck(
    action: &'static str,
    path: &Path,
    look_at: &Path,
    allowed: &io::Result<()>,
    source: io::Error,
) -> StepError {
    let source = match allowed {
        Err(e) if source.kind() == ErrorKind::PermissionDenied => {
            io::Error::new(e.kind(), e.to_string())
        }
        _ => source,
    };
    StepError::Stuck(Box::new(Stuck {
        action,
        path: path.to_path_buf(),
        look_at: look_at.to_path_buf(),
        denials: denials(&[look_at]),
        source,
    }))
}

/// Removes `path`, a file or folder this process made in `folder`, with
/// `remove`, once nothing on it can stop that. Missing is fine.
fn remove_own(
    path: &Path,
    folder: &Path,
    remove: fn(&Path) -> io::Result<()>,
) -> Result<(), StepError> {
    let allowed = access::let_owner_remove(path);
    if_present(remove(path))
        .map(drop)
        .map_err(|source| stuck("remove", path, folder, &allowed, source))
}

fn remove_file(path: &Path) -> io::Result<()> {
    std::fs::remove_file(path)
}

fn remove_dir(path: &Path) -> io::Result<()> {
    std::fs::remove_dir(path)
}

/// Refuses, before anything is made, an upgrade of the database `locked`
/// holds that could not be finished: one marked so that nobody may change
/// it or its folder, or one whose folder does not let kkt make and remove
/// the staging folder. It uses only the staging folder's name, which is
/// kkt's: a file of that name is made in the database's folder and
/// removed, then the folder itself is made, marked and removed. The next
/// upgrade on `locked` does not check again.
pub(crate) fn check(locked: &Locked) -> Result<(), UpgradeError> {
    check_replaceable(&locked.db)?;
    locked.checked.store(true, Ordering::Relaxed);
    Ok(())
}

fn check_replaceable(db: &Path) -> Result<(), UpgradeError> {
    check_at(db, &mut |_| Ok(()))
}

/// Where in the check a test may fail it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckPoint {
    /// The file at the staging name is made, and its mark not written.
    Probe,
    /// The staging folder is made, and not yet only its owner's.
    Folder,
    /// A failed check, before it gives the folder it made mode 0700 to
    /// remove what is in it.
    Entering,
}

/// What the check has made at the staging folder's name, which it removes
/// whatever it holds if the check fails.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Made {
    Nothing,
    Probe,
    Folder,
}

fn check_at(
    db: &Path,
    at: &mut dyn FnMut(CheckPoint) -> io::Result<()>,
) -> Result<(), UpgradeError> {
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
    // The write-back writes into the file itself. This is the one
    // descriptor opened for writing before SQLite's locks are taken.
    OpenOptions::new()
        .write(true)
        .open(db)
        .map_err(refused_by_access(db, "open", db.to_path_buf()))
        .map_err(refused)?;
    let mut made = Made::Nothing;
    let tried = try_staging(db, &mut made, at);
    // Something already at the name is not this check's to remove.
    let staging = staging_path(db);
    let cleared = match made {
        Made::Nothing => Ok(()),
        Made::Probe => {
            remove_own(&staging, folder(db), remove_file).and_then(|()| sync_folder(folder(db)))
        }
        Made::Folder => remove_made_folder(db, at),
    };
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

/// Removes the staging folder the check made. It is empty when making it
/// ready is what failed, and then goes whatever its mode; otherwise it is
/// given mode 0700 so that what is in it can be removed.
fn remove_made_folder(
    db: &Path,
    at: &mut dyn FnMut(CheckPoint) -> io::Result<()>,
) -> Result<(), StepError> {
    let staging = staging_path(db);
    // Failing here only means it holds something, which the rest handles.
    if std::fs::remove_dir(&staging).is_ok() {
        return sync_folder(folder(db));
    }
    let entered = at(CheckPoint::Entering)
        .map_err(|e| StepError::file("change", &staging, e))
        .and_then(|()| only_the_owner_may_enter(&staging));
    // If removing fails too, a mode that could not be given is the cause.
    remove_staging(db, Known::Made).map_err(|left| entered.err().unwrap_or(left))
}

/// Sets `made` as soon as it has made something at the staging folder's
/// name.
fn try_staging(
    db: &Path,
    made: &mut Made,
    at: &mut dyn FnMut(CheckPoint) -> io::Result<()>,
) -> Result<(), StepError> {
    let refused = |action, path: PathBuf| refused_by_access(db, action, path);
    let staging = staging_path(db);
    // The folder takes a new file, and lets one with no list of its own go.
    let mut probe = private_file(&staging).map_err(refused("make", staging.clone()))?;
    *made = Made::Probe;
    at(CheckPoint::Probe)
        .and_then(|()| probe.write_all(PROBE_MARK))
        .map_err(|e| StepError::file("write", &staging, e))?;
    drop(probe);
    #[cfg(feature = "testing")]
    crate::testing::pause_after_check_file();
    access::clear_list(&staging).map_err(|e| StepError::file("change", &staging, e))?;
    std::fs::remove_file(&staging).map_err(refused("remove", staging.clone()))?;
    *made = Made::Nothing;
    make_folder(&staging)?;
    *made = Made::Folder;
    at(CheckPoint::Folder).map_err(|e| StepError::file("open", &staging, e))?;
    secure_folder(&staging)?;
    mark_folder(&staging)
}

/// Turns a failure to `action` `path`, as the upgrade will when it makes
/// and removes its copy beside `db`, into the refusal it is if permission
/// was refused.
fn refused_by_access(
    db: &Path,
    action: &'static str,
    path: PathBuf,
) -> impl FnOnce(io::Error) -> StepError {
    move |source| match source.kind() {
        ErrorKind::PermissionDenied => StepError::NotReplaceable(Box::new(NotReplaceable {
            path: db.to_path_buf(),
            folder: folder(db).to_path_buf(),
            denials: denials(&[db, folder(db)]),
            source,
        })),
        _ => StepError::file(action, &path, source),
    }
}

/// Clears away an upgrade of `db` that was left unfinished, if there is one.
/// The caller holds the guard exclusive.
///
/// An upgrade stopped while it wrote its copy back left the write-back's
/// log beside the database. SQLite writes what it committed into the main
/// file and drops the rest, as any program that opens the database does,
/// before the folder goes: the folder is what says to come back. While
/// another program has the database open and the log cannot be written,
/// the folder stays and this fails, so each open stops until it is.
pub(crate) fn recover(db: &Path) -> Result<(), StepError> {
    if unfinished(db)? {
        if is_kkts_folder(db)? && holds_log(db)? {
            write_log_into_main(db, &mut |_| Ok(()))?;
            // Another program has the database open, and the log may hold
            // the write-back: the folder stays until the log is written.
            if holds_log(db)? {
                return Err(StepError::LogKept(db.to_path_buf()));
            }
        }
        remove_staging(db, Known::ByMark)?;
    }
    Ok(())
}

/// Whether the staging folder is there, a folder, and marked as kkt's.
fn is_kkts_folder(db: &Path) -> Result<bool, StepError> {
    let staging = staging_path(db);
    let is_folder = if_present(std::fs::symlink_metadata(&staging))
        .map_err(|e| StepError::file("look at", &staging, e))?
        .is_some_and(|found| found.is_dir());
    Ok(is_folder && is_marked(&staging)?)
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
    recover(&db).map_err(|e| match e {
        // Nothing of an upgrade is left; something else is in its way.
        StepError::InTheWay(_) | StepError::FolderInTheWay(_) => UpgradeError::NotStarted(e),
        e => UpgradeError::Unfinished(e),
    })?;
    Ok(Locked {
        db,
        checked: AtomicBool::new(false),
        _guard: guard,
    })
}

/// Steps 2 to 7: upgrades the database with `work`, which is given the path
/// of a copy and must have closed it when it returns. On an error, what the
/// error says of the original holds. Returns the attributes of the original
/// the upgraded file does not have: none, since it is the same file.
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
    // A check made for this upgrade is used once.
    if !locked.checked.swap(false, Ordering::Relaxed) {
        check_replaceable(db)?;
    }
    let original = settle(db, at)?;

    let mut made = false;
    let copy = staging_path(db).join(COPY);
    let written = stage(db, &original, work, at, &mut made)
        .and_then(|()| write_back(db, &original, &copy, at).map_err(|e| (UpgradeStep::Publish, e)));
    // If the write-back opened the database, closing its connection ended
    // these locks already, as closing any descriptor for the file does.
    drop(original);
    let finished = match written {
        Ok(finished) => finished,
        Err((step, source)) => {
            // Only what this upgrade made is its to remove.
            let cleared = match made {
                true => remove_staging(db, Known::Made),
                false => Ok(()),
            };
            return Err(match cleared {
                Ok(()) => UpgradeError::NotChanged { step, source },
                Err(left) => UpgradeError::NotCleared { step, source, left },
            });
        }
    };
    let finished = finished
        .and_then(|()| at(Point::WrittenBack))
        .and_then(|()| remove_staging(db, Known::Made));
    after_publishing(finished, Vec::new())
}

/// The upgrade's answer once the copy is committed into the original: what
/// the upgraded file lacks is said whether or not the rest succeeded.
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

/// Steps 3 to 5.
fn stage(
    db: &Path,
    original: &File,
    work: impl FnOnce(&Path) -> Result<(), DbError>,
    at: At,
    made: &mut bool,
) -> Result<(), (UpgradeStep, StepError)> {
    let copy = staging_path(db).join(COPY);
    let during = |step| move |e| (step, e);

    copy_original(db, original, &copy, made)
        .and_then(|()| at(Point::Copied))
        .map_err(during(UpgradeStep::Copy))?;

    // `work` may have opened the copy as any database is opened, in WAL
    // mode, so it is switched back after.
    use_rollback_journal(&copy)
        .and_then(|()| Ok(work(&copy)?))
        .and_then(|()| use_rollback_journal(&copy))
        .and_then(|()| at(Point::Upgraded))
        .map_err(during(UpgradeStep::Upgrade))?;

    finish(&copy)
        .and_then(|()| at(Point::Synced))
        .map_err(during(UpgradeStep::Sync))
}

/// Copies the original into a new staging folder, setting `made` once it
/// has made the folder.
fn copy_original(
    db: &Path,
    original: &File,
    copy: &Path,
    made: &mut bool,
) -> Result<(), StepError> {
    let staging = staging_path(db);
    make_folder(&staging)?;
    *made = true;
    secure_folder(&staging)?;
    mark_folder(&staging)?;
    let mut to = new_private_file(copy)?;
    let mut from = original;
    from.seek(SeekFrom::Start(0))
        .and_then(|_| io::copy(&mut from, &mut to))
        .map_err(|e| StepError::file("copy", db, e))?;
    Ok(())
}

/// Makes the staging folder.
fn make_folder(staging: &Path) -> Result<(), StepError> {
    let mut folder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut folder, 0o700);
    folder
        .create(staging)
        .map_err(|e| StepError::file("make", staging, e))
}

/// Makes the staging folder, just made, one only its owner can use,
/// whatever the process's umask took away.
fn secure_folder(staging: &Path) -> Result<(), StepError> {
    only_the_owner_may_enter(staging)?;
    #[cfg(unix)]
    File::open(staging)
        .map_err(|e| StepError::file("open", staging, e))
        .and_then(|folder| only_the_owner(&folder, staging))?;
    Ok(())
}

/// Gives the staging folder mode 0700, by its path, so that it can be
/// opened and read even when it was made with less.
fn only_the_owner_may_enter(staging: &Path) -> Result<(), StepError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(staging, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| StepError::file("change", staging, e))?;
    }
    Ok(())
}

/// Puts kkt's mark in the staging folder, just made and secured, before
/// anything else: only a folder that holds it is removed by a later open.
fn mark_folder(staging: &Path) -> Result<(), StepError> {
    let mark = staging.join(MARK_FILE);
    let mut file = new_private_file(&mark)?;
    file.write_all(FOLDER_MARK)
        .and_then(|()| file.sync_all())
        .map_err(|e| StepError::file("write", &mark, e))
}

/// Makes a file in the staging folder, which only its owner can use.
fn new_private_file(path: &Path) -> Result<File, StepError> {
    let file = private_file(path).map_err(|e| StepError::file("make", path, e))?;
    only_the_owner(&file, path)?;
    Ok(file)
}

/// A new file at `path` that only its owner may read or write.
fn private_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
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

/// Step 5: the copy, closed by the upgrade with nothing beside it, is
/// synced.
fn finish(copy: &Path) -> Result<(), StepError> {
    for suffix in SIDECARS {
        let left = beside(copy, suffix);
        if exists(&left)? {
            return Err(StepError::CopyInUse(left));
        }
    }
    File::open(copy)
        .and_then(|file| file.sync_all())
        .map_err(|e| StepError::file("sync", copy, e))
}

/// Step 6: writes the upgraded copy into the database at `db`, as one
/// transaction of SQLite's in WAL mode, so that until its commit the main
/// file is untouched and SQLite reads past the log.
///
/// The connection to the database takes no locks (SQLite's `unix-none`):
/// the upgrade's own, taken by [`settle`], keep every other program out
/// until it closes, when the new database is in the main file and its log
/// is gone. It holds the log's index in its own memory (exclusive locking
/// mode), so that it makes no `-shm` beside the database.
///
/// A database in a rollback journal mode is put in WAL mode first by
/// [`into_wal`], through `original`, the upgrade's own descriptor for it.
///
/// An error here means the commit was not made. Once it is, what is left
/// is returned for the caller to finish: the database is upgraded whether
/// that succeeds or not.
fn write_back(
    db: &Path,
    original: &File,
    copy: &Path,
    at: At,
) -> Result<Result<(), StepError>, StepError> {
    // Read from the path, so that no descriptor for the file is opened.
    let permissions = std::fs::metadata(db)
        .map_err(|e| StepError::file("look at", db, e))?
        .permissions();
    into_wal(db, original)?;
    at(Point::InWal)?;
    let mut into = Connection::open_with_flags_and_vfs(
        db,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        c"unix-none",
    )
    .map_err(sqlite_failed)?;
    into.pragma_update(None, "locking_mode", "EXCLUSIVE")
        .map_err(sqlite_failed)?;
    let mode: String = into
        .pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))
        .map_err(sqlite_failed)?;
    if mode != "wal" {
        return Err(StepError::Database(DbError::Backend(format!(
            "{} could not be put in WAL mode for the write-back; it is in {mode} mode",
            db.display()
        ))));
    }
    for (pragma, value) in [
        ("wal_autocheckpoint", 0),
        ("cache_size", WRITE_BACK_CACHE_PAGES),
    ] {
        into.pragma_update(None, pragma, value)
            .map_err(sqlite_failed)?;
    }
    into.pragma_update(None, "synchronous", "FULL")
        .map_err(sqlite_failed)?;
    let from = Connection::open_with_flags(
        copy,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(sqlite_failed)?;
    {
        let backup = rusqlite::backup::Backup::new(&from, &mut into).map_err(sqlite_failed)?;
        let mut first = true;
        loop {
            match backup.step(WRITE_BACK_PAGES).map_err(sqlite_failed)? {
                rusqlite::backup::StepResult::Done => break,
                rusqlite::backup::StepResult::More => {
                    if std::mem::take(&mut first) {
                        at(Point::WritingBack)?;
                    }
                }
                // Nothing else can hold these files: the copy is this
                // process's own, and the database's connection takes no
                // locks.
                busy => {
                    return Err(StepError::Database(DbError::Backend(format!(
                        "the write-back of {} was refused ({busy:?})",
                        db.display()
                    ))));
                }
            }
        }
    }
    drop(from);
    // The copy is no longer needed, and its space can go before the log's
    // pages are written into the main file.
    Ok(at(Point::Committed)
        .and_then(|()| remove(copy))
        .and_then(|()| checkpoint(into))
        .and_then(|()| keep_mode(db, &permissions)))
}

/// The two bytes of a database's header that say its journal mode: 1 and 1
/// for a rollback journal, 2 and 2 for WAL (SQLite's file format, "File
/// format version numbers").
const JOURNAL_MODE_AT: u64 = 18;
const ROLLBACK: [u8; 2] = [1, 1];
const WAL_MODE: [u8; 2] = [2, 2];

/// Puts the database in WAL mode, if it is in a rollback journal mode, by
/// writing those two bytes in one write and syncing it. SQLite's own switch
/// commits the same change through a rollback journal, which a program
/// killed before it removes the journal leaves hot: a read-only open, as
/// kkt 2.0.0 checks a database with, then refuses the database. Here the
/// file is the old database in one mode or the other, with nothing beside
/// it, at every moment. Nothing else has the file open: SQLite's locks are
/// held, and no log is beside it.
fn into_wal(db: &Path, original: &File) -> Result<(), StepError> {
    let failed = |e| StepError::file("put in WAL mode", db, e);
    let mut file = original;
    let mut mode = [0; 2];
    file.seek(SeekFrom::Start(JOURNAL_MODE_AT))
        .and_then(|_| file.read_exact(&mut mode))
        .map_err(failed)?;
    match mode {
        WAL_MODE => Ok(()),
        ROLLBACK => file
            .seek(SeekFrom::Start(JOURNAL_MODE_AT))
            .and_then(|_| file.write_all(&WAL_MODE))
            .and_then(|()| file.sync_data())
            .map_err(failed),
        other => Err(StepError::Database(DbError::Backend(format!(
            "{} does not say a journal mode SQLite knows ({other:?})",
            db.display()
        )))),
    }
}

/// Gives the database back the mode it had, if writing to it took some
/// away: a write by a process that is not the system's administrator
/// clears the set-user-ID bit, and the set-group-ID bit with group execute.
/// An upgrade killed in its checkpoint loses them, as the documentation
/// says: nothing records the old mode for the next open.
fn keep_mode(db: &Path, was: &std::fs::Permissions) -> Result<(), StepError> {
    let now = std::fs::metadata(db).map_err(|e| StepError::file("look at", db, e))?;
    if now.permissions() == *was {
        return Ok(());
    }
    std::fs::set_permissions(db, was.clone())
        .map_err(|e| StepError::file("set the permissions of", db, e))
}

/// Writes the whole log into the main file and closes the connection, which
/// removes the log.
fn checkpoint(into: Connection) -> Result<(), StepError> {
    let busy: i64 = into
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))
        .map_err(sqlite_failed)?;
    if busy != 0 {
        return Err(StepError::Database(DbError::Backend(
            "the upgraded database's log could not be written into it".into(),
        )));
    }
    into.close().map_err(|(_, e)| sqlite_failed(e))
}
