//! Opening the local database, with a backup before any upgrade, an
//! upgrade on a copy, and recovery of backups left by interrupted
//! upgrades. Retrying a failed upgrade keeps any backup still needed.
//!
//! From looking for earlier backups until the last of them is tidied, the
//! database is locked: a second start is refused before it makes or removes
//! anything, and no mark comes off under a start that counts on it.

use super::{self as database, Locked, PendingError, PendingUpgrade};
use crate::machine::settings::SettingsError;
use kkt_backup::{self as backup, BackupError, Backups, Tidied, UnfinishedBackups};
use kkt_backup_os::OsBackups;
use kkt_clock::Clock;
use kkt_db_sqlite::UpgradeError;
use kkt_files::{Files, Kind, Limited};
use kkt_log::{Level, Log};
use kkt_log_tracing::TracingLog;
use kkt_provenance::Build;
use kkt_rules::Db;
use kkt_terminal::Terminal;
use std::fmt::Arguments;
use std::path::{Path, PathBuf};
use tokio::task::JoinHandle;

/// Where the upgrade reports progress.
#[derive(Debug, Clone, Copy)]
pub enum Report {
    Server,
    Command,
}

impl Report {
    fn log(self, level: Level, said: Arguments<'_>) {
        match self {
            Self::Server => TracingLog.record(level, module_path!(), said, &[]),
            Self::Command => {
                // A diagnostic write must never interrupt the upgrade.
                let _ = Terminal.try_errors(format_args!("{said}\n"));
            }
        }
    }

    fn stopped(self) -> &'static str {
        match self {
            Self::Server => "the server did not start",
            Self::Command => "the command stopped",
        }
    }
}

