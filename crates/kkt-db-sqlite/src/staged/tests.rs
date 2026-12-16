//! The staged upgrade, with a stand-in for the upgrade itself: the notes
//! are moved to a new table, checked, and the old table dropped, in one
//! transaction. The processes that hold, upgrade or recover a database are
//! this test program run again (`fixtures::child`), so one can be killed
//! with no cleanup, and SQLite's locks, which belong to a process, are real.

mod fixtures;

use super::{Point, StepError, UpgradeError, UpgradeStep, recover, staging_path, upgrade_at};
use crate::guard::{Guard, Locking, guard_path};
use crate::{SqlitePlace, copy_database};
use fixtures::{Backup, Database, IN_LOG, IN_MAIN, Restore, injected, move_notes, sets};
use kkt_db::DbError;
use rusqlite::Connection;
use std::fs::TryLockError;
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::time::Duration;

/// Every point an upgrade that succeeds passes, in order.
const UPGRADE: [Point; 9] = [
    Point::Copied,
    Point::Upgraded,
    Point::Synced,
    Point::FirstSetAside,
    Point::SetAside,
    Point::Renamed,
    Point::Published,
    Point::OldSidecarsRemoved,
    Point::MarkerRemoved,
];

fn upgrade(db: &Path) -> Result<(), UpgradeError> {
    upgrade_at(
        db,
        Locking::SYSTEM,
        |copy| move_notes(copy, false, || {}),
        &mut |_| Ok(()),
    )
}

/// Upgrades with a failure at `point`.
fn upgrade_failing_at(db: &Path, point: Point) -> UpgradeError {
    upgrade_at(
        db,
        Locking::SYSTEM,
        |copy| move_notes(copy, false, || {}),
        &mut |p| {
            if p == point { Err(injected()) } else { Ok(()) }
        },
    )
    .expect_err("the injected failure")
}

#[test]
fn commits_only_in_the_log_are_kept() {
    let db = Database::new("wal-only");
    assert_eq!(db.notes_without_log().len(), IN_MAIN);

    upgrade(&db.path).expect("upgrade");

    assert!(!db.file("-wal").exists() && !db.file("-shm").exists());
    db.assert_upgraded();
}

/// A database whose program was killed in a transaction in rollback journal
/// mode has half the transaction in its main file. What undoes it is in the
/// `-journal`.
#[test]
fn a_rollback_journal_left_by_a_killed_program_is_applied_to_the_copy_only() {
    let db = Database::with_hot_journal("hot-journal");
    let before = db.bytes();

    let err = upgrade_failing_at(&db.path, Point::SetAside);
    assert!(matches!(err, UpgradeError::NotChanged { .. }), "{err}");
    assert!(db.bytes() == before, "the original or its journal changed");

    upgrade(&db.path).expect("upgrade");
    assert!(!db.file("-journal").exists(), "the old journal is gone");
    db.assert_upgraded();
}

#[test]
fn a_failure_before_the_copy_takes_its_place_leaves_the_original() {
    for (point, step) in [
        (Point::Copied, UpgradeStep::Copy),
        (Point::Upgraded, UpgradeStep::Upgrade),
        (Point::Synced, UpgradeStep::Sync),
        (Point::FirstSetAside, UpgradeStep::SetAside),
        (Point::SetAside, UpgradeStep::SetAside),
    ] {
        let db = Database::new(&format!("fail-{point:?}"));
        let before = db.bytes();

        let err = upgrade_failing_at(&db.path, point);

        assert!(
            matches!(&err, UpgradeError::NotChanged { step: failed, .. } if *failed == step),
            "{point:?}: {err}"
        );
        let said = err.to_string();
        assert!(said.contains("the database was not changed"), "{said}");
        assert!(said.contains(&step.to_string()), "{said}");
        assert!(db.bytes() == before, "{point:?}: the original changed");
        assert!(!staging_path(&db.path).exists(), "{point:?}");
    }
}

