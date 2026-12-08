//! Spike 1 of the kkt-pro plan (2.3): the staged upgrade. Each test is one
//! of the plan's pass conditions, on the mechanism in
//! `staged_upgrade/stage.rs`. Processes that hold, write or upgrade the
//! database are this test program run again as a child (`child`), so a
//! process can be killed with no cleanup and SQLite's per-process locks
//! are real.

mod common;
#[path = "staged_upgrade/fixtures.rs"]
mod fixtures;
#[path = "common/home.rs"]
mod home;
#[path = "staged_upgrade/stage.rs"]
mod stage;

use fixtures::{CHECKPOINTED, IN_WAL};
use home::OwnHome;
use kkt_scratch as scratch;
use stage::{OpenRefused, Point, Recovered, Refusal, Step, UpgradeError};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};

/// Not a test: what a child process does (see `fixtures::run_child`).
#[test]
#[ignore = "run only as a child process of these tests"]
fn child() {
    fixtures::run_child();
}

/// A database with `CHECKPOINTED` messages in its main file and `IN_WAL`
/// more committed only in its `-wal`, left by a killed writer.
fn source(dir: &scratch::Dir) -> PathBuf {
    let db = dir.join("kkt.db");
    fixtures::current(&db);
    fixtures::crash_with_wal_commits(&db);
    db
}

fn all_messages() -> usize {
    (CHECKPOINTED + IN_WAL) as usize
}

/// What the source holds: every message, with those only in the `-wal`.
fn expected(db: &Path, dir: &Path) -> Vec<(i64, String)> {
    let main_only = fixtures::messages_of_copy(db, dir, "messages", false);
    assert_eq!(
        main_only.len(),
        CHECKPOINTED as usize,
        "the main file alone"
    );
    let all = fixtures::messages_of_copy(db, dir, "messages", true);
    assert_eq!(all.len(), all_messages(), "with the -wal");
    all
}

fn assert_upgraded(db: &Path, expected: &[(i64, String)]) {
    assert!(!stage::staging_path(db).exists(), "no staging folder");
    assert!(
        !fixtures::has_table(db, "messages"),
        "the old table is gone"
    );
    assert_eq!(fixtures::messages(db, "messages_v2"), expected);
}

#[test]
fn commits_only_in_the_wal_are_kept() {
    let dir = scratch::Dir::new("staged-wal-only");
    let db = source(&dir);
    let expected = expected(&db, &dir);

    fixtures::upgrade(&db, None, false).expect("upgrade");

    assert!(!stage::wal(&db).exists() && !stage::shm(&db).exists());
    let (_guard, recovered) = stage::guarded(&db).expect("open after");
    assert_eq!(recovered, Recovered::Nothing);
    assert_upgraded(&db, &expected);
}

#[test]
fn a_0_10_0_file_is_adopted_on_the_copy() {
    let dir = scratch::Dir::new("staged-0-10-0");
    let db = dir.join("kkt.db");
    fixtures::v0_10_0(&db);
    fixtures::crash_with_wal_commits(&db);
    let expected = expected(&db, &dir);
    let before = fixtures::hashes(&db);

    // A failed check after the adoption and the core's migrations: the
    // original is still a 0.10.0 file.
    let err = fixtures::upgrade(&db, None, true).expect_err("the check fails");
    assert!(
        matches!(
            err,
            UpgradeError::NotChanged {
                step: Step::Upgrade,
                ..
            }
        ),
        "{err}"
    );
    assert_eq!(fixtures::hashes(&db), before);

    fixtures::upgrade(&db, None, false).expect("upgrade");
    assert_upgraded(&db, &expected);
}

#[test]
fn a_failure_before_publication_leaves_the_original() {
    for step in [
        Step::Copy,
        Step::Upgrade,
        Step::CloseAndSync,
        Step::SetAside,
    ] {
        let dir = scratch::Dir::new(&format!("staged-fail-{step:?}"));
        let db = source(&dir);
        let before = fixtures::hashes(&db);

        let err = fixtures::upgrade(&db, Some(step), false).expect_err("injected");

        match &err {
            UpgradeError::NotChanged { step: failed, .. } => assert_eq!(*failed, step),
            other => panic!("{step:?}: {other}"),
        }
        assert!(
            err.to_string().contains("the database was not changed"),
            "{err}"
        );
        assert_eq!(fixtures::hashes(&db), before, "{step:?}");
        assert!(!stage::staging_path(&db).exists(), "{step:?}");
    }
}

