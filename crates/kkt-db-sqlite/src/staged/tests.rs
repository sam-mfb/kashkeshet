//! The staged upgrade, with a stand-in for the upgrade itself: the notes
//! are moved to a new table, checked, and the old table dropped, in one
//! transaction. The processes that hold, write or upgrade a database are
//! this test program run again (`fixtures::child`), so one can be killed
//! with no cleanup, and SQLite's locks, which belong to a process, are real.

mod fixtures;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) mod lists;

use super::{
    AttributeNotKept, CHECK, COPY, CheckPoint, FOLDER_MARK, MARK_FILE, PROBE_MARK, Point,
    SETTLE_TRIES, StepError, UpgradeError, UpgradeStep, after_publishing, staging_path,
};
use crate::guard::{Guard, Locking, guard_path};
use crate::{SqlitePlace, copy_database};
use fixtures::{
    Backup, Database, IN_LOG, IN_MAIN, WRITERS, injected, move_notes, plans_moving, plans_now,
    sets, upgrade_at,
};
use kkt_db::DbError;
use rusqlite::Connection;
use std::fs::TryLockError;
use std::io::{self, ErrorKind};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::time::Duration;

/// The points at which SQLite writes the original's log into it, in order.
const SETTLE: [Point; 3] = [Point::LogFound, Point::Settling, Point::Settled];
/// The points after those and before the copy takes the original's place.
const STAGE: [Point; 4] = [
    Point::Copied,
    Point::Upgraded,
    Point::Compacted,
    Point::Synced,
];
/// The points after the copy took the original's place.
const PUBLISH: [Point; 2] = [Point::Renamed, Point::Published];

fn every_point() -> impl Iterator<Item = Point> {
    SETTLE.into_iter().chain(STAGE).chain(PUBLISH)
}

fn upgrade(db: &Path) -> Result<(), UpgradeError> {
    upgrade_at(
        db,
        Locking::SYSTEM,
        |copy| move_notes(copy, false, || {}),
        &mut |_| Ok(()),
    )
}

/// Upgrades with a failure at `point`, after `then` there.
#[cfg(target_os = "macos")]
fn upgrade_failing_at_with(db: &Path, point: Point, then: &mut dyn FnMut()) -> UpgradeError {
    upgrade_at(
        db,
        Locking::SYSTEM,
        |copy| move_notes(copy, false, || {}),
        &mut |p| {
            if p == point {
                then();
                Err(injected())
            } else {
                Ok(())
            }
        },
    )
    .expect_err("the injected failure")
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
fn a_transaction_left_by_a_killed_program_is_undone_before_the_copy() {
    let db = Database::with_hot_journal("hot-journal");

    let err = upgrade_failing_at(&db.path, Point::Copied);
    assert!(matches!(err, UpgradeError::NotChanged { .. }), "{err}");
    db.assert_whole_and_old();

    upgrade(&db.path).expect("upgrade");
    db.assert_upgraded();
}

#[test]
fn a_failure_before_the_copy_takes_its_place_leaves_the_original() {
    for (point, step) in STAGE.into_iter().zip([
        UpgradeStep::Copy,
        UpgradeStep::Upgrade,
        UpgradeStep::Compact,
        UpgradeStep::Sync,
    ]) {
        let db = Database::new(&format!("fail-{point:?}"));

        let err = upgrade_failing_at(&db.path, point);

        assert!(
            matches!(&err, UpgradeError::NotChanged { step: failed, .. } if *failed == step),
            "{point:?}: {err}"
        );
        let said = err.to_string();
        assert!(said.contains("the database was not changed"), "{said}");
        assert!(said.contains(&step.to_string()), "{said}");
        db.assert_whole_and_old();
    }
}

#[test]
fn a_failure_before_anything_is_copied_says_it_did_not_start() {
    for point in SETTLE {
        let db = Database::new(&format!("not-started-{point:?}"));

        let err = upgrade_failing_at(&db.path, point);

        assert!(matches!(err, UpgradeError::NotStarted(_)), "{point:?}");
        assert!(
            err.to_string().contains("the database was not changed"),
            "{err}"
        );
        db.assert_old();
    }
}

/// With no log there is nothing to write into the main file, and nothing
/// opens it for writing.
#[test]
fn a_database_with_no_log_stays_byte_for_byte_until_it_is_replaced() {
    let db = Database::new("no-log");
    db.close_cleanly();
    let file = || {
        let m = std::fs::metadata(&db.path).expect("the main file");
        (m.ino(), m.ctime(), m.ctime_nsec())
    };
    let before = (db.bytes(), file());
    let mut points = Vec::new();

    upgrade_at(
        &db.path,
        Locking::SYSTEM,
        |copy| move_notes(copy, false, || {}),
        &mut |p| {
            points.push(p);
            if p == Point::Synced {
                Err(injected())
            } else {
                Ok(())
            }
        },
    )
    .expect_err("the injected failure");

    assert_eq!(points, STAGE, "SQLite opened the original");
    assert!((db.bytes(), file()) == before, "the original changed");
}

/// While SQLite writes the log into the main file it has its own files
/// there, and no others; then there are none.
#[test]
fn only_sqlites_own_files_are_beside_the_original_while_it_is_made_whole() {
    let wal = Database::new("sidecars-wal");
    let journal = Database::with_hot_journal("sidecars-journal");
    for (db, while_open) in [
        (&wal, &["kkt.db", "kkt.db-shm", "kkt.db-wal"][..]),
        (&journal, &["kkt.db"]),
    ] {
        let mut seen = Vec::new();
        upgrade_at(
            &db.path,
            Locking::SYSTEM,
            |copy| move_notes(copy, false, || {}),
            &mut |p| {
                if matches!(p, Point::Settling | Point::Settled) {
                    seen.push(db.names());
                }
                Ok(())
            },
        )
        .expect("upgrade");
        assert_eq!(seen, [while_open, &["kkt.db"]]);
    }
}

#[test]
fn a_failed_check_leaves_the_original_and_says_what_failed() {
    let db = Database::new("check");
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
    db.assert_whole_and_old();
}

/// A folder that takes no new files, as one on a full or read-only disk.
#[test]
fn a_folder_that_takes_no_files_leaves_the_original() {
    for log in [false, true] {
        let db = Database::new(&format!("no-room-{log}"));
        if !log {
            db.close_cleanly();
        }
        std::fs::write(guard_path(&db.path), "").expect("a guard file");
        let before = db.main();
        let folder = db.path.parent().expect("folder").to_path_buf();
        let access = |mode| {
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode))
                .expect("set mode")
        };

        access(0o500);
        let err = upgrade(&db.path).expect_err("no file can be made or removed");
        access(0o700);

        // The check makes the first files there, with or without a log.
        let check = UpgradeStep::Check;
        assert!(
            matches!(err, UpgradeError::NotChanged { step, .. } if step == check),
            "{err}"
        );
        assert!(db.main() == before, "the original changed");
        db.assert_old();
    }
}