#[test]
fn a_failed_check_leaves_the_original_and_says_what_failed() {
    let db = Database::new("check");
    let before = db.bytes();

    let err = upgrade_at(
        &db.path,
        Locking::SYSTEM,
        |copy| move_notes(copy, true, || {}),
        &mut |_| Ok(()),
    )
    .expect_err("the check fails");

    assert!(
        matches!(
            err,
            UpgradeError::NotChanged {
                step: UpgradeStep::Upgrade,
                source: StepError::Database(_),
            }
        ),
        "{err}"
    );
    assert!(err.to_string().contains("a note was not moved"), "{err}");
    assert!(db.bytes() == before, "the original changed");
    assert!(!staging_path(&db.path).exists());
}

/// A folder that takes no new files, as one on a full or read-only disk.
#[test]
fn a_staging_folder_that_cannot_be_made_leaves_the_original() {
    let db = Database::new("no-room");
    std::fs::write(guard_path(&db.path), "").expect("a guard file");
    let before = db.bytes();
    let folder = db.path.parent().expect("folder").to_path_buf();
    let access = |mode| {
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).expect("set mode")
    };

    access(0o500);
    let err = upgrade(&db.path).expect_err("no folder can be made");
    access(0o700);

    assert!(
        matches!(
            err,
            UpgradeError::NotChanged {
                step: UpgradeStep::Copy,
                ..
            }
        ),
        "{err}"
    );
    assert!(db.bytes() == before, "the original changed");
}

#[test]
fn a_failure_while_undoing_says_so_and_the_next_open_undoes_it() {
    let db = Database::new("not-undone");
    let before = db.bytes();

    let err = upgrade_at(
        &db.path,
        Locking::SYSTEM,
        |copy| move_notes(copy, false, || {}),
        &mut |p| match p {
            Point::SetAside | Point::PutBack => Err(injected()),
            _ => Ok(()),
        },
    )
    .expect_err("the injected failure");

    assert!(
        matches!(
            err,
            UpgradeError::NotUndone {
                step: UpgradeStep::SetAside,
                ..
            }
        ),
        "{err}"
    );
    db.recover_by_opening();
    assert!(db.bytes() == before, "the original changed");
    db.assert_old();
}

#[test]
fn a_failure_after_the_copy_takes_its_place_says_upgraded() {
    for point in [
        Point::Renamed,
        Point::Published,
        Point::OldSidecarsRemoved,
        Point::MarkerRemoved,
    ] {
        let db = Database::new(&format!("after-{point:?}"));

        let err = upgrade_failing_at(&db.path, point);

        assert!(matches!(err, UpgradeError::Upgraded(_)), "{point:?}: {err}");
        assert!(
            err.to_string().contains("the database was upgraded"),
            "{err}"
        );
        db.recover_by_opening();
        db.assert_upgraded();
    }
}

/// An upgrade that leaves a connection to the copy open cannot be put in
/// place: what it wrote may not be in the copy's main file.
#[test]
fn an_upgrade_that_leaves_the_copy_open_is_refused() {
    let db = Database::new("left-open");
    let before = db.bytes();
    let mut left = None;

    let err = upgrade_at(
        &db.path,
        Locking::SYSTEM,
        |copy| {
            left = Some(
                SqlitePlace::new(copy, fixtures::options())
                    .open(&sets())
                    .expect("open the copy"),
            );
            Ok(())
        },
        &mut |_| Ok(()),
    )
    .expect_err("the copy is in use");

    assert!(
        matches!(
            err,
            UpgradeError::NotChanged {
                step: UpgradeStep::Upgrade,
                ..
            }
        ),
        "{err}"
    );
    drop(left);
    assert!(db.bytes() == before, "the original changed");
}

#[test]
fn the_new_file_keeps_the_old_ones_permissions() {
    for mode in [0o600, 0o640] {
        let db = Database::new(&format!("mode-{mode:o}"));
        std::fs::set_permissions(&db.path, std::fs::Permissions::from_mode(mode))
            .expect("set mode");
        let mut staged = None;

        upgrade_at(
            &db.path,
            Locking::SYSTEM,
            |copy| move_notes(copy, false, || {}),
            &mut |p| {
                if p == Point::Copied {
                    let folder = std::fs::metadata(staging_path(&db.path)).expect("staging");
                    staged = Some(folder.mode() & 0o777);
                }
                Ok(())
            },
        )
        .expect("upgrade");

        assert_eq!(staged, Some(0o700), "only the owner enters the folder");
        let now = std::fs::metadata(&db.path).expect("the new file").mode();
        assert_eq!(now & 0o777, mode);
    }
}

