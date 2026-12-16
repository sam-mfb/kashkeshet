//! Opening the server's database, with the upgrade an older one needs
//! first: a backup beside it, the upgrade on a copy, and what becomes of
//! the backups of starts that did not finish one. A service manager may
//! start a failing server again and again, so a failed start leaves the
//! disk as it found it, and no backup somebody may need is removed.
//!
//! From looking for earlier backups to the end of the upgrade, the database
//! is locked: a second start is refused before it makes or removes anything.

use super::ServeError;
use crate::machine::database::{self, Locked, PendingUpgrade};
use kkt_backup::{self as backup, BackupError, Backups, Tidied, UnfinishedBackups};
use kkt_backup_os::OsBackups;
use kkt_clock::Clock;
use kkt_db_sqlite::UpgradeError;
use kkt_files::Files;
use kkt_log::{Level, Log};
use kkt_log_tracing::TracingLog;
use kkt_provenance::Build;
use kkt_rules::Db;
use std::fmt::Arguments;
use std::path::{Path, PathBuf};
use tokio::task::JoinHandle;

/// Opens the database file at `path`, creating it if needed. One with an
/// older version's tables is backed up and upgraded first; once it is open,
/// those backups are pruned to the newest `keep`. Any failure to back up or
/// upgrade stops the server.
pub(super) async fn open(path: &Path, keep: usize, clock: &dyn Clock) -> Result<Db, ServeError> {
    // Most starts need no upgrade, and so not the lock one takes.
    let upgraded = match database::pending_upgrade(path)? {
        Some(found) => upgrade(path, found, clock).await?,
        None => None,
    };
    let db = database::open(path)?;
    let folder = backup::upgrade_backup_folder(path)?;
    if let Err(e) = keep_backups(path, &folder, upgraded.as_deref(), keep) {
        log(
            Level::Warn,
            format_args!("could not tidy the backups made before upgrades: {e}"),
        );
    }
    Ok(db)
}