#[test]
fn a_copy_that_cannot_be_removed_is_removed_by_the_next_open() {
    let db = Database::new("not-cleared");
    let copy = staging_path(&db.path).join("main.db");
    // What kkt does not undo: on macOS, where an entry of its own lets it
    // remove a file whatever the folder says, a flag on the copy.
    #[cfg(target_os = "macos")]
    let mut fixed = None;
    #[cfg(target_os = "macos")]
    let mut keep = || fixed = Some(lists::fix(&copy).expect("mark the copy immutable"));
    #[cfg(not(target_os = "macos"))]
    let keep = || {
        std::fs::set_permissions(
            staging_path(&db.path),
            std::fs::Permissions::from_mode(0o500),
        )
        .expect("set mode")
    };

    let err = upgrade_at(
        &db.path,
        Locking::SYSTEM,
        |copy| move_notes(copy, false, || {}),
        &mut |p| {
            if p == Point::Synced {
                keep();
                return Err(injected());
            }
            Ok(())
        },
    )
    .expect_err("the injected failure");

    let sync = UpgradeStep::Sync;
    assert!(
        matches!(err, UpgradeError::NotCleared { step, .. } if step == sync),
        "{err}"
    );
    assert!(copy.exists());
    #[cfg(target_os = "macos")]
    drop(fixed);
    #[cfg(not(target_os = "macos"))]
    std::fs::set_permissions(
        staging_path(&db.path),
        std::fs::Permissions::from_mode(0o700),
    )
    .expect("set mode");
    db.recover_by_opening();
    db.assert_whole_and_old();
}

#[test]
fn a_failure_after_the_copy_takes_its_place_says_upgraded() {
    for point in PUBLISH {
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
    db.assert_whole_and_old();
}

#[test]
fn the_new_file_keeps_the_old_ones_permissions() {
    // On Linux, writing to a file takes its set-group-ID bit away. macOS may
    // not let this user set it.
    let modes: &[u32] = if cfg!(target_os = "linux") {
        &[0o600, 0o640, 0o2750]
    } else {
        &[0o600, 0o640]
    };
    for &mode in modes {
        let db = Database::new(&format!("mode-{mode:o}"));
        let mut staged = None;

        upgrade_at(
            &db.path,
            Locking::SYSTEM,
            |copy| move_notes(copy, false, || {}),
            &mut |p| {
                // Its log was written into the original by now, a write too.
                if p == Point::Settled {
                    std::fs::set_permissions(&db.path, std::fs::Permissions::from_mode(mode))
                        .expect("set mode");
                }
                if p == Point::Upgraded {
                    let mode =
                        |path: &Path| std::fs::metadata(path).expect("staged").mode() & 0o777;
                    let folder = staging_path(&db.path);
                    staged = Some((mode(&folder), mode(&folder.join("main.db"))));
                }
                Ok(())
            },
        )
        .expect("upgrade");

        assert_eq!(staged, Some((0o700, 0o600)), "open to others");
        let now = std::fs::metadata(&db.path).expect("the new file").mode();
        assert_eq!(now & 0o7777, mode);
    }
}

/// Says so and returns false where the disk keeps no access lists.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn lists_kept(given: std::io::Result<()>) -> bool {
    match given {
        Ok(()) => true,
        Err(e) if e.kind() == ErrorKind::Unsupported => {
            lists::skip("access lists (ACLs)", &e);
            false
        }
        Err(e) => panic!("give an access list: {e}"),
    }
}

/// With an access list, the mode alone says too little: on Linux its group
/// bits are what the list may give at most, here to one reader and not to
/// the owning group.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn the_new_file_keeps_the_old_ones_access_list() {
    let db = Database::new("acl");
    if !lists_kept(lists::give(&db.path)) {
        return;
    }
    let before = lists::of(&db.path);
    let mode = std::fs::metadata(&db.path).expect("the old file").mode();
    assert!(before.is_some());

    upgrade(&db.path).expect("upgrade");

    assert_eq!(lists::of(&db.path), before);
    let now = std::fs::metadata(&db.path).expect("the new file").mode();
    assert_eq!(now, mode);
    db.assert_upgraded();
}

/// A folder may give each new file a list. The original was there first and
/// has none, so the copy has none, and neither has its folder at any time.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn the_new_file_inherits_no_access_list_the_old_one_did_not_have() {
    let db = Database::new("acl-inherited");
    std::fs::set_permissions(&db.path, std::fs::Permissions::from_mode(0o640)).expect("set mode");
    if !lists_kept(lists::give_new_files_in(db.path.parent().expect("folder"))) {
        return;
    }
    let beside = db.path.with_file_name("beside");
    std::fs::write(&beside, "").expect("a file");
    assert!(lists::of(&beside).is_some(), "new files inherit no list");
    let mut staged = None;

    upgrade_at(
        &db.path,
        Locking::SYSTEM,
        |copy| move_notes(copy, false, || {}),
        &mut |p| {
            if p == Point::Copied {
                let folder = staging_path(&db.path);
                staged = Some((lists::of(&folder), lists::of(&folder.join("main.db"))));
            }
            Ok(())
        },
    )
    .expect("upgrade");

    assert_eq!(staged, Some((None, None)));
    assert_eq!(lists::of(&db.path), None);
    db.assert_upgraded();
}

/// Once the copy is in place, what it lacks is said even if finishing the
/// upgrade then fails.
#[test]
fn what_the_new_file_lacks_is_said_though_the_upgrade_does_not_finish() {
    let lacking = || {
        vec![AttributeNotKept::One {
            name: "user.label".into(),
            source: ErrorKind::PermissionDenied.into(),
        }]
    };
    let failed = after_publishing(Err(injected()), lacking()).expect_err("failed");
    assert!(!failed.unchanged());
    assert!(
        matches!(failed.not_kept(), [AttributeNotKept::One { name, .. }] if name == "user.label"),
        "{failed:?}"
    );
    assert_eq!(
        after_publishing(Ok(()), lacking()).expect("finished").len(),
        1
    );
    let failed = after_publishing(Err(injected()), Vec::new()).expect_err("failed");
    assert!(matches!(failed, UpgradeError::Upgraded(_)), "{failed}");
}

/// A folder kkt made that it cannot remove stops every open, which says
/// what to do, not that the next open will manage.
#[cfg(target_os = "linux")]
#[test]
fn a_staging_folder_that_cannot_be_removed_is_named_with_what_to_do() {
    let db = Database::new("stuck");
    let folder = db.path.parent().expect("folder").to_path_buf();
    std::fs::write(guard_path(&db.path), "").expect("a guard file");
    std::fs::create_dir(staging_path(&db.path)).expect("a staging folder");
    let mark = staging_path(&db.path).join(MARK_FILE);
    std::fs::write(mark, FOLDER_MARK).expect("kkt's mark");
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).expect("set mode");
    let opened = db.place().open(&sets());
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).expect("set mode");
    // Root may remove anything.
    if let Err(e) = opened {
        let said = e.to_string();
        let staging = staging_path(&db.path).display().to_string();
        assert!(
            said.contains(&format!("could not remove {staging}")),
            "{said}"
        );
        assert!(
            said.contains(&format!("remove {staging} by hand")),
            "{said}"
        );
        assert!(said.contains("(ls -ld, and getfacl)"), "{said}");
        assert!(!said.contains("tries again"), "{said}");
    }
}

/// The check makes and removes only what has the staging folder's name, so
/// a start killed during it leaves a file or folder that every open clears
/// away; other files beside the database are never touched.
#[test]
fn the_check_uses_only_the_staging_name() {
    let db = Database::new("check-names");
    let others: Vec<_> = [".replace-check", ".replace-check-new", ".other"]
        .iter()
        .map(|suffix| db.file(suffix))
        .collect();
    for other in &others {
        std::fs::write(other, "not kkt's").expect("a file");
    }
    std::fs::create_dir(db.file(".check")).expect("a folder");

    // As a start killed during the check leaves it.
    std::fs::write(staging_path(&db.path), PROBE_MARK).expect("a file at the staging name");
    drop(db.place().open(&sets()).expect("open, and clear it away"));
    assert!(!staging_path(&db.path).exists());

    upgrade(&db.path).expect("upgrade");
    db.assert_upgraded();
    for other in &others {
        assert_eq!(std::fs::read(other).expect("still there"), b"not kkt's");
    }
    assert!(db.file(".check").is_dir());
}