/// SQLite keeps the log beside the file a symlink names, and the upgrade
/// works there too: the link stays, and an open by either name is guarded.
#[test]
fn a_database_named_by_a_symlink_is_upgraded_where_it_is() {
    let db = Database::new("symlink");
    let links = kkt_scratch::Dir::new("staged-symlink-links");
    let link = links.join("link.db");
    std::os::unix::fs::symlink(&db.path, &link).expect("a symlink");
    {
        let _open = db.place().open(&sets()).expect("open by its own name");
        let err = upgrade(&link).expect_err("held by its own name");
        assert!(matches!(err, UpgradeError::GuardHeld), "{err}");
    }

    upgrade(&link).expect("upgrade by the link");

    assert!(link.is_symlink(), "the link was replaced");
    assert!(!guard_path(&link).exists(), "a second guard by the link");
    db.assert_upgraded();
}

/// Each way this crate opens a file holds the guard until it is closed.
#[test]
fn every_open_keeps_an_upgrade_out_until_it_is_closed() {
    type Open = fn(&SqlitePlace) -> Result<std::sync::Arc<dyn kkt_db::Backend>, DbError>;
    let opens: [(&str, Open); 3] = [
        ("open", |place| place.open(&sets())),
        ("read-only", |place| place.open_read_only(&sets())),
        ("snapshot", |place| place.open_snapshot(&sets())),
    ];
    for (name, open) in opens {
        let db = Database::new(&format!("holds-{name}"));
        // Closed cleanly, with everything in the main file and a guard
        // file beside it, as a read-only open expects.
        drop(db.place().open(&sets()).expect("open once"));
        let before = db.bytes();

        let held = open(&db.place()).expect(name);
        let err = upgrade(&db.path).expect_err("refused");
        assert!(matches!(err, UpgradeError::GuardHeld), "{name}: {err}");
        assert!(
            err.to_string().contains("the database was not changed"),
            "{err}"
        );
        assert!(db.main() == before.0, "{name}: the original changed");

        drop(held);
        upgrade(&db.path).expect("upgrade once closed");
        db.assert_upgraded();
    }
}

#[test]
fn any_number_of_opens_share_the_guard() {
    let db = Database::new("shared");
    let _first = db.place().open(&sets()).expect("a server");
    let _second = db.place().open(&sets()).expect("a command beside it");
    assert!(db.place().pending(&sets()).expect("pending").is_empty());
    let copy = db.path.with_file_name("copy.db");
    copy_database(&db.path, &copy, Duration::ZERO).expect("a backup");
}

/// A read makes no guard file: not beside a backup, nor beside a database
/// no open of this version has written, nor where there is no database.
#[test]
fn a_read_makes_no_guard() {
    let db = Database::new("no-guard");
    let copy = db.path.with_file_name("copy.db");
    copy_database(&db.path, &copy, Duration::ZERO).expect("a backup");
    db.place().pending(&sets()).expect("pending");
    db.place().adoption().expect("adoption");
    assert!(!guard_path(&db.path).exists(), "a guard beside the source");

    let place = SqlitePlace::new(&copy, fixtures::options());
    drop(place.open_snapshot(&sets()).expect("snapshot"));
    drop(place.open_read_only(&sets()).expect("read-only"));
    assert!(!guard_path(&copy).exists(), "a guard beside a backup");

    let missing = db.path.with_file_name("missing.db");
    let to = db.path.with_file_name("never.db");
    assert!(copy_database(&missing, &to, Duration::ZERO).is_err());
    assert!(!guard_path(&missing).exists(), "a guard for no database");
}

/// Without a guard file, a program that reads the database as a backup does
/// is still found, through SQLite's locks.
#[test]
fn a_read_without_a_guard_still_makes_the_upgrade_refuse() {
    let db = Database::new("read-no-guard");
    let reader = db.held_by("read-only");
    assert!(!guard_path(&db.path).exists());

    let err = upgrade(&db.path).expect_err("refused");

    assert!(matches!(err, UpgradeError::InUse(_)), "{err}");
    drop(reader);
}