#[test]
fn a_failed_check_leaves_the_original() {
    let dir = scratch::Dir::new("staged-check");
    let db = source(&dir);
    let before = fixtures::hashes(&db);

    let err = fixtures::upgrade(&db, None, true).expect_err("the check fails");

    match &err {
        UpgradeError::NotChanged {
            step: Step::Upgrade,
            cause,
        } => assert!(cause.contains("a message was not carried"), "{cause}"),
        other => panic!("{other}"),
    }
    assert!(err.to_string().contains("the database was not changed"));
    assert_eq!(fixtures::hashes(&db), before);
    assert!(!stage::staging_path(&db).exists());
}

#[test]
fn a_process_holding_the_guard_makes_the_upgrade_refuse() {
    let dir = scratch::Dir::new("staged-guard-held");
    let db = source(&dir);
    let holder = fixtures::guard_holder(&db);
    let before = fixtures::hashes(&db);

    let err = fixtures::upgrade(&db, None, false).expect_err("refused");

    assert!(
        matches!(err, UpgradeError::Refused(Refusal::GuardHeld)),
        "{err}"
    );
    assert_eq!(fixtures::hashes(&db), before);
    drop(holder);
}

#[test]
fn an_open_during_the_upgrade_is_refused() {
    // Every point to the end, the rename and its folder sync included.
    for point in Point::UPGRADE {
        let dir = scratch::Dir::new(&format!("staged-open-during-{}", point.name()));
        let db = source(&dir);
        let expected = expected(&db, &dir);
        let upgrading = fixtures::upgrade_paused_at(&db, point);

        // A kkt open, which takes the guard.
        assert!(
            matches!(stage::guarded(&db), Err(OpenRefused::Upgrading)),
            "{point:?}"
        );
        // A plain SQLite client of another process, which ignores the
        // guard but takes SQLite's default locks, is refused by those
        // locks, which the upgrade holds. A client that takes no lock
        // (`immutable=1`) is not refused; see the limit tests.
        let plain = rusqlite::Connection::open(&db).and_then(|c| {
            c.busy_timeout(std::time::Duration::ZERO)?;
            c.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
                r.get::<_, i64>(0)
            })
        });
        assert!(plain.is_err(), "{point:?}: a plain client read {plain:?}");

        let (said, status) = upgrading.resume();
        assert!(status.success(), "{point:?}: {said}");
        assert!(said.contains("upgraded"), "{point:?}: {said}");
        let _guard = stage::guarded(&db).expect("open after");
        assert_upgraded(&db, &expected);
    }
}

#[test]
fn a_plain_sqlite_client_makes_the_upgrade_refuse() {
    for in_transaction in [false, true] {
        let dir = scratch::Dir::new(&format!("staged-plain-{in_transaction}"));
        let db = source(&dir);
        let client = fixtures::plain_client(&db, in_transaction);
        let before = fixtures::hashes(&db);

        let err = fixtures::upgrade(&db, None, false).expect_err("refused");

        assert!(
            matches!(err, UpgradeError::Refused(Refusal::InUse(_))),
            "{err}"
        );
        assert_eq!(fixtures::hashes(&db).main_and_wal(), before.main_and_wal());
        assert!(!stage::staging_path(&db).exists());
        drop(client);
    }
}

#[test]
fn a_kkt_db_sqlite_open_without_the_guard_makes_the_upgrade_refuse() {
    let dir = scratch::Dir::new("staged-kkt-open");
    let db = source(&dir);
    let client = fixtures::kkt_client(&db);
    let before = fixtures::hashes(&db);

    let err = fixtures::upgrade(&db, None, false).expect_err("refused");

    assert!(
        matches!(err, UpgradeError::Refused(Refusal::InUse(_))),
        "{err}"
    );
    assert_eq!(fixtures::hashes(&db).main_and_wal(), before.main_and_wal());
    drop(client);
}