/// A file at the staging folder's name that kkt did not make stays, and
/// every open and upgrade is refused with what to do, until it is moved.
#[test]
fn a_file_kkt_did_not_make_at_the_staging_name_is_kept() {
    let db = Database::new("in-the-way");
    let staging = staging_path(&db.path);
    // An empty one too: a start killed before it wrote its mark leaves
    // that, which kkt cannot tell from someone else's.
    for held in [&b"the operator's"[..], b""] {
        std::fs::write(&staging, held).expect("a file at the staging name");
        let opened = db.place().open(&sets());
        let refused = upgrade(&db.path).expect_err("refused");
        assert!(
            matches!(refused, UpgradeError::NotStarted(StepError::InTheWay(_))),
            "{refused}"
        );
        for said in [
            opened.err().expect("refused").to_string(),
            refused.to_string(),
        ] {
            assert!(
                said.contains(&format!("{} is in the way", staging.display())),
                "{said}"
            );
            assert!(said.contains("move it elsewhere"), "{said}");
            assert!(!said.contains("interrupted"), "{said}");
        }
        assert_eq!(std::fs::read(&staging).expect("still there"), held);
        std::fs::remove_file(&staging).expect("moved");
        db.assert_old();
    }
    upgrade(&db.path).expect("upgrade");
    db.assert_upgraded();
}

/// A check that fails after it made its file at the staging name, before
/// the mark is in it, or after it made the staging folder, before it is
/// usable, removes what it made, whatever it holds: here an empty file,
/// and a folder no one may enter, which cannot be given a mode either. The
/// next upgrade goes ahead.
#[test]
fn a_check_that_fails_removes_what_it_made() {
    for point in [CheckPoint::Probe, CheckPoint::Folder] {
        let db = Database::new(&format!("check-fails-{point:?}"));
        let staging = staging_path(&db.path);
        let refused = super::check_at(&db.path, &mut |at| {
            if at == CheckPoint::Entering {
                return Err(io::Error::from_raw_os_error(libc::EPERM));
            }
            if at != point {
                return Ok(());
            }
            if at == CheckPoint::Folder {
                std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o000))?;
            }
            Err(io::Error::from_raw_os_error(libc::ENOSPC))
        })
        .expect_err("the injected failure");
        assert!(
            matches!(
                refused,
                UpgradeError::NotChanged {
                    step: UpgradeStep::Check,
                    ..
                }
            ),
            "{point:?}: {refused}"
        );
        assert!(!staging.exists(), "{point:?}: left behind");
        upgrade(&db.path).expect("upgrade");
        db.assert_upgraded();
    }
}

/// A folder at the staging folder's name with no mark of kkt's is left as
/// it is, everything in it and its access list kept, whatever it holds:
/// nothing, only a file named as kkt's copy, or files and folders of its
/// own. Every open and upgrade is refused, naming it, until it is moved.
#[test]
fn a_folder_kkt_did_not_make_at_the_staging_name_is_kept() {
    let cases: [(&str, &[&str], &[&str]); 4] = [
        ("empty", &[], &[]),
        ("copy", &["main.db"], &[]),
        ("file", &["main.db", "notes.txt"], &[]),
        ("folder", &["main.db"], &["sub"]),
    ];
    for (kind, files, folders) in cases {
        let db = Database::new(&format!("folder-in-the-way-{kind}"));
        let staging = staging_path(&db.path);
        std::fs::create_dir(&staging).expect("a folder at the staging name");
        for file in files {
            std::fs::write(staging.join(file), "the operator's").expect("a file");
        }
        for sub in folders {
            std::fs::create_dir(staging.join(sub)).expect("a folder in it");
            std::fs::write(staging.join(sub).join("inside"), "the operator's").expect("a file");
        }
        give_a_list(&staging);
        let listed = lists::of(&staging);
        let held = everything_in(&staging);

        let opened = db.place().open(&sets());
        let refused = upgrade(&db.path).expect_err("refused");
        assert!(
            matches!(
                refused,
                UpgradeError::NotStarted(StepError::FolderInTheWay(_))
            ),
            "{kind}: {refused}"
        );
        let in_the_way = format!(
            "{} is in the way of kkt's upgrade, and kkt cannot tell whether it made it",
            staging.display()
        );
        for said in [
            opened.err().expect("refused").to_string(),
            refused.to_string(),
        ] {
            assert!(said.contains(&in_the_way), "{kind}: {said}");
            assert!(said.contains("elsewhere"), "{kind}: {said}");
            assert!(!said.contains("interrupted"), "{kind}: {said}");
        }
        assert_eq!(everything_in(&staging), held, "{kind}: something changed");
        assert_eq!(lists::of(&staging), listed, "{kind}: its list changed");

        std::fs::rename(&staging, db.file(".moved")).expect("moved");
        db.assert_old();
        upgrade(&db.path).expect("upgrade");
        db.assert_upgraded();
    }
}

/// A folder with kkt's mark that also holds what kkt did not make is left
/// as it is, its mark included, and the refusal names what it holds.
#[test]
fn a_marked_folder_holding_what_kkt_did_not_make_is_kept() {
    for (kind, theirs) in [("file", "notes.txt"), ("folder", "sub")] {
        let db = Database::new(&format!("marked-in-the-way-{kind}"));
        let staging = staging_path(&db.path);
        std::fs::create_dir(&staging).expect("a folder at the staging name");
        std::fs::write(staging.join(MARK_FILE), FOLDER_MARK).expect("kkt's mark");
        std::fs::write(staging.join(COPY), "a copy").expect("a copy");
        if kind == "file" {
            std::fs::write(staging.join(theirs), "the operator's").expect("a file");
        } else {
            std::fs::create_dir(staging.join(theirs)).expect("a folder in it");
        }
        let held = everything_in(&staging);

        let refused = upgrade(&db.path).expect_err("refused");

        let said = refused.to_string();
        let holds = format!(
            "{} holds {}, which kkt did not make",
            staging.display(),
            staging.join(theirs).display()
        );
        assert!(said.contains(&holds), "{kind}: {said}");
        assert_eq!(everything_in(&staging), held, "{kind}: something changed");
    }
}

/// A folder kkt left with its mark, from an upgrade that was interrupted,
/// is removed by the next open, and the upgrade goes ahead.
#[test]
fn a_marked_folder_of_kkts_names_is_removed() {
    let db = Database::new("marked-left");
    let staging = staging_path(&db.path);
    std::fs::create_dir(&staging).expect("a folder at the staging name");
    std::fs::write(staging.join(MARK_FILE), FOLDER_MARK).expect("kkt's mark");
    for name in [COPY, "main.db-journal", CHECK] {
        std::fs::write(staging.join(name), "kkt's").expect("a file");
    }

    upgrade(&db.path).expect("upgrade");

    assert!(!staging.exists());
    db.assert_upgraded();
}

/// Gives `folder` an access list, where the disk keeps them.
fn give_a_list(folder: &Path) {
    match lists::give(folder) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::Unsupported => lists::skip("access lists (ACLs)", &e),
        Err(e) => panic!("give {} a list: {e}", folder.display()),
    }
}

