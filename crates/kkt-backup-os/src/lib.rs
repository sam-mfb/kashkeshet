//! Backups on disk: [`OsBackups`] implements kkt-backup's [`Backups`]
//! contract with the operating system's files, writing kkt-backup's layouts
//! and removing the old backup folders kkt-backup picks. It is given the
//! database copy, which is the program's.

use kkt_backup::{
    ABOUT_FILE, BackupError, Backups, DATABASE_FILE, FileAction, Layout, UNFINISHED_FILE,
    UnfinishedBackups, partial_name,
};
use std::error::Error;
use std::fs::{DirBuilder, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::{Path, PathBuf};

/// Backups in folders on this machine's disk, the database copied by
/// `copy_database(from, to)`, which creates its destination privately
/// (mode 0600 on Unix) and says why when it fails.
pub struct OsBackups<C> {
    copy_database: C,
}

impl<C> OsBackups<C>
where
    C: Fn(&Path, &Path) -> Result<(), CopyError>,
{
    pub const fn new(copy_database: C) -> OsBackups<C> {
        OsBackups { copy_database }
    }
}

impl<C> Backups for OsBackups<C>
where
    C: Fn(&Path, &Path) -> Result<(), CopyError>,
{
    fn write(&self, folder: &Path, layout: &Layout<'_>) -> Result<PathBuf, BackupError> {
        write(folder, layout, &self.copy_database)
    }

    fn record_highest(&self, backup: &Path, highest: i64) -> Result<(), BackupError> {
        let about = backup.join(ABOUT_FILE);
        let mut file = OpenOptions::new()
            .append(true)
            .open(&about)
            .map_err(|e| BackupError::file(FileAction::Write, &about, e))?;
        file.write_all(kkt_backup::highest_line(highest).as_bytes())
            .map_err(|e| BackupError::file(FileAction::Write, &about, e))
    }

    fn finished(&self, folder: &Path) -> Result<Vec<PathBuf>, BackupError> {
        let mut finished = Vec::new();
        for path in backup_paths(folder, 0)? {
            let entry = std::fs::symlink_metadata(&path)
                .map_err(|e| BackupError::file(FileAction::List, folder, e))?;
            if entry.is_dir() {
                finished.push(path);
            }
        }
        Ok(finished)
    }

    fn awaits_upgrade(&self, backup: &Path) -> Result<bool, BackupError> {
        Ok(mark(backup)?.is_some())
    }

    fn prune(&self, folder: &Path, keep: usize) -> Result<Vec<PathBuf>, BackupError> {
        prune(folder, keep)
    }
}

impl<C> UnfinishedBackups for OsBackups<C>
where
    C: Fn(&Path, &Path) -> Result<(), CopyError>,
{
    fn marked_partial(
        &self,
        folder: &Path,
        database: &Path,
    ) -> Result<Vec<Result<PathBuf, BackupError>>, BackupError> {
        let names = kkt_backup::partial_names(names_in(folder)?);
        Ok(marked_among(folder, names, database))
    }

    fn marked(
        &self,
        folder: &Path,
        database: &Path,
    ) -> Result<Vec<Result<PathBuf, BackupError>>, BackupError> {
        let names = kkt_backup::old_names(names_in(folder)?, 0);
        Ok(marked_among(folder, names, database))
    }

    fn same_database(&self, one: &Path, other: &Path) -> Result<bool, BackupError> {
        let (one, other) = (one.join(DATABASE_FILE), other.join(DATABASE_FILE));
        let open = |path: &Path| {
            std::fs::File::open(path)
                .map(BufReader::new)
                .map_err(|e| BackupError::file(FileAction::Read, path, e))
        };
        let (mut a, mut b) = (open(&one)?, open(&other)?);
        loop {
            let left = a
                .fill_buf()
                .map_err(|e| BackupError::file(FileAction::Read, &one, e))?;
            let right = b
                .fill_buf()
                .map_err(|e| BackupError::file(FileAction::Read, &other, e))?;
            let n = left.len().min(right.len());
            if left[..n] != right[..n] {
                return Ok(false);
            }
            if n == 0 {
                return Ok(left.len() == right.len());
            }
            a.consume(n);
            b.consume(n);
        }
    }

    fn unmark(&self, backup: &Path) -> Result<(), BackupError> {
        let mark = backup.join(UNFINISHED_FILE);
        match std::fs::remove_file(&mark) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                Err(BackupError::file(FileAction::Remove, mark, e))
            }
            _ => Ok(()),
        }
    }

    /// A finished backup takes its partial name first, so that it is never
    /// a finished one with files missing, and the mark goes last.
    fn remove_marked(&self, backup: &Path) -> Result<(), BackupError> {
        let mut partial = backup.to_path_buf();
        if let Some(name) = backup.file_name().and_then(|n| n.to_str())
            && !kkt_backup::old_names(vec![name.to_owned()], 0).is_empty()
        {
            partial = backup.with_file_name(partial_name(name));
            std::fs::rename(backup, &partial)
                .map_err(|e| BackupError::file(FileAction::Rename, backup, e))?;
        }
        let removing = |path: &Path, e| BackupError::file(FileAction::Remove, path, e);
        for name in names_in(&partial)? {
            if name != UNFINISHED_FILE {
                let path = partial.join(name);
                std::fs::remove_file(&path).map_err(|e| removing(&path, e))?;
            }
        }
        std::fs::remove_dir_all(&partial).map_err(|e| removing(&partial, e))
    }
}

