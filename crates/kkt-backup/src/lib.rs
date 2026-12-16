//! Backups, as a contract: layouts, names, file modes and pruning choices,
//! worked out from the time and source paths the caller supplies, and
//! [`Backups`], writing a layout into a folder and pruning old backups
//! there. kkt-backup-os implements [`Backups`] on disk. It also decides
//! which server a backup acts on ([`backup_of`], from where the caller
//! says this machine's server is), which key files a local backup holds
//! ([`backup_keys`]), and where backups go ([`upgrade_backup_folder`],
//! [`service_backup_folder`]). [`UnfinishedBackups`] decides
//! what becomes of the backups of upgrades that did not finish.

mod error;
mod folders;
mod keys;
mod settings;
mod source;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod unfinished;

pub use error::{BackupError, BackupOfError, FileAction, FolderError, InspectError};
pub use folders::{service_backup_folder, upgrade_backup_folder};
pub use keys::{AccessKeyFrom, BackupKeys, FileThere, backup_keys};
pub use settings::{Problem, Settings};
pub use source::{BackupOf, ServerHere, backup_of};
pub use unfinished::{Tidied, UnfinishedBackups};

use kkt_clock::Time;
use std::path::{Path, PathBuf};

/// The about file's line recording the highest message ID in the copied
/// database, as [`Backups::record_highest`] writes it.
pub fn highest_line(highest: i64) -> String {
    format!("highest message ID: {highest}\n")
}

/// Where backups are written and pruned.
pub trait Backups {
    /// Writes `layout` into `folder`, making the folder if needed: its mark,
    /// if it has one, then the database, then the other copies, then the about file, under
    /// the layout's partial name, renamed to its name only when complete.
    /// Refuses if a backup of that name is already there; a failed write
    /// leaves no partial folder. Returns the backup written.
    fn write(&self, folder: &Path, layout: &Layout<'_>) -> Result<PathBuf, BackupError>;
    /// Adds the [`highest_line`] for `highest` to the about file of the
    /// finished backup at `backup`, which the caller read from its copied
    /// database. The backup itself is already complete without it.
    fn record_highest(&self, backup: &Path, highest: i64) -> Result<(), BackupError>;
    /// Finished backup directories in name order. A missing folder is empty.
    fn finished(&self, folder: &Path) -> Result<Vec<PathBuf>, BackupError>;
    /// Whether the finished backup at `backup` still has the mark of an
    /// upgrade that has not succeeded ([`UNFINISHED_FILE`]), so that it may
    /// yet be removed. One that is not there is an error.
    fn awaits_upgrade(&self, backup: &Path) -> Result<bool, BackupError>;
    /// Removes the backups in `folder` that [`old_names`] picks to go,
    /// keeping the newest `keep`. One that [awaits its
    /// upgrade](Backups::awaits_upgrade) is neither counted nor removed. A
    /// missing folder has no backups. Returns the backups removed, oldest
    /// first.
    fn prune(&self, folder: &Path, keep: usize) -> Result<Vec<PathBuf>, BackupError>;
}

/// The database's name within a backup folder.
pub const DATABASE_FILE: &str = "kashkeshet.db";
const CONFIG_FILE: &str = "config.toml";
const ACCESS_KEY_FILE: &str = "access-key";
const WEB_KEY_FILE: &str = "web-key";
const ADMIN_KEY_FILE: &str = "admin-key";
const ADMIN_NAME_FILE: &str = "admin-key.name";
/// The about file's name within a backup folder.
pub const ABOUT_FILE: &str = "about.txt";
/// The name of the mark within the backup of an upgrade that has not
/// succeeded. It holds the database's path and nothing else.
pub const UNFINISHED_FILE: &str = "upgrade-unfinished";
const PREFIX: &str = "kkt-";
const PARTIAL: &str = ".partial";
const FOLDER_MODE: u32 = 0o700;
const PRIVATE_FILE_MODE: u32 = 0o600;

/// The database and optional config and key files to include.
pub struct Contents<'a> {
    pub database: &'a Path,
    pub config: Option<&'a Path>,
    pub access_key: Option<&'a Path>,
    pub web_key: Option<&'a Path>,
    pub admin_key: Option<&'a Path>,
    /// The name tied to the admin key, if it has one.
    pub admin_name: Option<&'a Path>,
}

/// A backup's name, sorting by time and recording its writer's version.
pub fn name(at: Time, version: &str) -> String {
    format!("{PREFIX}{}-v{version}", at.to_compact_millis_text())
}