/// Every file under `folder`, with what it holds, and every folder.
fn everything_in(folder: &Path) -> Vec<(std::path::PathBuf, Option<Vec<u8>>)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(folder).expect("read") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            found.push((path.clone(), None));
            found.extend(everything_in(&path));
        } else {
            found.push((path.clone(), Some(std::fs::read(&path).expect("read"))));
        }
    }
    found.sort();
    found
}

/// A staging folder kkt cannot read is named, with its own permissions to
/// look at, not its folder's.
#[cfg(target_os = "linux")]
#[test]
fn a_staging_folder_that_cannot_be_read_says_so() {
    let db = Database::new("unreadable");
    let staging = staging_path(&db.path);
    std::fs::create_dir(&staging).expect("a staging folder");
    std::fs::write(staging.join(MARK_FILE), FOLDER_MARK).expect("kkt's mark");
    std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o000)).expect("set mode");
    let opened = db.place().open(&sets());
    std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o700)).expect("set mode");
    // Root may read anything.
    if let Err(e) = opened {
        let said = e.to_string();
        let staging = staging.display();
        assert!(
            said.contains(&format!("could not read {staging}")),
            "{said}"
        );
        assert!(
            said.contains(&format!(
                "access list (ACL) of {staging} (ls -ld, and getfacl)"
            )),
            "{said}"
        );
    }
}

/// A database whose name is as long as the system allows, less the longest
/// suffix SQLite or kkt puts beside it, upgrades.
#[test]
fn a_database_with_a_long_name_upgrades() {
    let mut db = Database::new("long-name");
    // 255 bytes a name, less "-journal".
    db.rename_to(&"k".repeat(247));
    upgrade(&db.path).expect("upgrade");
    db.assert_upgraded();
}

/// A check made before an upgrade holds for that upgrade alone: a second
/// one on the same lock checks again.
#[test]
fn each_upgrade_on_a_lock_is_checked_again() {
    let db = Database::new("checked-once");
    let place = db.place();
    let lock = place.lock_for_upgrade().expect("lock");
    lock.check().expect("check");
    lock.upgrade(|_| Ok(())).expect("upgrade");

    let folder = db.path.parent().expect("folder").to_path_buf();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500)).expect("set mode");
    let refused = lock.upgrade(|_| Ok(()));
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).expect("set mode");
    assert!(
        matches!(
            refused,
            Err(UpgradeError::NotChanged {
                step: UpgradeStep::Check,
                ..
            })
        ),
        "{refused:?}"
    );
}

/// Its attributes that decide nothing about access, such as a label, go
/// with it: on Linux and on macOS.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn the_new_file_keeps_the_old_ones_other_attributes() {
    let db = Database::new("attributes");
    match lists::set_attribute(&db.path, lists::LABEL, b"blue") {
        Err(e) if e.kind() == ErrorKind::Unsupported => {
            lists::skip("extended attributes", &e);
            return;
        }
        set => set.expect("a label"),
    }

    upgrade(&db.path).expect("upgrade");

    assert_eq!(
        lists::attribute(&db.path, lists::LABEL).as_deref(),
        Some(&b"blue"[..])
    );
    db.assert_upgraded();
}

/// What the upgrade did, given the work it is to do.
#[cfg(target_os = "macos")]
fn refused_without_work(db: &Database) -> UpgradeError {
    let before = (db.bytes(), db.names());
    let mut worked = false;
    let refused = upgrade_at(
        &db.path,
        Locking::SYSTEM,
        |copy| {
            worked = true;
            move_notes(copy, false, || {})
        },
        &mut |_| Ok(()),
    )
    .expect_err("refused");
    assert!(!worked, "upgraded first: {refused}");
    assert!(refused.unchanged(), "{refused}");
    assert!((db.bytes(), db.names()) == before, "{refused}");
    refused
}

/// The new file must take the old one's place, which an entry that denies
/// deleting it forbids. That is known before anything is made, and once the
/// entry is gone, the upgrade goes ahead.
#[cfg(target_os = "macos")]
#[test]
fn a_list_that_denies_replacing_the_database_is_refused_before_anything_is_made() {
    let db = Database::new("acl-deny-delete");
    let denied = match lists::deny_delete(&db.path) {
        Ok(denied) => denied,
        Err(e) if e.kind() == ErrorKind::Unsupported => {
            lists::skip("access lists (ACLs)", &e);
            return;
        }
        Err(e) => panic!("deny deleting the database: {e}"),
    };
    let listed = lists::of(&db.path);

    for _ in 0..2 {
        let refused = refused_without_work(&db);
        assert!(
            matches!(
                &refused,
                UpgradeError::NotChanged {
                    step: UpgradeStep::Check,
                    source: StepError::NotReplaceable(_),
                }
            ),
            "{refused}"
        );
        let said = refused.to_string();
        assert!(said.contains("\"everyone deny delete\""), "{said}");
        assert!(!said.contains("for a folder"), "{said}");
        assert!(said.contains("chmod -a"), "{said}");
        assert_eq!(lists::of(&db.path), listed);
    }

    drop(denied);
    upgrade(&db.path).expect("upgrade");
    db.assert_upgraded();
}

/// The upgraded copy is added to the database's folder in the database's
/// place, so a folder whose list denies either is refused first, whether
/// or not the database has a list of its own, and nothing is left there.
#[cfg(target_os = "macos")]
#[test]
fn a_folder_that_denies_replacing_the_database_is_refused_before_anything_is_made() {
    // With what macOS prints of each: `add_file` is `write`'s bit.
    for (entry, name, printed) in [
        (
            "everyone deny delete_child",
            "folder-no-delete",
            "\"everyone deny delete_child\"",
        ),
        (
            "everyone deny add_file",
            "folder-no-add",
            "\"everyone deny write\" (for a folder, kkt may not add files)",
        ),
    ] {
        for listed in [false, true] {
            let db = Database::new(&format!("{name}-{listed}"));
            if listed && !lists_kept(lists::give(&db.path)) {
                return;
            }
            // As any database opened before has; one with none is below.
            std::fs::write(guard_path(&db.path), "").expect("a guard file");
            let folder = db.path.parent().expect("folder").to_path_buf();
            let denied = match lists::deny(entry, &folder) {
                Ok(denied) => denied,
                Err(e) if e.kind() == ErrorKind::Unsupported => {
                    lists::skip("access lists (ACLs)", &e);
                    return;
                }
                Err(e) => panic!("give the folder {entry}: {e}"),
            };
            for _ in 0..2 {
                let refused = refused_without_work(&db);
                assert!(
                    matches!(
                        &refused,
                        UpgradeError::NotChanged {
                            step: UpgradeStep::Check,
                            source: StepError::NotReplaceable(_),
                        }
                    ),
                    "{entry}, listed {listed}: {refused}"
                );
                assert!(refused.to_string().contains(printed), "{refused}");
            }
            drop(denied);
            upgrade(&db.path).expect("upgrade");
            db.assert_upgraded();
        }
    }
}

/// A database never opened has no guard file, and a folder that takes no
/// new file refuses that first, which the refusal says.
#[cfg(target_os = "macos")]
#[test]
fn a_folder_that_takes_no_files_is_named_when_the_guard_cannot_be_made() {
    let db = Database::new("folder-no-guard");
    let folder = db.path.parent().expect("folder").to_path_buf();
    let _denied = match lists::deny("everyone deny add_file", &folder) {
        Ok(denied) => denied,
        Err(e) if e.kind() == ErrorKind::Unsupported => {
            lists::skip("access lists (ACLs)", &e);
            return;
        }
        Err(e) => panic!("give the folder an entry: {e}"),
    };
    let refused = refused_without_work(&db);
    assert!(
        matches!(
            &refused,
            UpgradeError::NotStarted(StepError::FolderRefused(_))
        ),
        "{refused}"
    );
    let said = refused.to_string();
    assert!(
        said.contains("must be able to make and remove files in"),
        "{said}"
    );
    assert!(
        said.contains("\"everyone deny write\" (for a folder, kkt may not add files)"),
        "{said}"
    );
}