/// Why the database could not be opened with the required upgrade backup.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error(transparent)]
    Database(#[from] database::OpenError),
    #[error(transparent)]
    Pending(#[from] PendingError),
    #[error(transparent)]
    Config(#[from] SettingsError),
    #[error(transparent)]
    BackupFolder(#[from] backup::FolderError),
    #[error(
        "the database needs upgrading (schema {from} to {to}), and kkt backs it up first, but \
         the backup failed, so {} and the database is unchanged: {source}", report.stopped()
    )]
    BackupFirst {
        report: Report,
        from: String,
        to: String,
        #[source]
        source: BackupError,
    },
    #[error("{}", upgrade_failed(*report, upgrade, source, backup.as_deref()))]
    Upgrade {
        report: Report,
        upgrade: PendingUpgrade,
        #[source]
        source: Box<UpgradeError>,
        backup: Option<PathBuf>,
    },
}

impl OpenError {
    pub fn in_use(&self) -> bool {
        matches!(
            self,
            Self::Upgrade { source, .. }
                if matches!(**source, UpgradeError::GuardHeld | UpgradeError::InUse(_))
        )
    }
}

fn upgrade_failed(
    report: Report,
    upgrade: &PendingUpgrade,
    source: &UpgradeError,
    backup: Option<&Path>,
) -> String {
    let mut said = format!(
        "the database needs upgrading (schema {} to {}), and that failed, so {}: {source}",
        upgrade.from,
        upgrade.to,
        report.stopped()
    );
    if source.unchanged() {
        said.push_str("; the previous version of kkt still opens the database");
    }
    if let Some(backup) = backup {
        said.push_str(&format!(
            "; the backup made before the upgrade is {}",
            backup.display()
        ));
    }
    said
}

/// Opens the database, making an upgrade backup when needed. Commands read
/// retention only before an upgrade and leave earlier marks alone otherwise.
pub async fn open(
    path: &Path,
    keep: impl FnOnce() -> Result<usize, SettingsError>,
    clock: &dyn Clock,
    report: Report,
) -> Result<Db, OpenError> {
    keep_guard_private(path, report);
    match database::pending_upgrade(path)? {
        Some(found) => {
            let keep = keep()?;
            let folder = backup::upgrade_backup_folder(path)?;
            keep_private(&folder, Kind::Folder, PRIVATE_FOLDER, report);
            upgrade(path, &folder, found, keep, clock, report).await?;
        }
        None if matches!(report, Report::Server) => {
            let folder = backup::upgrade_backup_folder(path)?;
            keep_private(&folder, Kind::Folder, PRIVATE_FOLDER, report);
            settle_earlier(path, &folder, report);
        }
        None => {}
    }
    Ok(database::open(path)?)
}

/// The most a guard file's mode, and the backups folder's, may give.
const PRIVATE_FILE: u32 = 0o600;
const PRIVATE_FOLDER: u32 = 0o700;

/// Narrows the mode of the guard file of the database at `path`, before
/// kkt uses it: on each open through [`open`], and before a backup copies
/// the database.
pub fn keep_guard_private(path: &Path, report: Report) {
    match kkt_db_sqlite::guard_file(path) {
        Ok(guard) => keep_private(&guard, Kind::File, PRIVATE_FILE, report),
        Err(e) => report.log(
            Level::Warn,
            format_args!("could not find the database's guard file to check its mode: {e}"),
        ),
    }
}

/// Narrows the mode of the guard file or the backups folder at `path`,
/// which an earlier kkt made wider, to `most`, if this user owns it and it
/// is of the kind `kind`, and says so; warns of one another user owns. A
/// guess at privacy, so a failure stops nothing.
fn keep_private(path: &Path, kind: Kind, most: u32, report: Report) {
    let found = Files.limit_mode(path, kind, most);
    if let Some((level, line)) = privacy_line(path, most, found) {
        report.log(level, format_args!("{line}"));
    }
}

/// What the log says of what [`Files::limit_mode`] found at `path`. The
/// mode bits are all it sets, and it removes no access list (ACL): with
/// one, they alone do not say who can use the file. Something of another kind is the operation's to refuse.
fn privacy_line(
    path: &Path,
    most: u32,
    found: std::io::Result<Limited>,
) -> Option<(Level, String)> {
    match found {
        Ok(Limited::Missing | Limited::Already | Limited::OtherKind) => None,
        Ok(Limited::Narrowed { was }) => Some((
            Level::Info,
            format!(
                "changed the mode of {} from {was:o} to {most:o}, taking away its group's and others' permission bits (kkt does not remove an access list; with one, the mode bits alone do not say who can use it)",
                path.display()
            ),
        )),
        Ok(Limited::NotOwned { mode }) => Some((
            Level::Warn,
            format!(
                "{} has mode {mode:o} and belongs to another user, so kkt left it as it is; its owner can run chmod {most:o} on it",
                path.display()
            ),
        )),
        Err(e) => Some((
            Level::Warn,
            format!("could not check the mode of {}: {e}", path.display()),
        )),
    }
}

/// For a start with nothing to upgrade: takes the marks off the backups of
/// one that was killed between its upgrade and doing so. Another server may
/// have the database open, or the disk may have no file locks; then they
/// stay for a later start, which is no reason not to serve.
fn settle_earlier(path: &Path, folder: &Path, report: Report) {
    let database = match named(path) {
        Ok(database) => database,
        // No database yet, or one the open says more of.
        Err(_) => return,
    };
    match BACKUPS.marked(folder, &database) {
        Ok(marked) if marked.is_empty() => {}
        Ok(_) => match database::lock_for_upgrade(path) {
            Ok(_locked) => unmark_all(folder, &database, report),
            Err(e) => report.log(
                Level::Debug,
                format_args!("left the marks on the backups of an earlier upgrade: {e}"),
            ),
        },
        Err(e) => log_untidied(&e, report),
    }
}

/// Backs the database up, upgrades it and tidies the backups, all under one
/// lock. `found` is the upgrade it needed before it was locked.
async fn upgrade(
    path: &Path,
    folder: &Path,
    found: PendingUpgrade,
    keep: usize,
    clock: &dyn Clock,
    report: Report,
) -> Result<(), OpenError> {
    let locked = match database::lock_for_upgrade(path) {
        Ok(locked) => locked,
        Err(source) => {
            return Err(OpenError::Upgrade {
                report,
                upgrade: found,
                source: Box::new(source),
                backup: None,
            });
        }
    };
    // Another start may have upgraded it in between.
    let pending = locked.pending_upgrade()?;
    let refused = |source| OpenError::BackupFirst {
        report,
        from: found.from.clone(),
        to: found.to.clone(),
        source,
    };
    let Some(pending) = pending else {
        if matches!(report, Report::Server) {
            let database = named(path).map_err(refused)?;
            unmark_all(folder, &database, report);
        }
        return Ok(());
    };
    let database = named(path).map_err(refused)?;
    // A database that cannot be upgraded gets no backup.
    if let Err(source) = locked.check() {
        if let Err(e) = locked.refused() {
            report.log(
                Level::Warn,
                format_args!("could not remove the guard file this start made: {e}"),
            );
        }
        return Err(OpenError::Upgrade {
            report,
            upgrade: pending,
            source: Box::new(source),
            backup: None,
        });
    }
    warn_if_space_is_short(path, report);
    let own = back_up(
        path,
        folder,
        database.clone(),
        &locked,
        &pending,
        clock,
        report,
    )?;
    let waiting = match report {
        Report::Server => "the server does not answer until this ends",
        Report::Command => "the command waits for this to finish",
    };
    report.log(
        Level::Info,
        format_args!(
            "upgrading the database from schema {} to {}; {waiting}, which can take a minute or more for a million messages",
            pending.from, pending.to
        ),
    );
    let not_kept = match locked.upgrade() {
        Ok(not_kept) => not_kept,
        Err(source) => {
            // The new file is in place: what it lacks is said as after a success.
            for attribute in source.not_kept() {
                report.log(Level::Warn, format_args!("{attribute}"));
            }
            return Err(failed(own, pending, source, report).await);
        }
    };
    for attribute in not_kept {
        report.log(Level::Warn, format_args!("{attribute}"));
    }
    report.log(
        Level::Info,
        format_args!("upgraded the database to {}", pending.to),
    );
    if matches!(report, Report::Command) {
        wait_for_highest(own.recorded, report).await;
    }
    prune(folder, keep, report);
    unmark_all(folder, &database, report);
    Ok(())
}

/// This start's own backup, and the task that records its highest message.
struct Own {
    backup: PathBuf,
    /// Whether it took the place of an earlier start's, which held the same.
    replaced: bool,
    recorded: JoinHandle<()>,
}

/// Backs the locked database up beside it, marked as made before an upgrade
/// that has not succeeded, in place of any earlier start's that holds the
/// same. Only the database: an upgrade changes nothing else, and a
/// copy of the key in the data folder would be one more place it could leak
/// from.
fn back_up(
    path: &Path,
    folder: &Path,
    database: PathBuf,
    locked: &Locked,
    pending: &PendingUpgrade,
    clock: &dyn Clock,
    report: Report,
) -> Result<Own, OpenError> {
    let failed = |source| OpenError::BackupFirst {
        report,
        from: pending.from.clone(),
        to: pending.to.clone(),
        source,
    };
    // Permission bits for its owner alone. One already there was narrowed
    // when the open began.
    Files
        .create_private_dir(folder)
        .map_err(|e| failed(BackupError::file(backup::FileAction::Create, folder, e)))?;
    // Before the new backup, so that what killed starts leave cannot add up.
    match BACKUPS.remove_partial(folder, &database) {
        Ok(tidied) => log_tidied("removed the unfinished backup", tidied, report),
        Err(e) => report.log(
            Level::Warn,
            format_args!("could not look for unfinished backups: {e}"),
        ),
    }
    let contents = backup::Contents {
        database: path,
        config: None,
        access_key: None,
        web_key: None,
        admin_key: None,
        admin_name: None,
    };
    let layout = backup::layout(clock.now(), Build::CURRENT.version, &contents)
        .before_upgrade_of(database.clone());
    let written = OsBackups::new(|_: &Path, to: &Path| locked.copy_to(to))
        .write(folder, &layout)
        .map_err(failed)?;
    report.log(
        Level::Info,
        format_args!(
            "backed up the database to {} before upgrading it from schema {} to {}",
            written.display(),
            pending.from,
            pending.to
        ),
    );
    // This start has its backup now, so an earlier one left behind only
    // takes space.
    let replaced = match BACKUPS.remove_same(folder, &database, &written) {
        Ok(tidied) => {
            let any = !tidied.done.is_empty();
            log_tidied(
                "removed the backup of an unfinished upgrade",
                tidied,
                report,
            );
            any
        }
        Err(e) => {
            report.log(
                Level::Warn,
                format_args!("could not look for the backups of unfinished upgrades: {e}"),
            );
            false
        }
    };
    Ok(Own {
        replaced,
        recorded: record_highest(written.clone(), report),
        backup: written,
    })
}

/// What a failed upgrade is told as. A database that is unchanged does not
/// need this start's backup, which goes, unless it took the place of one
/// that was there before this start. After any other failure it stays.
async fn failed(
    own: Own,
    upgrade: PendingUpgrade,
    source: UpgradeError,
    report: Report,
) -> OpenError {
    let mut kept = Some(own.backup);
    if source.unchanged()
        && !own.replaced
        && let Some(backup) = &kept
    {
        // The task writes into the backup's folder.
        wait_for_highest(own.recorded, report).await;
        match BACKUPS.remove_marked(backup) {
            Ok(()) => {
                // The log named it when it was made.
                report.log(
                    Level::Info,
                    format_args!(
                        "removed the backup {}, since the upgrade failed and did not change the database",
                        backup.display()
                    ),
                );
                kept = None;
            }
            Err(e) => report.log(
                Level::Warn,
                format_args!("could not remove the backup of the failed upgrade: {e}"),
            ),
        }
    } else if matches!(report, Report::Command) {
        wait_for_highest(own.recorded, report).await;
    }
    OpenError::Upgrade {
        report,
        upgrade,
        source: Box::new(source),
        // A removal cut short leaves a partial backup, which is no use.
        backup: kept.filter(|backup| Files.exists(backup)),
    }
}

/// After an upgrade: removes the oldest backups, so that this start's own
/// and the newest others make `keep`. Its own still has its mark, as have
/// those of earlier starts, and a marked one is never pruned: it may hold
/// what the database no longer does, and a clock set back may make this
/// start's own the oldest by name.
fn prune(folder: &Path, keep: usize, report: Report) {
    match BACKUPS.prune(folder, keep.saturating_sub(1)) {
        Ok(removed) => log_removed("removed the old backup", &removed, report),
        Err(e) => report.log(
            Level::Warn,
            format_args!("could not remove the old backups made before upgrades: {e}"),
        ),
    }
}

/// Once `database` is up to date, under its lock: its backups are like any
/// others, so their marks come off.
fn unmark_all(folder: &Path, database: &Path, report: Report) {
    match BACKUPS.unmark_all(folder, database) {
        Ok(tidied) => tidied.failed.iter().for_each(|e| log_untidied(e, report)),
        Err(e) => log_untidied(&e, report),
    }
}

/// Records the highest message ID in a finished backup. Only metadata: the
/// upgrade goes on independently of this read, even if it fails.
fn record_highest(written: PathBuf, report: Report) -> JoinHandle<()> {
    tokio::task::spawn_blocking(move || {
        let result = database::highest_message_id(&written.join(backup::DATABASE_FILE))
            .map_err(|e| e.to_string())
            .and_then(|highest| match highest {
                Some(id) => BACKUPS
                    .record_highest(&written, id)
                    .map_err(|e| e.to_string()),
                None => Ok(()),
            });
        if let Err(reason) = result {
            report.log(
                Level::Warn,
                format_args!(
                    "Highest message ID not recorded in {}: {reason}",
                    written.join(backup::ABOUT_FILE).display()
                ),
            );
        }
    })
}

type Copy = fn(&Path, &Path) -> Result<(), kkt_backup_os::CopyError>;

/// The backups on disk, for everything but making one.
const BACKUPS: OsBackups<Copy> = OsBackups::new(database::copy);

/// The name a mark gives the database at `path`.
fn named(path: &Path) -> Result<PathBuf, BackupError> {
    Files
        .canonicalize(path)
        .map_err(|e| BackupError::file(backup::FileAction::Read, path, e))
}

/// Says so if the disk may not hold the backup and the upgraded copy, which
/// together take about 3 times the database. A guess, so it stops nothing.
fn warn_if_space_is_short(path: &Path, report: Report) {
    let mut log_file = path.as_os_str().to_owned();
    log_file.push("-wal");
    let held = Files.size(path).unwrap_or(0) + Files.size(Path::new(&log_file)).unwrap_or(0);
    let Ok(Some(free)) = Files.free_space(path) else {
        return;
    };
    if let Some(needed) = space_short(held, free) {
        report.log(
            Level::Warn,
            format_args!(
                "the disk may be too small for this upgrade: it needs about {} MB free, and {} MB are",
                needed / 1_000_000,
                free / 1_000_000
            ),
        );
    }
}

/// The bytes an upgrade of a database of `held` bytes needs, when `free` is
/// less: four times it. At its peak an upgrade holds the backup, the
/// upgraded copy, which can be half again as large as the database, and
/// the compacted copy beside it; on a million-message database that came
/// to a little over three times.
fn space_short(held: u64, free: u64) -> Option<u64> {
    let needed = held.saturating_mul(4);
    (free < needed).then_some(needed)
}

fn log_tidied(did: &str, tidied: Tidied, report: Report) {
    log_removed(did, &tidied.done, report);
    for e in tidied.failed {
        log_untidied(&e, report);
    }
}

fn log_removed(did: &str, backups: &[PathBuf], report: Report) {
    for path in backups {
        report.log(Level::Info, format_args!("{did} {}", path.display()));
    }
}

fn log_untidied(e: &BackupError, report: Report) {
    report.log(
        Level::Warn,
        format_args!("could not tidy a backup of an unfinished upgrade: {e}"),
    );
}

async fn wait_for_highest(recorded: JoinHandle<()>, report: Report) {
    if let Err(e) = recorded.await {
        report.log(
            Level::Warn,
            format_args!("recording the highest message ID stopped: {e}"),
        );
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn what_the_log_says_of_each_mode_found() {
        use super::{Level, Limited, privacy_line};
        use std::path::Path;
        let path = Path::new("/d/upgrade-backups");
        for quiet in [Limited::Missing, Limited::Already, Limited::OtherKind] {
            assert_eq!(privacy_line(path, 0o700, Ok(quiet)), None, "{quiet:?}");
        }
        let (level, line) =
            privacy_line(path, 0o700, Ok(Limited::Narrowed { was: 0o755 })).expect("a line");
        assert_eq!(level, Level::Info);
        assert!(
            line.starts_with("changed the mode of /d/upgrade-backups from 755 to 700"),
            "{line}"
        );
        assert!(
            line.contains("kkt does not remove an access list"),
            "{line}"
        );
        let (level, line) =
            privacy_line(path, 0o700, Ok(Limited::NotOwned { mode: 0o755 })).expect("a line");
        assert_eq!(level, Level::Warn);
        assert_eq!(
            line,
            "/d/upgrade-backups has mode 755 and belongs to another user, so kkt left it as it is; its owner can run chmod 700 on it"
        );
        let (level, line) = privacy_line(
            path,
            0o700,
            Err(std::io::ErrorKind::PermissionDenied.into()),
        )
        .expect("a line");
        assert_eq!(level, Level::Warn);
        assert!(
            line.starts_with("could not check the mode of /d/upgrade-backups"),
            "{line}"
        );
    }

    use super::*;
    use crate::scratch;
    use kkt_db_sqlite::{StepError, UpgradeStep};

    fn pending() -> PendingUpgrade {
        PendingUpgrade {
            from: "core 2".into(),
            to: "core 3".into(),
        }
    }

    fn step_failed() -> StepError {
        StepError::Database(kkt_db::DbError::Backend("a check failed".into()))
    }

    /// The error a start ends with when its upgrade fails as `source`, and
    /// whether its backup is still there.
    async fn after(test: &str, replaced: bool, source: UpgradeError) -> (String, bool) {
        let dir = scratch::Dir::new(&format!("serve-upgrade-{test}"));
        let backup = dir.join("kkt-20261216T000000.000Z-v2.0.0");
        std::fs::create_dir(&backup).expect("a backup");
        std::fs::write(backup.join(backup::DATABASE_FILE), "pages").expect("its database");
        let own = Own {
            backup: backup.clone(),
            replaced,
            recorded: tokio::task::spawn_blocking(|| ()),
        };
        let said = failed(own, pending(), source, Report::Server)
            .await
            .to_string();
        assert_eq!(
            said.contains(&backup.display().to_string()),
            backup.exists(),
            "{said}"
        );
        (said, backup.exists())
    }

    #[tokio::test]
    async fn only_an_unchanged_database_loses_this_starts_backup() {
        let (said, kept) = after(
            "unchanged",
            false,
            UpgradeError::NotChanged {
                step: UpgradeStep::Upgrade,
                source: step_failed(),
            },
        )
        .await;
        assert!(!kept);
        assert!(said.contains("schema core 2 to core 3"), "{said}");
        assert!(said.contains("a check failed"), "{said}");
        assert!(said.ends_with("the previous version of kkt still opens the database"));

        let (said, kept) = after("upgraded", false, UpgradeError::Upgraded(step_failed())).await;
        assert!(kept);
        assert!(said.contains("the database was upgraded"), "{said}");
        assert!(!said.contains("previous version"), "{said}");

        let (_, kept) = after("unfinished", false, UpgradeError::Unfinished(step_failed())).await;
        assert!(kept);

        // It took the place of an earlier start's, which must not be lost.
        let source = UpgradeError::NotChanged {
            step: UpgradeStep::Upgrade,
            source: step_failed(),
        };
        let (_, kept) = after("replaced", true, source).await;
        assert!(kept);
    }

    #[test]
    fn space_is_short_below_4_times_the_database() {
        assert_eq!(space_short(1_000, 4_000), None);
        assert_eq!(space_short(1_000, 3_999), Some(4_000));
        assert_eq!(space_short(1_000, 3_000), Some(4_000));
    }
}