fn is_backup(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(PREFIX) else {
        return false;
    };
    let Some((time, version)) = rest.split_once("-v") else {
        return false;
    };
    !version.is_empty() && !name.ends_with(PARTIAL) && Time::is_compact_millis_text(time)
}

/// Whether `name` is the partial name of a backup.
fn is_partial(name: &str) -> bool {
    name.strip_suffix(PARTIAL).is_some_and(is_backup)
}

/// The partial name of the finished backup named `name`.
pub fn partial_name(name: &str) -> String {
    format!("{name}{PARTIAL}")
}

/// One source file and its name and privacy within a backup.
pub struct FileCopy<'a> {
    pub source: &'a Path,
    pub name: &'static str,
    pub private: bool,
}

/// An immutable backup layout. Only `layout` constructs it, so its modes
/// and filenames always follow the backup rules.
pub struct Layout<'a> {
    name: String,
    partial_name: String,
    database: &'a Path,
    copies: Vec<FileCopy<'a>>,
    about: String,
    unfinished: Option<PathBuf>,
}

impl<'a> Layout<'a> {
    /// The same backup, marked as made before an upgrade of `database`, its
    /// canonical path, that has not succeeded yet.
    pub fn before_upgrade_of(self, database: PathBuf) -> Layout<'a> {
        Layout {
            unfinished: Some(database),
            ..self
        }
    }
    /// What the mark ([`UNFINISHED_FILE`]) holds, if the backup has one.
    pub fn unfinished(&self) -> Option<&Path> {
        self.unfinished.as_deref()
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn partial_name(&self) -> &str {
        &self.partial_name
    }
    pub fn database(&self) -> &Path {
        self.database
    }
    pub fn copies(&self) -> &[FileCopy<'a>] {
        &self.copies
    }
    pub fn about(&self) -> &str {
        &self.about
    }
    pub fn about_file(&self) -> &'static str {
        ABOUT_FILE
    }
    pub fn folder_mode(&self) -> u32 {
        FOLDER_MODE
    }
    pub fn private_file_mode(&self) -> u32 {
        PRIVATE_FILE_MODE
    }
}

/// The names, copies, metadata and privacy for a backup, without reading
/// or writing its files. The database is copied before these other files.
pub fn layout<'a>(at: Time, version: &str, contents: &Contents<'a>) -> Layout<'a> {
    let name = name(at, version);
    let copies = [
        (contents.config, CONFIG_FILE),
        (contents.access_key, ACCESS_KEY_FILE),
        (contents.web_key, WEB_KEY_FILE),
        (contents.admin_key, ADMIN_KEY_FILE),
        (contents.admin_name, ADMIN_NAME_FILE),
    ]
    .into_iter()
    .filter_map(|(source, name)| {
        source.map(|source| FileCopy {
            source,
            name,
            private: true,
        })
    })
    .collect();
    Layout {
        partial_name: partial_name(&name),
        name,
        database: contents.database,
        copies,
        about: about(at, version, contents),
        unfinished: None,
    }
}

fn about(at: Time, version: &str, contents: &Contents<'_>) -> String {
    let source = |path: Option<&Path>| match path {
        Some(path) => format!("copy of {}", path.display()),
        None => "none".to_string(),
    };
    let at_text = at.to_text();
    let mut about = format!(
        "kkt {version} backup made {at_text}\n\
         {DATABASE_FILE}: {}\n\
         {CONFIG_FILE}: {}\n\
         {ACCESS_KEY_FILE}: {}\n\
         {WEB_KEY_FILE}: {}\n",
        source(Some(contents.database)),
        source(contents.config),
        source(contents.access_key),
        source(contents.web_key),
    );
    // Named only when there is one, so backups without it read as before.
    if contents.admin_key.is_some() {
        about.push_str(&format!(
            "{ADMIN_KEY_FILE}: {}\n",
            source(contents.admin_key)
        ));
    }
    if contents.admin_name.is_some() {
        about.push_str(&format!(
            "{ADMIN_NAME_FILE}: {}\n",
            source(contents.admin_name)
        ));
    }
    about
}

/// Finished backup names to remove, oldest first. Other names are ignored.
pub fn old_names(mut names: Vec<String>, keep: usize) -> Vec<String> {
    names.retain(|name| is_backup(name));
    names.sort();
    names.truncate(names.len().saturating_sub(keep));
    names
}

/// The names of partial backups, oldest first. Other names are ignored.
pub fn partial_names(mut names: Vec<String>) -> Vec<String> {
    names.retain(|name| is_partial(name));
    names.sort();
    names
}

#[cfg(test)]
mod tests;