/// A file marked immutable cannot be replaced either, nor can a file in a
/// folder so marked.
#[cfg(target_os = "macos")]
#[test]
fn an_immutable_database_is_refused_before_anything_is_made() {
    let db = Database::new("immutable");
    let fixed = lists::fix(&db.path).expect("mark it immutable");
    let refused = refused_without_work(&db);
    assert!(
        matches!(
            &refused,
            UpgradeError::NotChanged {
                step: UpgradeStep::Check,
                source: StepError::Fixed(path),
            } if *path == db.path
        ),
        "{refused}"
    );
    drop(fixed);
    upgrade(&db.path).expect("upgrade");
    db.assert_upgraded();
}

/// A list kkt gave a file of its own never keeps that file, or the folder,
/// there: neither after a failed upgrade nor at the next start.
#[cfg(target_os = "macos")]
#[test]
fn kkt_removes_its_own_files_whatever_list_they_have() {
    let db = Database::new("acl-own-files");
    let staging = staging_path(&db.path);
    let copy = staging.join("main.db");
    let mut denied = None;
    let refused = upgrade_failing_at_with(&db.path, Point::Synced, &mut || {
        denied = Some(lists::deny_delete(&copy));
    });
    let Some(Ok(_denied)) = denied else {
        match denied {
            Some(Err(e)) if e.kind() == ErrorKind::Unsupported => {
                lists::skip("access lists (ACLs)", &e);
                return;
            }
            other => panic!("deny deleting the copy: {:?}", other.map(|d| d.err())),
        }
    };
    assert!(
        matches!(
            refused,
            UpgradeError::NotChanged {
                step: UpgradeStep::Sync,
                ..
            }
        ),
        "{refused}"
    );
    assert!(!staging.exists());

    // As an upgrade killed there leaves it.
    std::fs::create_dir(&staging).expect("a staging folder");
    std::fs::write(staging.join(MARK_FILE), FOLDER_MARK).expect("kkt's mark");
    std::fs::write(&copy, "a copy").expect("a copy");
    let _left = lists::deny_delete(&copy).expect("deny deleting it");
    db.place().open(&sets()).expect("open, and clear it away");
    assert!(!staging.exists());

    // And when the database's folder denies removing what is in it.
    let folder = db.path.parent().expect("folder").to_path_buf();
    let _folder = lists::deny("everyone deny delete_child", &folder).expect("a folder entry");
    std::fs::create_dir(&staging).expect("a staging folder");
    std::fs::write(staging.join(MARK_FILE), FOLDER_MARK).expect("kkt's mark");
    std::fs::write(&copy, "a copy").expect("a copy");
    db.place().open(&sets()).expect("open, and clear it away");
    assert!(!staging.exists());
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
    let opens: [(&str, Open); 5] = [
        ("open", |place| place.open(&sets())),
        ("read-only", |place| place.open_read_only(&sets())),
        ("snapshot", |place| place.open_snapshot(&sets())),
        ("plans", |place| place.open_plans(&plans_now())),
        ("snapshot by plans", |place| {
            place.open_snapshot_plans(&plans_now())
        }),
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

/// The guard file holds nothing, and its mode gives its owner alone any
/// permission bits.
/// One already there keeps its mode.
#[test]
fn a_new_guard_file_is_its_owners_alone() {
    let db = Database::new("guard-mode");
    let mode = || {
        std::fs::metadata(guard_path(&db.path))
            .expect("the guard")
            .mode()
            & 0o777
    };
    drop(db.place().open(&sets()).expect("open"));
    assert_eq!(mode(), 0o600);

    std::fs::set_permissions(guard_path(&db.path), std::fs::Permissions::from_mode(0o644))
        .expect("set mode");
    drop(db.place().open(&sets()).expect("open again"));
    upgrade(&db.path).expect("upgrade");
    assert_eq!(mode(), 0o644);
}

/// A read makes no guard file: not beside a backup, nor beside a database
/// no open of this version has written, nor where there is no database.
#[test]
fn a_read_makes_no_guard() {
    let db = Database::new("no-guard");
    let copy = db.path.with_file_name("copy.db");
    copy_database(&db.path, &copy, Duration::ZERO).expect("a backup");
    db.place().pending(&sets()).expect("pending");
    db.place().pending_plans(&plans_now()).expect("pending");
    db.place().adoption().expect("adoption");
    assert!(!guard_path(&db.path).exists(), "a guard beside the source");

    let place = SqlitePlace::new(&copy, fixtures::options());
    drop(place.open_snapshot(&sets()).expect("snapshot"));
    drop(place.open_snapshot_plans(&plans_now()).expect("by plans"));
    place.snapshot_has_table("any").expect("its tables");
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
    for point in every_point() {
        let db = Database::new(&format!("during-{point:?}"));
        let upgrading = db.upgrade_paused_at(point);

        let opened = db.place().open(&sets()).map(drop);
        assert!(
            matches!(&opened, Err(DbError::Backend(m)) if m.contains("is upgrading this database")),
            "{point:?}: {opened:?}"
        );
        // Another program, which ignores the guard but takes SQLite's
        // default locks, is refused by those from the copy on. What becomes
        // of one that comes before is `a_program_that_comes_*`.
        if !SETTLE.contains(&point) {
            let read = Connection::open(&db.path).and_then(|c| {
                c.busy_timeout(Duration::ZERO)?;
                c.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
                    r.get::<_, i64>(0)
                })
            });
            assert!(read.is_err(), "{point:?}: another program read {read:?}");
        }

        assert_eq!(upgrading.resume(), "upgraded", "{point:?}");
        db.assert_upgraded();
    }
}

/// Upgrades with another program, `how` of `WRITERS`, coming and committing
/// a note at `point`, the first `times` the upgrade passes it.
fn upgrade_while_written(
    db: &mut Database,
    point: Point,
    how: &str,
    times: u32,
) -> (Result<(), UpgradeError>, Option<fixtures::Held>) {
    let (path, mut left, mut stays) = (db.path.clone(), times, None);
    let upgraded = upgrade_at(
        &path,
        Locking::SYSTEM,
        |copy| move_notes(copy, false, || {}),
        &mut |p| {
            if p == point && left > 0 {
                left -= 1;
                stays = db.written_by(how);
            }
            Ok(())
        },
    );
    (upgraded, stays)
}

/// In a rollback journal mode there is no `-shm`, and only the lock on the
/// main file shows a program that is reading.
#[test]
fn a_program_reading_in_a_rollback_journal_mode_makes_the_upgrade_refuse() {
    let db = Database::new("held-reading-delete");
    in_delete_mode(&db);
    let reader = db.held_by("reading");

    let err = upgrade(&db.path).expect_err("refused");

    assert!(matches!(err, UpgradeError::InUse(_)), "{err}");
    drop(reader);
    db.assert_whole_and_old();
}

fn in_delete_mode(db: &Database) {
    Connection::open(&db.path)
        .and_then(|c| c.pragma_update(None, "journal_mode", "DELETE"))
        .expect("DELETE mode");
}