/// `kkt serve` built from this tree opens the database exactly as 1.1.0
/// did (kkt-db-sqlite is unchanged since v1.1.0, and takes no guard).
/// `KKT_SPIKE_KKT_1_1_0` may name a 1.1.0 `kkt` to run as well.
#[tokio::test]
async fn a_running_kkt_serve_makes_the_upgrade_refuse() {
    let mut programs = vec![PathBuf::from(env!("CARGO_BIN_EXE_kkt"))];
    if let Ok(old) = std::env::var("KKT_SPIKE_KKT_1_1_0") {
        programs.push(PathBuf::from(old));
    }
    for (i, program) in programs.into_iter().enumerate() {
        let home = scratch::Dir::new(&format!("staged-serve-{i}"));
        let db = home.join("kkt.db");
        let db_arg = db.display().to_string();
        let (server, _) = common::serving::start_quiet(|_| {
            let mut command = tokio::process::Command::new(&program);
            command
                .args(["serve", "--no-access-key", "--db", &db_arg])
                .own_home(&home)
                .kill_on_drop(true);
            command
        })
        .await;
        assert!(
            stage::shm(&db).exists(),
            "{} has the database open in WAL mode",
            program.display()
        );
        let before = fixtures::hashes(&db);

        let err = fixtures::upgrade(&db, None, false).expect_err("refused");

        assert!(
            matches!(err, UpgradeError::Refused(Refusal::InUse(_))),
            "{}: {err}",
            program.display()
        );
        assert_eq!(fixtures::hashes(&db).main_and_wal(), before.main_and_wal());
        assert!(!stage::staging_path(&db).exists());
        drop(server);
    }
}

#[test]
fn a_process_killed_mid_upgrade_leaves_the_old_database_or_the_upgrade() {
    for point in Point::UPGRADE {
        let dir = scratch::Dir::new(&format!("staged-kill-{}", point.name()));
        let db = source(&dir);
        let expected = expected(&db, &dir);
        let before = fixtures::hashes(&db);

        let status = fixtures::upgrade_killed_at(&db, point);
        assert_eq!(status.signal(), Some(libc::SIGKILL), "{point:?}");
        if point == Point::DuringMigration {
            // Killed inside the checked migration's live transaction.
            assert!(
                stage::staging_path(&db).join("main.db-journal").exists(),
                "a rollback journal beside the copy"
            );
        }

        let (_guard, recovered) = stage::guarded(&db).expect("the next open");
        let wanted = match point {
            Point::AfterCopy | Point::DuringMigration | Point::AfterSetAside => {
                Recovered::RolledBack
            }
            Point::BeforeFolderSync | Point::BeforeCleanup | Point::AfterOldSidecarsRemoved => {
                Recovered::RolledForward
            }
            Point::AfterMarkerRemoved => Recovered::Cleared,
            Point::AfterPutBack => unreachable!("not an upgrade's point"),
        };
        assert_eq!(recovered, wanted, "{point:?}");
        if wanted == Recovered::RolledBack {
            assert_old(&db, &before, &expected);
        } else {
            assert_upgraded(&db, &expected);
        }
    }
}

/// The original, as it was, with every commit.
fn assert_old(db: &Path, before: &fixtures::Hashes, expected: &[(i64, String)]) {
    assert!(!stage::staging_path(db).exists(), "no staging folder");
    assert_eq!(fixtures::hashes(db).main_and_wal(), before.main_and_wal());
    assert!(!fixtures::has_table(db, "messages_v2"));
    assert_eq!(fixtures::messages(db, "messages"), expected);
}

/// Recovery killed during its own cleanup, both ways: the next open still
/// gets the old database with every commit, or the upgrade.
#[test]
fn recovery_killed_during_its_own_cleanup_still_ends_old_or_upgraded() {
    for point in [Point::AfterOldSidecarsRemoved, Point::AfterMarkerRemoved] {
        let dir = scratch::Dir::new(&format!("staged-recover-forward-{}", point.name()));
        let db = source(&dir);
        let expected = expected(&db, &dir);
        fixtures::upgrade_killed_at(&db, Point::BeforeCleanup);

        let status = fixtures::recovery_killed_at(&db, point);
        assert_eq!(status.signal(), Some(libc::SIGKILL), "{point:?}");

        let _guard = stage::guarded(&db).expect("the next open");
        assert_upgraded(&db, &expected);
    }

    let dir = scratch::Dir::new("staged-recover-back");
    let db = source(&dir);
    let expected = expected(&db, &dir);
    let before = fixtures::hashes(&db);
    fixtures::upgrade_killed_at(&db, Point::AfterSetAside);

    let status = fixtures::recovery_killed_at(&db, Point::AfterPutBack);
    assert_eq!(status.signal(), Some(libc::SIGKILL));

    let (_guard, recovered) = stage::guarded(&db).expect("the next open");
    assert_eq!(recovered, Recovered::RolledBack);
    assert_old(&db, &before, &expected);
}

