//! The staged upgrade: an upgrade of a database file made on a copy, which
//! then takes the original's place.
//!
//! The steps, for a database `<db>`:
//!
//! 1. Take the guard exclusive ([`crate::guard`]), and clear away an upgrade
//!    left unfinished. Then refuse, before anything is made, a database
//!    that the upgraded copy could not take the place of ([`check`]): one
//!    another program has open, as SQLite's locks show, one with more than
//!    one name, one mounted on its own, one of another user's, or one whose
//!    owner, mode or access list a new file in its folder cannot be given.
//! 2. Make the main file the whole database. If a log beside it holds
//!    anything, SQLite opens the original, as any program would: it undoes
//!    an unfinished transaction, writes the log into the main file and
//!    removes the log. Then take SQLite's own locks on the main file
//!    ([`crate::locks`]), refusing if another program has it open, and look
//!    again for a log, since a program may have come and gone before the
//!    locks were taken.
//! 3. Copy the main file, byte for byte, into `<db>.staging/`. Only its
//!    owner can use the copy until step 5.
//! 4. Upgrade the copy, in rollback journal (DELETE) mode. Then write it
//!    again, compacted, to a new file beside it (`VACUUM INTO`), which takes
//!    its place: an upgrade leaves the space of the tables it replaced
//!    free, and this gives it back.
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
mod rename;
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
/// The compacted copy's name, until it takes the copy's place.
const COMPACT: &str = "compact.db";
/// What [`check`] makes in the staging folder: a file given the database's
/// access list, and another renamed over it.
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

/// A step of a staged upgrade that failed before the upgraded copy took the
/// original's place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpgradeStep {
    /// Making sure the upgraded copy could take the original's place.
    Check,
    Copy,
    Upgrade,
    /// Writing the upgraded copy again without its free space.
    Compact,
    Sync,
    Publish,
}

impl std::fmt::Display for UpgradeStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            UpgradeStep::Check => "checking that the upgraded file could replace the database",
            UpgradeStep::Copy => "copying the database",
            UpgradeStep::Upgrade => "upgrading the copy",
            UpgradeStep::Compact => "compacting the upgraded copy",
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
    /// The database has more than one name, and the others would keep the
    /// old file.
    #[error(
        "{} has {links} names (hard links), and an upgrade gives only this one the new database, so the others would keep the old one; remove the other names (find / -xdev -samefile {} lists them), then upgrade",
        path.display(), path.display()
    )]
    Linked { path: PathBuf, links: u64 },
    /// The database is mounted on its own, so no file can be renamed over
    /// it.
    #[error(
        "{} is mounted on its own (such as a single file mounted into a container), and an upgrade must put a new file in its place, which a mount does not allow; mount the folder that holds it instead, then upgrade",
        .0.display()
    )]
    Mounted(PathBuf),
    /// The database belongs to another user, whom the upgraded file could
    /// not be given.
    #[error(
        "{} belongs to user {owner}, and kkt runs as user {user}, so the upgraded file could not be given its owner; run kkt as the database's owner, or give the database to kkt's user, then upgrade",
        path.display()
    )]
    OtherOwner {
        path: PathBuf,
        owner: u32,
        user: u32,
    },
    /// The database's permissions or access list, or its folder's, do not
    /// let this process replace it.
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