/// A log SQLite is done with can stay there, emptied or with its start
/// blanked. It holds nothing, and goes before the copy.
#[test]
fn a_log_that_holds_nothing_is_removed_before_the_copy() {
    for (suffix, blank) in [("-wal", &b""[..]), ("-journal", &[0; 512])] {
        let db = Database::new(&format!("spent{suffix}"));
        db.close_cleanly();
        std::fs::write(db.file(suffix), blank).expect("a spent log");
        let mut points = Vec::new();

        let err = upgrade_at(
            &db.path,
            Locking::SYSTEM,
            |copy| move_notes(copy, false, || {}),
            &mut |p| {
                points.push(p);
                Err(injected())
            },
        )
        .expect_err("the injected failure");

        assert_eq!(points, [Point::Copied], "{suffix}: {err}");
        db.assert_whole_and_old();
    }
}

/// Until the main file is locked, a program that does not know the guard
/// can come, as kkt 1.1.0 would. Its commits are in the upgraded database,
/// or the upgrade refuses.
#[test]
fn a_program_that_comes_before_the_locks_loses_no_commit() {
    for point in SETTLE {
        for how in WRITERS {
            let case = format!("{point:?}-{how}");
            let mut db = Database::new(&format!("comes-{case}"));

            let (upgraded, stays) = upgrade_while_written(&mut db, point, how, 1);

            if stays.is_some() {
                let err = upgraded.expect_err("in use");
                assert!(matches!(err, UpgradeError::InUse(_)), "{case}: {err}");
                assert!(!staging_path(&db.path).exists(), "{case}");
                db.assert_old();
                drop(stays);
                upgrade(&db.path).expect("upgrade once it has gone");
            } else {
                upgraded.expect(&case);
            }
            db.assert_upgraded();
        }
    }
}

#[test]
fn a_program_that_comes_to_read_before_the_locks_makes_the_upgrade_refuse() {
    let db = Database::new("comes-to-read");
    let mut reader = None;

    let err = upgrade_at(
        &db.path,
        Locking::SYSTEM,
        |copy| move_notes(copy, false, || {}),
        &mut |p| {
            if p == Point::Settling {
                reader = Some(db.held_by("read-only"));
            }
            Ok(())
        },
    )
    .expect_err("in use");

    assert!(matches!(err, UpgradeError::InUse(_)), "{err}");
    drop(reader);
    db.assert_old();
}