/// The backups of `names` in `folder` whose mark names `database`, and an
/// error for each whose mark cannot be read.
fn marked_among(
    folder: &Path,
    names: Vec<String>,
    database: &Path,
) -> Vec<Result<PathBuf, BackupError>> {
    let named = |holds: &[u8]| holds == database.as_os_str().as_encoded_bytes();
    names
        .into_iter()
        .filter_map(|name| {
            let backup = folder.join(name);
            match mark(&backup) {
                Ok(Some(holds)) if named(&holds) => Some(Ok(backup)),
                Ok(_) => None,
                Err(e) => Some(Err(e)),
            }
        })
        .collect()
}

/// What the mark in `backup` holds, if `backup` is a folder, not a symlink
/// to one, and has a mark.
fn mark(backup: &Path) -> Result<Option<Vec<u8>>, BackupError> {
    let is_dir = std::fs::symlink_metadata(backup)
        .map_err(|e| BackupError::file(FileAction::Read, backup, e))?
        .is_dir();
    if !is_dir {
        return Ok(None);
    }
    let mark = backup.join(UNFINISHED_FILE);
    match std::fs::read(&mark) {
        Ok(holds) => Ok(Some(holds)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(BackupError::file(FileAction::Read, mark, e)),
    }
}

/// Why the database copy failed.
pub type CopyError = Box<dyn Error + Send + Sync>;

/// Writes under a private partial name, then renames when complete.
/// A failed fill removes the partial folder. The mark, if there is one, is
/// written first, then the database copied.
fn write(
    folder: &Path,
    layout: &Layout<'_>,
    copy_database: impl FnOnce(&Path, &Path) -> Result<(), CopyError>,
) -> Result<PathBuf, BackupError> {
    std::fs::create_dir_all(folder)
        .map_err(|e| BackupError::file(FileAction::Create, folder, e))?;
    let done = folder.join(layout.name());
    if done.exists() {
        return Err(BackupError::Exists { path: done });
    }
    let partial = folder.join(layout.partial_name());
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(layout.folder_mode());
    }
    builder
        .create(&partial)
        .map_err(|e| BackupError::file(FileAction::Create, &partial, e))?;
    match fill(&partial, layout, copy_database) {
        Ok(()) => std::fs::rename(&partial, &done)
            .map_err(|e| BackupError::file(FileAction::Rename, &partial, e))
            .map(|()| done),
        Err(e) => Err(match std::fs::remove_dir_all(&partial) {
            Ok(()) => e,
            Err(removing) => BackupError::NotRemoved {
                error: Box::new(e),
                partial,
                cause: removing,
            },
        }),
    }
}

fn fill(
    into: &Path,
    layout: &Layout<'_>,
    copy_database: impl FnOnce(&Path, &Path) -> Result<(), CopyError>,
) -> Result<(), BackupError> {
    if let Some(database) = layout.unfinished() {
        let mark = into.join(UNFINISHED_FILE);
        private_file(&mark, layout.private_file_mode())?
            .write_all(database.as_os_str().as_encoded_bytes())
            .map_err(|e| BackupError::file(FileAction::Write, mark, e))?;
    }
    copy_database(layout.database(), &into.join(DATABASE_FILE)).map_err(|cause| {
        BackupError::Database {
            path: layout.database().to_path_buf(),
            cause,
        }
    })?;
    for file in layout.copies() {
        let to = into.join(file.name);
        let mut source = std::fs::File::open(file.source)
            .map_err(|e| BackupError::file(FileAction::Read, file.source, e))?;
        let mut dest = private_file(&to, layout.private_file_mode())?;
        std::io::copy(&mut source, &mut dest)
            .map_err(|e| BackupError::file(FileAction::Copy, file.source, e))?;
    }
    let about = into.join(layout.about_file());
    private_file(&about, layout.private_file_mode())?
        .write_all(layout.about().as_bytes())
        .map_err(|e| BackupError::file(FileAction::Write, about, e))
}

fn private_file(to: &Path, mode: u32) -> Result<std::fs::File, BackupError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    options
        .open(to)
        .map_err(|e| BackupError::file(FileAction::Write, to, e))
}

/// Paths selected by the layout's naming and retention rules, in time order.
fn backup_paths(folder: &Path, keep: usize) -> Result<Vec<PathBuf>, BackupError> {
    Ok(kkt_backup::old_names(names_in(folder)?, keep)
        .into_iter()
        .map(|name| folder.join(name))
        .collect())
}

/// The names in `folder`; a missing folder has none.
fn names_in(folder: &Path) -> Result<Vec<String>, BackupError> {
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(BackupError::file(FileAction::List, folder, e)),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| BackupError::file(FileAction::List, folder, e))?;
        if let Some(name) = entry.file_name().to_str() {
            names.push(name.to_string());
        }
    }
    Ok(names)
}

/// Marked backups are neither counted nor removed, whichever database they
/// are for: an upgrade may be using one now, or may have left the only copy
/// of something in it.
fn prune(folder: &Path, keep: usize) -> Result<Vec<PathBuf>, BackupError> {
    let mut unmarked = Vec::new();
    for name in kkt_backup::old_names(names_in(folder)?, 0) {
        if mark(&folder.join(&name))?.is_none() {
            unmarked.push(name);
        }
    }
    let paths: Vec<_> = kkt_backup::old_names(unmarked, keep)
        .into_iter()
        .map(|name| folder.join(name))
        .collect();
    for path in &paths {
        std::fs::remove_dir_all(path)
            .map_err(|e| BackupError::file(FileAction::Remove, path, e))?;
    }
    Ok(paths)
}

#[cfg(test)]
mod tests;