/// Backs the database up and upgrades it, and returns the backup; or `None`
/// if it no longer needed that once it was locked. `found` is the upgrade it
/// needed before.
async fn upgrade(
    path: &Path,
    found: PendingUpgrade,
    clock: &dyn Clock,
) -> Result<Option<PathBuf>, ServeError> {
    let locked = match database::lock_for_upgrade(path) {
        Ok(locked) => locked,
        Err(source) => {
            return Err(ServeError::Upgrade {
                upgrade: found,
                source: Box::new(source),
                backup: None,
            });
        }
    };
    // Another start may have upgraded it in between.
    let Some(pending) = locked.pending_upgrade()? else {
        return Ok(None);
    };
    warn_if_space_is_short(path);
    let own = back_up(path, &locked, &pending, clock)?;
    log(
        Level::Info,
        format_args!(
            "upgrading the database from schema {} to {}; the server does not answer until this ends, which can take a minute or more for a million messages",
            pending.from, pending.to
        ),
    );
    if let Err(source) = locked.upgrade() {
        return Err(failed(own, pending, source).await);
    }
    log(
        Level::Info,
        format_args!("upgraded the database to {}", pending.to),
    );
    Ok(Some(own.backup))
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
    locked: &Locked,
    pending: &PendingUpgrade,
    clock: &dyn Clock,
) -> Result<Own, ServeError> {
    let folder = backup::upgrade_backup_folder(path)?;
    let failed = |source| ServeError::BackupFirst {
        from: pending.from.clone(),
        to: pending.to.clone(),
        source,
    };
    let database = named(path).map_err(failed)?;
    // Before the new backup, so that what killed starts leave cannot add up.
    match BACKUPS.remove_partial(&folder, &database) {
        Ok(tidied) => log_tidied("removed the unfinished backup", tidied),
        Err(e) => log(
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
        .write(&folder, &layout)
        .map_err(failed)?;
    log(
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
    let replaced = match BACKUPS.remove_same(&folder, &database, &written) {
        Ok(tidied) => {
            let any = !tidied.done.is_empty();
            log_tidied("removed the backup of an unfinished upgrade", tidied);
            any
        }
        Err(e) => {
            log(
                Level::Warn,
                format_args!("could not look for the backups of unfinished upgrades: {e}"),
            );
            false
        }
    };
    Ok(Own {
        replaced,
        recorded: record_highest(written.clone()),
        backup: written,
    })
}

/// What a failed upgrade is told as. A database that is unchanged does not
/// need this start's backup, which goes, unless it took the place of one
/// that was there before this start. After any other failure it stays.
async fn failed(own: Own, upgrade: PendingUpgrade, source: UpgradeError) -> ServeError {
    let mut kept = Some(own.backup);
    if source.unchanged()
        && !own.replaced
        && let Some(backup) = &kept
    {
        // The task writes into the backup's folder.
        if let Err(e) = own.recorded.await {
            log(
                Level::Warn,
                format_args!("recording the highest message ID stopped: {e}"),
            );
        }
        match BACKUPS.remove_marked(backup) {
            Ok(()) => kept = None,
            Err(e) => log(
                Level::Warn,
                format_args!("could not remove the backup of the failed upgrade: {e}"),
            ),
        }
    }
    ServeError::Upgrade {
        upgrade,
        source: Box::new(source),
        // A removal cut short leaves a partial backup, which is no use.
        backup: kept.filter(|backup| Files.exists(backup)),
    }
}

/// Once the database at `path` is open and up to date: its backups are like
/// any others. After an upgrade, which made `own`, the oldest past `keep`
/// go first, while the marks of earlier starts still protect theirs: such a
/// backup may hold what the database no longer does.
fn keep_backups(
    path: &Path,
    folder: &Path,
    own: Option<&Path>,
    keep: usize,
) -> Result<(), BackupError> {
    let pruned = match own {
        Some(own) => BACKUPS
            .unmark(own)
            .and_then(|()| BACKUPS.prune(folder, keep))
            .map(|removed| log_removed("removed the old backup", &removed)),
        None => Ok(()),
    };
    let unmarked = BACKUPS.unmark_all(folder, &named(path)?)?;
    for e in unmarked.failed {
        log_failed(&e);
    }
    pruned
}

/// Records the highest message ID in a finished backup. Only metadata: the
/// upgrade goes on independently of this read, even if it fails.
fn record_highest(written: PathBuf) -> JoinHandle<()> {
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
            log(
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
/// together take about 2.4 times the database. A guess, so it stops nothing.
fn warn_if_space_is_short(path: &Path) {
    let mut log_file = path.as_os_str().to_owned();
    log_file.push("-wal");
    let held = Files.size(path).unwrap_or(0) + Files.size(Path::new(&log_file)).unwrap_or(0);
    let Ok(Some(free)) = Files.free_space(path) else {
        return;
    };
    if let Some(needed) = space_short(held, free) {
        log(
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
/// less.
fn space_short(held: u64, free: u64) -> Option<u64> {
    let needed = held / 5 * 12;
    (free < needed).then_some(needed)
}

fn log_tidied(did: &str, tidied: Tidied) {
    log_removed(did, &tidied.done);
    for e in tidied.failed {
        log_failed(&e);
    }
}

fn log_removed(did: &str, backups: &[PathBuf]) {
    for path in backups {
        log(Level::Info, format_args!("{did} {}", path.display()));
    }
}

fn log_failed(e: &BackupError) {
    log(
        Level::Warn,
        format_args!("could not tidy a backup of an unfinished upgrade: {e}"),
    );
}

fn log(level: Level, said: Arguments<'_>) {
    TracingLog.record(level, module_path!(), said, &[]);
}

#[cfg(test)]
mod tests {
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
        let said = failed(own, pending(), source).await.to_string();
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
    fn space_is_short_below_2_4_times_the_database() {
        assert_eq!(space_short(1_000, 2_400), None);
        assert_eq!(space_short(1_000, 2_399), Some(2_400));
    }
}