#[test]
fn an_upgrade_gives_up_when_there_is_always_another_log() {
    let mut db = Database::new("always-a-log");

    let (upgraded, _) =
        upgrade_while_written(&mut db, Point::Settled, "commit-and-die", SETTLE_TRIES);

    let err = upgraded.expect_err("gives up");
    assert!(
        matches!(err, UpgradeError::NotStarted(StepError::LogKeepsComing(_))),
        "{err}"
    );
    db.assert_old();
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

/// What is left is whole for any program: here one that does not know the
/// guard opens it first.
#[test]
fn an_upgrade_killed_at_any_point_leaves_the_old_database_or_the_new() {
    for point in every_point() {
        for other_first in [false, true] {
            let db = Database::new(&format!("kill-{point:?}-{other_first}"));

            let status = db.upgrade_killed_at(&format!("{point:?}"));
            assert_eq!(status.signal(), Some(libc::SIGKILL), "{point:?}");
            assert_eq!(staging_path(&db.path).exists(), !SETTLE.contains(&point));

            let new = PUBLISH.contains(&point);
            if other_first {
                let table = if new { "notes_v2" } else { "notes" };
                let seen = fixtures::notes(&db.path, table);
                assert_eq!(seen.len(), IN_MAIN + IN_LOG, "{point:?}");
            }
            db.recover_by_opening();
            if new {
                db.assert_upgraded();
            } else {
                db.assert_old();
            }
        }
    }
}

#[test]
fn an_upgrade_killed_in_its_own_transaction_leaves_the_old_database() {
    let db = Database::new("kill-in-transaction");

    let status = db.upgrade_killed_at(fixtures::IN_TRANSACTION);

    assert_eq!(status.signal(), Some(libc::SIGKILL));
    assert!(
        staging_path(&db.path).join("main.db-journal").exists(),
        "killed with the transaction open"
    );
    db.recover_by_opening();
    db.assert_whole_and_old();
}

/// A recovery that was itself cut short leaves part of the folder.
#[test]
fn a_recovery_cut_short_is_finished_by_the_next_open() {
    let db = Database::new("recovery-cut-short");
    db.upgrade_killed_at(&format!("{:?}", Point::Synced));
    std::fs::remove_file(staging_path(&db.path).join("main.db")).expect("remove the copy");

    db.recover_by_opening();

    db.assert_whole_and_old();
}

/// A backup made after an interrupted upgrade holds every commit, and the
/// copy finishes the recovery.
#[test]
fn a_copy_made_after_an_interrupted_upgrade_has_every_commit() {
    let db = Database::new("copy-after-kill");
    db.upgrade_killed_at(&format!("{:?}", Point::Synced));
    let to = db.path.with_file_name("backup.db");

    copy_database(&db.path, &to, Duration::ZERO).expect("a backup");

    assert_eq!(fixtures::notes(&to, "notes").len(), IN_MAIN + IN_LOG);
    assert!(!staging_path(&db.path).exists());
}

/// A program that does not know the guard may use the database after an
/// interruption. What it committed is in its own log, and stays.
#[test]
fn a_log_made_since_the_interruption_is_kept() {
    let mut db = Database::new("new-log");
    db.upgrade_killed_at(&format!("{:?}", Point::Synced));
    db.written_by("commit-and-die");
    assert!(std::fs::metadata(db.file("-wal")).expect("its log").len() > 0);

    db.recover_by_opening();

    db.assert_old();
}

/// A person who restores a backup after an interrupted upgrade, as they
/// would with no upgrade, gets the backup: nothing of the old database is
/// applied to it, wherever the upgrade stopped.
///
/// The one exception is kkt 1.1.0's own: a `-journal` a killed program left
/// is SQLite's to apply until SQLite has opened the database, and the
/// documented steps do not remove it. `LogFound` is that moment.
#[test]
fn a_backup_restored_over_an_interrupted_upgrade_is_what_opens() {
    // A main file copied with a rollback journal beside it is half a
    // transaction and no backup, so that pair is left out.
    for (kind, journal) in [
        (Backup::Other, false),
        (Backup::Other, true),
        (Backup::SameMain, false),
    ] {
        for stop in every_point().filter(|p| !(journal && *p == Point::LogFound)) {
            let case = format!("{kind:?}-journal-{journal}-{stop:?}");
            let name = format!("restore-{case}");
            let db = if journal {
                Database::with_hot_journal(&name)
            } else {
                Database::new(&name)
            };
            let backup = db.backup(kind);
            let expected = fixtures::notes_of_copy(&backup);
            db.upgrade_killed_at(&format!("{stop:?}"));

            db.restore(&backup);
            drop(db.place().open(&sets()).expect("open the backup"));

            assert!(!staging_path(&db.path).exists(), "{case}");
            assert!(
                fixtures::notes(&db.path, "notes") == expected,
                "{case}: not what the backup holds; beside it: {:?}",
                db.names()
            );
            upgrade(&db.path).expect("the restored database upgrades");
        }
    }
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
    in_delete_mode(&db);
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

/// A checked migration on the copy: the original moves to the new tables
/// whole, or keeps the old ones when a check fails.
#[test]
fn checked_migrations_run_on_the_copy() {
    let db = Database::new("plans");
    let plans = plans_moving(|_| Ok(()));
    let failing = plans_moving(|_| Err(DbError::Backend("a note was not moved".into())));

    let err = db
        .place()
        .upgrade_staged(|copy| copy.migrate_plans(&failing).map(drop))
        .expect_err("the check fails");
    assert!(
        matches!(&err, UpgradeError::NotChanged { step, .. } if *step == UpgradeStep::Upgrade),
        "{err}"
    );
    assert!(err.to_string().contains("a note was not moved"), "{err}");
    db.assert_whole_and_old();
    assert_eq!(db.place().pending_plans(&plans).expect("pending").len(), 1);

    db.place()
        .upgrade_staged(|copy| copy.migrate_plans(&plans).map(drop))
        .expect("upgrade");
    drop(db.place().open_plans(&plans).expect("open"));
    db.assert_upgraded();
}

/// Asking what is pending clears away what the kill left, and then the
/// upgrade can be made again.
#[test]
fn checked_migrations_killed_on_the_copy_can_be_run_again() {
    let plans = plans_moving(|_| Ok(()));
    let points = STAGE.into_iter().chain(PUBLISH).map(|p| format!("{p:?}"));
    for point in points.chain([fixtures::IN_TRANSACTION.to_string()]) {
        let db = Database::new(&format!("plans-kill-{point}"));
        let status = db.plans_killed_at(&point);
        assert_eq!(status.signal(), Some(libc::SIGKILL), "{point}");
        assert!(staging_path(&db.path).exists(), "{point}");

        let pending = db.place().pending_plans(&plans).expect("pending");

        assert!(!staging_path(&db.path).exists(), "{point}");
        let published = PUBLISH.iter().any(|p| format!("{p:?}") == point);
        assert_eq!(pending.is_empty(), published, "{point}");
        if !published {
            db.assert_old();
            db.place()
                .upgrade_staged(|copy| copy.migrate_plans(&plans).map(drop))
                .expect("upgrade");
        }
        drop(db.place().open_plans(&plans).expect("open"));
        db.assert_upgraded();
    }
}

#[test]
fn plans_are_kept_out_during_an_upgrade() {
    let db = Database::new("plans-during");
    let upgrading = db.upgrade_paused_at(Point::Copied);
    let place = db.place();

    for refused in [
        place.pending_plans(&plans_now()).map(drop),
        place.migrate_plans(&plans_now()).map(drop),
        place.open_plans(&plans_now()).map(drop),
    ] {
        assert!(
            matches!(&refused, Err(DbError::Backend(m)) if m.contains("is upgrading this database")),
            "{refused:?}"
        );
    }

    assert_eq!(upgrading.resume(), "upgraded");
    db.assert_upgraded();
}

/// Under one lock a program asks what is pending, backs the database up and
/// upgrades it, and no other open comes between, or until it lets go.
#[test]
fn a_backup_and_an_upgrade_are_made_under_one_lock() {
    let db = Database::new("one-lock");
    let plans = plans_moving(|_| Ok(()));
    let backup = db.path.with_file_name("backup.db");

    let lock = db.place().lock_for_upgrade().expect("lock");
    assert_eq!(lock.pending_plans(&plans).expect("pending").len(), 1);
    assert!(db.place().open(&sets()).is_err(), "opened under the lock");
    let second = db.place().lock_for_upgrade().map(drop);
    assert!(matches!(second, Err(UpgradeError::GuardHeld)), "{second:?}");
    lock.copy_to(&backup).expect("a backup");
    lock.upgrade(|copy| copy.migrate_plans(&plans).map(drop))
        .expect("upgrade");
    assert!(
        db.place().open_plans(&plans).is_err(),
        "opened before it went"
    );
    drop(lock);

    assert_eq!(fixtures::notes(&backup, "notes").len(), IN_MAIN + IN_LOG);
    drop(db.place().open_plans(&plans).expect("open once it ends"));
    db.assert_upgraded();
}

/// Each upgrade under one lock starts from what the last one left.
#[test]
fn a_second_upgrade_under_one_lock_starts_from_what_the_first_left() {
    let db = Database::new("twice");
    let before = db.bytes();
    let lock = db.place().lock_for_upgrade().expect("lock");
    let failing = plans_moving(|_| Err(DbError::Backend("refused".into())));
    let failed = lock.upgrade(|copy| copy.migrate_plans(&failing).map(drop));
    assert!(
        matches!(failed, Err(UpgradeError::NotChanged { .. })),
        "{failed:?}"
    );
    assert!(!staging_path(&db.path).exists());

    let plans = plans_moving(|_| Ok(()));
    let upgrade = || lock.upgrade(|copy| copy.migrate_plans(&plans).map(drop));
    upgrade().expect("after a failure");
    assert!(db.bytes() != before);
    assert!(lock.pending_plans(&plans).expect("pending").is_empty());
    upgrade().expect("after a success");
    assert!(db.place().open_plans(&plans).is_err(), "still locked");
    drop(lock);

    drop(db.place().open_plans(&plans).expect("open"));
    db.assert_upgraded();
}

/// A lock given up leaves the database as it was, and free.
#[test]
fn a_lock_given_up_changes_nothing() {
    let db = Database::new("lock-dropped");
    let before = db.bytes();

    drop(db.place().lock_for_upgrade().expect("lock"));

    assert!(db.bytes() == before, "the database changed");
    drop(db.place().open(&sets()).expect("open"));
}

/// Taking the lock clears away an interrupted upgrade, before anything is
/// read or copied.
#[test]
fn the_lock_clears_away_an_interrupted_upgrade() {
    let db = Database::new("lock-recovers");
    db.upgrade_killed_at(&format!("{:?}", Point::Synced));

    let lock = db.place().lock_for_upgrade().expect("lock");

    assert!(!staging_path(&db.path).exists());
    drop(lock);
    db.assert_whole_and_old();
}

#[test]
fn the_lock_is_refused_where_there_are_no_file_locks() {
    let db = Database::new("lock-no-locks");
    let refused = db.place_locking(NO_LOCKS).lock_for_upgrade().map(drop);
    assert!(
        matches!(refused, Err(UpgradeError::NoFileLocks(_))),
        "{refused:?}"
    );
    assert!(!guard_path(&db.path).exists(), "a file was written");
}

/// Copies of a database that holds the same are the same, byte for byte,
/// whether the latest commits were in its log or had been written into its
/// main file; one more note makes them differ.
#[test]
fn copies_of_an_unchanged_database_are_identical() {
    let mut db = Database::new("identical-copies");
    let path = db.path.clone();
    let copy = |name: &str| {
        let to = path.with_file_name(name);
        let place = SqlitePlace::new(&path, fixtures::options());
        place
            .lock_for_upgrade()
            .expect("lock")
            .copy_to(&to)
            .expect("copy");
        std::fs::read(to).expect("read")
    };
    let with_log = copy("1.db");
    assert!(with_log == copy("2.db"), "copied twice");

    db.place()
        .upgrade_staged(|_| Err(DbError::Backend("given up".into())))
        .expect_err("given up");
    assert!(!db.file("-wal").exists(), "the log is in the main file");
    assert!(with_log == copy("3.db"), "copied without its log");

    db.written_by("commit-and-die");
    assert!(with_log != copy("4.db"), "copied with a new note");
}

/// Not a test: what a child process of these tests does.
#[test]
#[ignore = "run only as a child process of these tests"]
fn child() {
    fixtures::run_child();
}

/// The names in the database's folder, to show that a refused check made
/// nothing there.
fn names_beside(db: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(db.parent().expect("a folder"))
        .expect("list the folder")
        .map(|entry| {
            entry
                .expect("an entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

/// The reads a program makes under the lock before its check, the check,
/// and letting the lock go after a refusal: what `kkt serve` does.
fn refused_check(db: &Database) -> UpgradeError {
    let lock = db.place().lock_for_upgrade().expect("lock");
    lock.pending_plans(&plans_now()).expect("pending");
    lock.adoption().expect("adoption");
    let err = lock.check().expect_err("refused");
    lock.refused().expect("let go");
    err
}

/// The check before an upgrade refuses a database another program has open,
/// before the caller backs it up, and leaves the folder as it was: no
/// guard file, and no file of SQLite's that was not there.
#[test]
fn the_check_refuses_a_database_another_program_has_open() {
    for holding in ["idle", "reading", "read-only", "like-1.1.0"] {
        let db = Database::new(&format!("check-held-{holding}"));
        let holder = db.held_by(holding);
        let (before, names) = (db.bytes(), names_beside(&db.path));
        assert!(!guard_path(&db.path).exists(), "{holding}: {names:?}");

        let err = refused_check(&db);

        assert!(matches!(err, UpgradeError::InUse(_)), "{holding}: {err}");
        assert!(err.unchanged(), "{holding}");
        let said = err.to_string();
        assert!(
            said.contains("stop every program that uses the database"),
            "{said}"
        );
        assert!(db.bytes() == before, "{holding}: the original changed");
        assert_eq!(names_beside(&db.path), names, "{holding}");
        drop(holder);
        let lock = db.place().lock_for_upgrade().expect("lock");
        lock.check().expect("checked once it has gone");
    }
}

/// A hard link would keep the old file after the rename: the check refuses
/// it and leaves the folder as it was, a guard file there before included,
/// and the upgrade goes ahead once it has gone.
#[test]
fn the_check_refuses_a_database_with_another_name() {
    let db = Database::new("check-linked");
    db.close_cleanly();
    let other = db.path.with_file_name("other-name.db");
    std::fs::hard_link(&db.path, &other).expect("a hard link");
    // The fixture's own open made one; this case starts with none.
    std::fs::remove_file(guard_path(&db.path)).expect("no guard file");
    let (before, names) = (db.bytes(), names_beside(&db.path));
    assert!(
        !names
            .iter()
            .any(|n| n.ends_with(".guard") || n.ends_with("-wal") || n.ends_with("-shm")),
        "{names:?}"
    );

    let err = refused_check(&db);

    assert!(
        matches!(
            &err,
            UpgradeError::NotChanged {
                step: UpgradeStep::Check,
                source: StepError::Linked { links: 2, .. },
            }
        ),
        "{err}"
    );
    assert!(err.unchanged());
    assert!(db.bytes() == before, "the original changed");
    assert_eq!(names_beside(&db.path), names);
    let (one, two) = (
        std::fs::metadata(&db.path).expect("the database"),
        std::fs::metadata(&other).expect("the other name"),
    );
    assert_eq!(one.ino(), two.ino(), "still one file");

    // A guard file that was there stays.
    std::fs::write(guard_path(&db.path), "").expect("a guard file");
    let names = names_beside(&db.path);
    let lock = db.place().lock_for_upgrade().expect("lock");
    // The upgrade itself checks too.
    assert!(matches!(
        lock.upgrade(|_| Ok(())),
        Err(UpgradeError::NotChanged {
            source: StepError::Linked { .. },
            ..
        })
    ));
    lock.refused().expect("let go");
    assert_eq!(names_beside(&db.path), names);

    std::fs::remove_file(&other).expect("remove the other name");
    let lock = db.place().lock_for_upgrade().expect("lock");
    lock.check().expect("checked once it has one name");
}

/// Where the check stops: a connection that holds none of SQLite's locks is
/// not seen. One to a database in a rollback journal mode holds none while
/// idle, and one that has not read the database yet holds none in any
/// mode. kkt keeps its databases in WAL mode, where an idle connection
/// that has read the database is seen
/// (`the_check_refuses_a_database_another_program_has_open`); one reading
/// in a rollback journal mode is seen too.
#[test]
fn the_check_sees_only_connections_that_hold_a_lock() {
    for (mode, holding, seen) in [
        ("DELETE", "idle", false),
        ("DELETE", "unused", false),
        ("WAL", "unused", false),
        ("DELETE", "reading", true),
    ] {
        let case = format!("{mode}-{holding}");
        let db = Database::new(&format!("check-sees-{case}"));
        if mode == "DELETE" {
            in_delete_mode(&db);
        }
        let holder = db.held_by(holding);
        let lock = db.place().lock_for_upgrade().expect("lock");

        let checked = lock.check();

        assert_eq!(checked.is_err(), seen, "{case}: {checked:?}");
        if seen {
            assert!(matches!(checked, Err(UpgradeError::InUse(_))), "{case}");
        }
        drop(lock);
        drop(holder);
    }
}

/// `upgrade_staged` lets the lock go as `kkt serve` does after a refused
/// check: the folder is as it was, with no guard file it did not find.
#[test]
fn a_refused_upgrade_staged_leaves_the_folder_as_it_was() {
    let db = Database::new("staged-refused");
    db.close_cleanly();
    let other = db.path.with_file_name("other-name.db");
    std::fs::hard_link(&db.path, &other).expect("a hard link");
    // The fixture's own open made one; this case starts with none.
    std::fs::remove_file(guard_path(&db.path)).expect("no guard file");
    let names = names_beside(&db.path);

    let err = db.place().upgrade_staged(|_| Ok(())).expect_err("refused");

    assert!(
        matches!(
            &err,
            UpgradeError::NotChanged {
                source: StepError::Linked { .. },
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(names_beside(&db.path), names);
}

/// The upgrade frees the pages of the tables it replaces; the copy is
/// compacted before it takes the original's place, so the database has no
/// free pages, holds every note, and is whole.
#[test]
fn an_upgraded_database_is_compacted() {
    let db = Database::new("compacted");
    db.close_cleanly();
    let pages = |what: &str| -> i64 {
        Connection::open(&db.path)
            .and_then(|c| c.query_row(&format!("PRAGMA {what}"), [], |r| r.get(0)))
            .expect(what)
    };
    let before = pages("page_count");

    upgrade(&db.path).expect("upgrade");

    db.assert_upgraded();
    assert_eq!(pages("freelist_count"), 0, "free pages left");
    assert!(pages("page_count") <= before, "it grew");
    let whole: String = Connection::open(&db.path)
        .and_then(|c| c.query_row("PRAGMA integrity_check", [], |r| r.get(0)))
        .expect("integrity check");
    assert_eq!(whole, "ok");
}

/// A path is bytes on Unix, valid UTF-8 or not, and SQLite is given the
/// compacted copy's name as those bytes. macOS's file systems refuse such
/// names.
#[cfg(target_os = "linux")]
#[test]
fn a_database_whose_name_is_not_utf8_is_upgraded_and_compacted() {
    use std::os::unix::ffi::OsStrExt;
    let db = Database::new("not-utf8");
    db.close_cleanly();
    let name = std::ffi::OsStr::from_bytes(b"kkt-\xff.db");
    let path = db.path.with_file_name(name);
    std::fs::rename(&db.path, &path).expect("rename");

    upgrade(&path).expect("upgrade");

    let conn = Connection::open(&path).expect("open");
    let free: i64 = conn
        .query_row("PRAGMA freelist_count", [], |r| r.get(0))
        .expect("free pages");
    assert_eq!(free, 0);
    let notes: i64 = conn
        .query_row("SELECT count(*) FROM notes_v2", [], |r| r.get(0))
        .expect("the upgraded notes");
    assert!(notes > 0);
    assert!(!staging_path(&path).exists());
}