#[test]
fn an_open_during_the_upgrade_is_refused() {
    for point in UPGRADE {
        let db = Database::new(&format!("during-{point:?}"));
        let upgrading = db.upgrade_paused_at(point);

        let opened = db.place().open(&sets()).map(drop);
        assert!(
            matches!(&opened, Err(DbError::Backend(m)) if m.contains("is upgrading this database")),
            "{point:?}: {opened:?}"
        );
        // Another program, which ignores the guard but takes SQLite's
        // default locks, is refused by those.
        let read = Connection::open(&db.path).and_then(|c| {
            c.busy_timeout(Duration::ZERO)?;
            c.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
                r.get::<_, i64>(0)
            })
        });
        assert!(read.is_err(), "{point:?}: another program read {read:?}");

        assert_eq!(upgrading.resume(), "upgraded", "{point:?}");
        db.assert_upgraded();
    }
}

#[test]
fn another_program_with_the_database_open_makes_the_upgrade_refuse() {
    for holding in ["idle", "reading", "like-1.1.0"] {
        let db = Database::new(&format!("held-{holding}"));
        let holder = db.held_by(holding);
        let before = db.bytes();

        let err = upgrade(&db.path).expect_err("refused");

        assert!(matches!(err, UpgradeError::InUse(_)), "{holding}: {err}");
        assert!(
            err.to_string().contains("the database was not changed"),
            "{err}"
        );
        assert!(db.bytes() == before, "{holding}: the original changed");
        assert!(!staging_path(&db.path).exists());
        drop(holder);
    }
}

#[test]
fn an_upgrade_killed_at_any_point_leaves_the_old_database_or_the_new() {
    for point in UPGRADE {
        let db = Database::new(&format!("kill-{point:?}"));
        let before = db.bytes();

        let status = db.upgrade_killed_at(&format!("{point:?}"));
        assert_eq!(status.signal(), Some(libc::SIGKILL), "{point:?}");

        db.recover_by_opening();
        match point {
            Point::Copied
            | Point::Upgraded
            | Point::Synced
            | Point::FirstSetAside
            | Point::SetAside => {
                assert!(db.bytes() == before, "{point:?}: the original changed");
                db.assert_old();
            }
            _ => db.assert_upgraded(),
        }
    }
}

#[test]
fn an_upgrade_killed_in_its_own_transaction_leaves_the_old_database() {
    let db = Database::new("kill-in-transaction");
    let before = db.bytes();

    let status = db.upgrade_killed_at(fixtures::IN_TRANSACTION);

    assert_eq!(status.signal(), Some(libc::SIGKILL));
    assert!(
        staging_path(&db.path).join("main.db-journal").exists(),
        "killed with the transaction open"
    );
    db.recover_by_opening();
    assert!(db.bytes() == before, "the original changed");
    db.assert_old();
}

#[test]
fn a_recovery_killed_at_any_point_is_finished_by_the_next_open() {
    for (upgrade, recovery) in [
        (Point::SetAside, Point::PutBack),
        (Point::Renamed, Point::OldSidecarsRemoved),
        (Point::Published, Point::MarkerRemoved),
    ] {
        let db = Database::new(&format!("kill-recovery-{recovery:?}"));
        let before = db.bytes();
        db.upgrade_killed_at(&format!("{upgrade:?}"));

        let status = db.recovery_killed_at(recovery);
        assert_eq!(status.signal(), Some(libc::SIGKILL), "{recovery:?}");

        db.recover_by_opening();
        if recovery == Point::PutBack {
            assert!(db.bytes() == before, "the original changed");
            db.assert_old();
        } else {
            db.assert_upgraded();
        }
    }
}

/// A backup made after an interrupted upgrade holds every commit: the copy
/// finishes the recovery before it reads.
#[test]
fn a_copy_made_after_an_interrupted_upgrade_has_every_commit() {
    let db = Database::new("copy-after-kill");
    db.upgrade_killed_at(&format!("{:?}", Point::SetAside));
    let to = db.path.with_file_name("backup.db");

    copy_database(&db.path, &to, Duration::ZERO).expect("a backup");

    assert_eq!(fixtures::notes(&to, "notes").len(), IN_MAIN + IN_LOG);
}