/// Why the upgraded file could not take the database's place.
#[derive(Debug, thiserror::Error)]
#[error(
    "kkt could not replace {} with a new file, which an upgrade must do: {source}; {}; change that, upgrade, then change it back",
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
        "another program has the database open (it holds a lock on {}); stop every program that uses the database, such as another kkt, the sqlite3 command or a backup tool, then start kkt again; the database was not changed",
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
    /// The check refused the upgrade, and the guard file this upgrade made
    /// could not be removed after it.
    #[error(
        "{refusal}; the guard file the upgrade made beside the database could not be removed: {left}"
    )]
    RefusedGuardLeft {
        refusal: Box<UpgradeError>,
        left: StepError,
    },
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
            | UpgradeError::NotCleared { .. }
            | UpgradeError::RefusedGuardLeft { .. } => true,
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
    /// The compacted copy has taken the upgraded copy's place.
    Compacted,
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
/// what [`check`] makes.
fn own_names() -> impl Iterator<Item = String> {
    let copies = [""]
        .into_iter()
        .chain(SIDECARS)
        .chain([crate::guard::GUARD])
        .map(|suffix| format!("{COPY}{suffix}"));
    let compacted = [""]
        .into_iter()
        .chain(SIDECARS)
        .map(|suffix| format!("{COMPACT}{suffix}"));
    copies
        .chain(compacted)
        .chain([MARK_FILE, CHECK, CHECK_OVER].map(str::to_owned))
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

/// Refuses, before anything is made, an upgrade whose new file could not
/// take the place of the database `locked` holds: one marked so that
/// nobody may replace it or change its folder, or one whose access list,
/// or its folder's, denies it. It uses only the staging folder's name,
/// which is kkt's: a file of that name is made in the database's folder
/// and removed, as the upgrade adds its copy there and takes the
/// database's name away; then, in the staging folder, a file with the
/// database's list and another renamed over it, as the copy is renamed
/// over the database. The next upgrade on `locked` does not check again.
/// Nothing in this process may hold SQLite's locks on the database, since
/// it is opened and closed.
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
    let look = |path: &Path| {
        std::fs::metadata(path).map_err(|e| refused(StepError::file("look at", path, e)))
    };
    rename::check(db, &look(db)?, &look(folder(db))?).map_err(refused)?;
    // Open for writing, to take SQLite's locks, as the upgrade does. They
    // last until the check returns.
    let original = lock_original(db)?;
    let mut made = Made::Nothing;
    let tried = try_replacing(db, &original, &mut made, at);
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
fn try_replacing(
    db: &Path,
    original: &File,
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
    mark_folder(&staging)?;
    let (target, over) = (staging.join(CHECK), staging.join(CHECK_OVER));
    // Given the original's owner, mode and access list, as the copy is.
    let listed = new_private_file(&target)?;
    access::keep(original, &listed).map_err(|source| StepError::Access {
        path: db.to_path_buf(),
        source,
    })?;
    drop(listed);
    drop(new_private_file(&over)?);
    std::fs::rename(&over, &target).map_err(refused("rename", over.clone()))
}

/// Turns a failure to `action` `path`, as the upgrade will when it replaces
/// `db`, into the refusal it is if permission was refused.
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
pub(crate) fn recover(db: &Path) -> Result<(), StepError> {
    if unfinished(db)? {
        remove_staging(db, Known::ByMark)?;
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
    guard: Guard,
}

impl Locked {
    /// Lets the database go after a refused check, removing the guard file
    /// if this lock made it.
    pub(crate) fn refused(self) -> Result<(), StepError> {
        self.guard.remove_made()
    }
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
        guard,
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
    // A check made for this upgrade is used once.
    if !locked.checked.swap(false, Ordering::Relaxed) {
        check_replaceable(db)?;
    }
    let original = settle(db, at)?;

    let mut made = false;
    let published = stage(db, &original, work, at, &mut made).and_then(|copy| {
        std::fs::rename(staging_path(db).join(COPY), db)
            .map_err(|e| (UpgradeStep::Publish, StepError::file("replace", db, e)))?;
        Ok(copy)
    });
    // Its locks hold until the upgrade has finished.
    let (_new, not_kept) = match published {
        Ok(published) => published,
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
    let finished = at(Point::Renamed)
        .and_then(|()| sync_folder(folder(db)))
        .and_then(|()| at(Point::Published))
        .and_then(|()| remove_staging(db, Known::Made));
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
    made: &mut bool,
) -> Result<(File, Vec<AttributeNotKept>), (UpgradeStep, StepError)> {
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

    compact(&copy)
        .and_then(|()| at(Point::Compacted))
        .map_err(during(UpgradeStep::Compact))?;

    finish(db, original, &copy)
        .and_then(|finished| at(Point::Synced).map(|()| finished))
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

/// Writes `copy` again, with no free pages, to a new file beside it, and
/// renames that over it. SQLite writes the new file whole, in the copy's
/// journal mode, with no log beside it; step 5 syncs it.
fn compact(copy: &Path) -> Result<(), StepError> {
    use rusqlite::types::{ToSqlOutput, ValueRef};
    let compacted = copy.with_file_name(COMPACT);
    // SQLite takes the name as text of any bytes, as a path is on Unix.
    let name = path_bytes(&compacted);
    let conn = Connection::open_with_flags(
        copy,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(sqlite_failed)?;
    conn.execute(
        "VACUUM INTO ?1",
        [ToSqlOutput::Borrowed(ValueRef::Text(&name))],
    )
    .map_err(sqlite_failed)?;
    conn.close().map_err(|(_, e)| sqlite_failed(e))?;
    std::fs::rename(&compacted, copy).map_err(|e| StepError::file("replace", copy, e))
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_vec()
}

#[cfg(not(unix))]
fn path_bytes(path: &Path) -> Vec<u8> {
    path.to_string_lossy().into_owned().into_bytes()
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
