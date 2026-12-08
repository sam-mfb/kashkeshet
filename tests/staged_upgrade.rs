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
    for point in [
        Point::AfterCopy,
        Point::DuringMigration,
        Point::AfterSetAside,
    ] {
        let dir = scratch::Dir::new(&format!("staged-open-during-{}", point.name()));
        let db = source(&dir);
        let expected = expected(&db, &dir);
        let upgrading = fixtures::upgrade_paused_at(&db, point);

        // A kkt open, which takes the guard.
        assert!(
            matches!(stage::guarded(&db), Err(OpenRefused::Upgrading)),
            "{point:?}"
        );
        // A plain SQLite client, which ignores the guard, is refused by
        // SQLite's own locks, which the upgrade holds.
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
    for point in Point::ALL {
        let dir = scratch::Dir::new(&format!("staged-kill-{}", point.name()));
        let db = source(&dir);
        let expected = expected(&db, &dir);
        let before = fixtures::hashes(&db);

        let status = fixtures::upgrade_killed_at(&db, point);
        assert_eq!(status.signal(), Some(libc::SIGKILL), "{point:?}");

        let (_guard, recovered) = stage::guarded(&db).expect("the next open");
        match point {
            Point::AfterCopy | Point::DuringMigration | Point::AfterSetAside => {
                assert_eq!(recovered, Recovered::RolledBack, "{point:?}");
                assert_eq!(
                    fixtures::hashes(&db).main_and_wal(),
                    before.main_and_wal(),
                    "{point:?}"
                );
                assert!(!fixtures::has_table(&db, "messages_v2"), "{point:?}");
                assert_eq!(fixtures::messages(&db, "messages"), expected, "{point:?}");
            }
            Point::BeforeFolderSync | Point::BeforeCleanup => {
                assert_eq!(recovered, Recovered::RolledForward, "{point:?}");
                assert_upgraded(&db, &expected);
            }
        }
    }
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