/// The old log never goes back beside the new file, even from a staging
/// folder that has lost its marker, which the order of cleaning up never
/// leaves.
#[test]
fn an_old_log_without_the_marker_never_goes_back() {
    let db = Database::new("no-marker");
    db.upgrade_killed_at(&format!("{:?}", Point::Published));
    let staging = staging_path(&db.path);
    assert!(staging.join("original-wal").exists());
    std::fs::remove_file(staging.join("ready")).expect("remove the marker");

    recover(&db.path).expect("recover");

    assert!(!db.file("-wal").exists(), "the old log is back");
    db.assert_upgraded();
}

/// If another program has made a log of its own since the interruption, the
/// database is that program's now: it opens as it is, and what was set
/// aside is kept out of its way.
#[test]
fn a_log_made_since_the_interruption_is_not_replaced() {
    let db = Database::new("new-log");
    db.upgrade_killed_at(&format!("{:?}", Point::SetAside));
    std::fs::write(db.file("-wal"), "another program's log").expect("a new log");

    db.recover_by_opening();

    let log = std::fs::read(db.file("-wal")).expect("the new log");
    assert_eq!(log, b"another program's log");
    assert!(db.file(".interrupted-upgrade-1/original-wal").exists());
}

/// A person who restores a backup after an interrupted upgrade, as they
/// would with no upgrade, gets the backup: nothing of the old database is
/// applied to it, at whatever point the upgrade or its recovery stopped,
/// and however the backup was put there.
#[test]
fn a_backup_restored_over_an_interrupted_upgrade_is_what_opens() {
    let stops: Vec<(Point, Option<Point>)> = UPGRADE
        .map(|p| (p, None))
        .into_iter()
        .chain([
            (Point::SetAside, Some(Point::PutBack)),
            (Point::Renamed, Some(Point::OldSidecarsRemoved)),
            (Point::Published, Some(Point::MarkerRemoved)),
        ])
        .collect();
    // A main file copied with a rollback journal beside it is half a
    // transaction and no backup, so that pair is left out.
    for (kind, journal) in [
        (Backup::Other, false),
        (Backup::Other, true),
        (Backup::SameMain, false),
    ] {
        for (n, (upgrade_stops, recovery_stops)) in stops.iter().enumerate() {
            // Each way of putting it there, in turn.
            let how = [Restore::Copied, Restore::CopiedWithTime, Restore::Moved][n % 3];
            let case =
                format!("{kind:?}-{how:?}-journal-{journal}-{upgrade_stops:?}-{recovery_stops:?}");
            a_restore_is_what_opens(&case, kind, how, journal, *upgrade_stops, *recovery_stops);
        }
    }
    // The old main file's own bytes, every way, where its log is aside.
    for how in [Restore::Copied, Restore::CopiedWithTime, Restore::Moved] {
        for stop in [Point::FirstSetAside, Point::SetAside] {
            let case = format!("same-{how:?}-{stop:?}");
            a_restore_is_what_opens(&case, Backup::SameMain, how, false, stop, None);
        }
    }
}

fn a_restore_is_what_opens(
    case: &str,
    kind: Backup,
    how: Restore,
    journal: bool,
    upgrade_stops: Point,
    recovery_stops: Option<Point>,
) {
    let name = format!("restore-{case}");
    let db = if journal {
        Database::with_hot_journal(&name)
    } else {
        Database::new(&name)
    };
    let backup = db.backup(kind);
    let expected = fixtures::notes_of_copy(&backup);
    db.upgrade_killed_at(&format!("{upgrade_stops:?}"));
    if let Some(point) = recovery_stops {
        db.recovery_killed_at(point);
    }

    db.restore(&backup, how);
    drop(db.place().open(&sets()).expect("open the backup"));

    assert!(!staging_path(&db.path).exists(), "{case}");
    assert!(
        fixtures::notes(&db.path, "notes") == expected,
        "{case}: not what the backup holds; beside it: {:?}",
        db.names()
    );
    upgrade(&db.path).expect("the restored database upgrades");
}