/// After publication, a staging folder that has lost its marker but still
/// holds the old sidecars (an interruption the ordered cleanup never makes)
/// is cleared, and the old `-wal` never goes back beside the new file.
#[test]
fn old_sidecars_without_their_marker_never_go_back() {
    let dir = scratch::Dir::new("staged-no-marker");
    let db = source(&dir);
    let expected = expected(&db, &dir);
    fixtures::upgrade_killed_at(&db, Point::BeforeCleanup);
    let staging = stage::staging_path(&db);
    assert!(staging.join("original-wal").exists());
    std::fs::remove_file(staging.join("ready")).expect("remove the marker");

    let (_guard, recovered) = stage::guarded(&db).expect("the next open");

    assert_eq!(recovered, Recovered::Cleared);
    assert!(!stage::wal(&db).exists(), "no old -wal beside the new file");
    assert_upgraded(&db, &expected);
}

/// A limit, not a pass: in rollback (DELETE) journal mode, an idle SQLite
/// connection holds no lock and no `-shm`, so the upgrade cannot see it and
/// goes ahead. It is one of the clients that take no lock; such programs
/// must be stopped by hand.
#[test]
fn limit_an_idle_client_of_a_delete_mode_file_is_not_seen() {
    let dir = scratch::Dir::new("staged-limit-delete");
    let db = dir.join("kkt.db");
    fixtures::current(&db);
    rusqlite::Connection::open(&db)
        .and_then(|c| {
            c.query_row("PRAGMA journal_mode = DELETE", [], |r| {
                r.get::<_, String>(0)
            })
        })
        .expect("DELETE mode");
    let client = fixtures::plain_client(&db, false);

    fixtures::upgrade(&db, None, false).expect("the upgrade does not see the client");
    drop(client);
}

/// A limit, not a pass: killed after the sidecars are set aside, a program
/// that ignores the guard and opens the file before any kkt process has
/// recovered it reads the old main file without its `-wal` commits.
/// Recovery afterwards still puts them back if that program only read and
/// closed. SQLite pairs whatever `-wal` sits beside a main file, so no
/// order of renames closes this window; outside programs must be kept out
/// until kkt has opened the file once.
#[test]
fn limit_a_client_that_ignores_the_guard_and_opens_first_after_a_crash() {
    let dir = scratch::Dir::new("staged-limit-first");
    let db = source(&dir);
    let expected = expected(&db, &dir);
    let before = fixtures::hashes(&db);
    fixtures::upgrade_killed_at(&db, Point::AfterSetAside);

    let seen = fixtures::messages(&db, "messages");
    assert_eq!(seen.len(), CHECKPOINTED as usize, "only the main file's");

    let (_guard, recovered) = stage::guarded(&db).expect("the next open");
    assert_eq!(recovered, Recovered::RolledBack);
    assert_old(&db, &before, &expected);
}

#[test]
fn a_failure_after_publication_says_upgraded_and_the_next_start_opens_it() {
    let dir = scratch::Dir::new("staged-after-publish");
    let db = source(&dir);
    let expected = expected(&db, &dir);

    let err = fixtures::upgrade(&db, Some(Step::Finish), false).expect_err("injected");

    assert!(matches!(err, UpgradeError::Upgraded { .. }), "{err}");
    assert!(
        err.to_string().contains("the database was upgraded"),
        "{err}"
    );
    let (_guard, recovered) = stage::guarded(&db).expect("the next start");
    assert_eq!(recovered, Recovered::RolledForward);
    let backend = fixtures::open_as_kkt(&db);
    drop(backend);
    assert_upgraded(&db, &expected);
}

/// A limit, not a pass: a connection opened `immutable=1` takes no lock,
/// even on a WAL-mode file. It does not stop the upgrade, and the fence on
/// the new file does not stop it reading between the rename and the end.
#[test]
fn limit_a_client_that_takes_no_lock_is_neither_seen_nor_fenced() {
    let dir = scratch::Dir::new("staged-limit-immutable");
    let db = source(&dir);
    let expected = expected(&db, &dir);
    let immutable = |path: &Path| {
        rusqlite::Connection::open_with_flags(
            format!("file:{}?immutable=1", path.display()),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        )
        .expect("open immutable")
    };

    // Seen? It reads the source while the upgrade runs in another process.
    let reader = immutable(&db);
    let _: i64 = reader
        .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))
        .expect("read");
    let upgrading = fixtures::upgrade_paused_at(&db, Point::BeforeFolderSync);

    // Fenced? Another immutable connection reads the new file.
    let read = immutable(&db)
        .query_row("SELECT count(*) FROM messages_v2", [], |r| {
            r.get::<_, i64>(0)
        })
        .expect("an immutable reader is not fenced");
    assert_eq!(read as usize, all_messages());

    let (said, status) = upgrading.resume();
    assert!(status.success() && said.contains("upgraded"), "{said}");
    drop(reader);
    let _guard = stage::guarded(&db).expect("open after");
    assert_upgraded(&db, &expected);
}