/// What a restore takes out of the way is kept, not deleted.
#[test]
fn the_old_log_is_kept_when_a_backup_was_restored() {
    for (journal, stop, log) in [
        (false, Point::SetAside, "original-wal"),
        (true, Point::SetAside, "original-journal"),
        (true, Point::Copied, "original-journal"),
    ] {
        let name = format!("kept-{journal}-{stop:?}");
        let db = if journal {
            Database::with_hot_journal(&name)
        } else {
            Database::new(&name)
        };
        let suffix = if journal { "-journal" } else { "-wal" };
        let old = std::fs::read(db.file(suffix)).expect("the old log");
        let backup = db.backup(Backup::Other);
        db.upgrade_killed_at(&format!("{stop:?}"));

        db.restore(&backup, Restore::Copied);
        db.recover_by_opening();

        let kept = db.file(&format!(".interrupted-upgrade-1/{log}"));
        assert!(std::fs::read(kept).expect("kept") == old, "{name}");
    }
}

/// A change of permissions is no restore: a log still beside the database
/// stays there.
#[test]
fn a_log_in_place_stays_when_only_permissions_changed() {
    let db = Database::new("chmod");
    let before = db.bytes();
    db.upgrade_killed_at(&format!("{:?}", Point::Synced));
    std::fs::set_permissions(&db.path, std::fs::Permissions::from_mode(0o600)).expect("set mode");

    db.recover_by_opening();

    assert!(db.bytes() == before, "the log was taken");
    db.assert_old();
}

/// Each folder that is kept has its own name.
#[test]
fn a_second_interrupted_upgrade_does_not_replace_what_the_first_left() {
    let db = Database::new("left-twice");
    std::fs::create_dir(db.file(".interrupted-upgrade-1")).expect("an earlier one");
    db.upgrade_killed_at(&format!("{:?}", Point::SetAside));
    std::fs::write(db.file("-wal"), "another program's log").expect("a new log");

    db.recover_by_opening();

    assert!(db.file(".interrupted-upgrade-2/original-wal").exists());
}

/// A file system without `flock`.
const NO_LOCKS: Locking = Locking {
    shared: |_| Err(TryLockError::Error(ErrorKind::Unsupported.into())),
    exclusive: |_| Err(TryLockError::Error(ErrorKind::Unsupported.into())),
};

#[test]
fn a_database_opens_where_there_are_no_file_locks() {
    let db = Database::new("no-locks-open");
    let place = db.place_locking(NO_LOCKS);

    let opened = place.open(&sets()).expect("open as before");
    place.pending(&sets()).expect("pending");

    assert!(
        !guard_path(&db.path).exists(),
        "a guard that guards nothing"
    );
    drop(opened);
    db.assert_old();
}

#[test]
fn an_upgrade_where_there_are_no_file_locks_is_refused_before_it_writes() {
    let db = Database::new("no-locks-upgrade");
    let (before, names) = (db.bytes(), db.names());
    let place = db.place_locking(NO_LOCKS);

    let err = place
        .upgrade_staged(|_| panic!("the upgrade started"))
        .expect_err("refused");

    assert!(matches!(err, UpgradeError::NoFileLocks(_)), "{err}");
    let said = err.to_string();
    assert!(said.contains("move the database to a local disk"), "{said}");
    assert!(said.contains("the database was not changed"), "{said}");
    assert!(db.bytes() == before && db.names() == names);
    assert!(!guard_path(&db.path).exists(), "a file was written");
}

/// Only a file system with no locks lets an open go on without one: any
/// other failure to lock refuses it.
#[test]
fn an_open_whose_lock_fails_is_refused() {
    let db = Database::new("lock-fails");
    let place = db.place_locking(Locking {
        shared: |_| Err(TryLockError::Error(ErrorKind::Other.into())),
        ..Locking::SYSTEM
    });
    assert!(place.open(&sets()).is_err());
}

/// Two programs may find the same unfinished upgrade. The one that does not
/// finish it opens the database beside the one that did, rather than
/// waiting for an exclusive guard it no longer needs.
#[test]
fn an_open_goes_on_when_another_has_finished_the_recovery() {
    let db = Database::new("two-recoveries");
    let shared = db.place().open(&sets()).expect("the other program");
    let staging = staging_path(&db.path);
    std::fs::create_dir(&staging).expect("an unfinished upgrade");

    let opened = std::thread::scope(|s| {
        let opening = s.spawn(|| db.place().open(&sets()).map(drop));
        fixtures::moment();
        std::fs::remove_dir(&staging).expect("finished by the other");
        opening.join().expect("the open")
    });

    opened.expect("open beside the other program");
    drop(shared);
}

/// A limit: an idle connection to a file in a rollback journal mode holds
/// no lock, so the upgrade does not see it. The operator stops such
/// programs.
#[test]
fn limit_an_idle_program_in_a_rollback_journal_mode_is_not_seen() {
    let db = Database::new("limit-idle");
    Connection::open(&db.path)
        .and_then(|c| c.pragma_update(None, "journal_mode", "DELETE"))
        .expect("DELETE mode");
    let holder = db.held_by("idle");

    upgrade(&db.path).expect("the upgrade does not see the program");

    drop(holder);
    db.assert_upgraded();
}

/// A limit: a connection opened `immutable=1` takes no lock, so it is
/// neither seen nor kept out of the new file before the upgrade finishes.
#[test]
fn limit_a_program_that_takes_no_lock_is_neither_seen_nor_kept_out() {
    let db = Database::new("limit-immutable");
    let count = |table: &str| -> i64 {
        crate::open::immutable(&db.path)
            .expect("open immutable")
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .expect("read")
    };
    assert_eq!(count("notes"), IN_MAIN as i64);

    let upgrading = db.upgrade_paused_at(Point::Renamed);
    assert_eq!(count("notes_v2"), (IN_MAIN + IN_LOG) as i64);

    assert_eq!(upgrading.resume(), "upgraded");
    db.assert_upgraded();
}

/// A limit: after an interruption between setting the log aside and the
/// rename, a program that does not know the guard reads the main file
/// without its log. If it only read, recovery still gives every commit
/// back. SQLite applies whatever log sits beside a main file, so no order
/// of renames closes this.
#[test]
fn limit_a_program_without_the_guard_that_opens_first_misses_the_log() {
    let db = Database::new("limit-first");
    let before = db.bytes();
    db.upgrade_killed_at(&format!("{:?}", Point::SetAside));

    assert_eq!(fixtures::notes(&db.path, "notes").len(), IN_MAIN);

    db.recover_by_opening();
    assert!(db.main() == before.0, "the original changed");
    db.assert_old();
}

#[test]
fn the_wait_for_the_guard_ends() {
    let db = Database::new("guard-wait");
    let guard = Guard::exclusive(&db.path, Locking::SYSTEM)
        .expect("lock")
        .expect("free");
    // Held throughout: the wait gives up, for an upgrade and for an open.
    assert!(
        Guard::exclusive(&db.path, Locking::SYSTEM)
            .expect("lock")
            .is_none()
    );
    assert!(db.place().open(&sets()).is_err());

    let got = std::thread::scope(|s| {
        let waiting = s.spawn(|| {
            Guard::exclusive(&db.path, Locking::SYSTEM)
                .expect("lock")
                .is_some()
        });
        fixtures::moment();
        drop(guard);
        waiting.join().expect("the wait")
    });

    assert!(got, "a guard released during the wait is taken");
}

/// The public call: the copy is a place like the original, with its legacy
/// adoption, and the upgraded file opens as usual afterwards.
#[test]
fn a_place_upgrades_itself_through_its_copy() {
    let db = Database::new("place");
    let original = db.path.clone();

    db.place()
        .upgrade_staged(|copy| {
            assert_ne!(copy.path, original);
            copy.open(&sets()).map(drop)?;
            move_notes(&copy.path, false, || {})
        })
        .expect("upgrade");

    drop(db.place().open(&sets()).expect("open the upgraded file"));
    db.assert_upgraded();
}

/// Not a test: what a child process of these tests does.
#[test]
#[ignore = "run only as a child process of these tests"]
fn child() {
    fixtures::run_child();
}
