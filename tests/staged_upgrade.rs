//! The staged upgrade against a real `kkt serve`: it refuses while the
//! server has the database open, and changes nothing. The upgrade itself is
//! tested in kkt-db-sqlite.

mod common;
#[path = "common/home.rs"]
mod home;

use home::OwnHome;
use kkt_db_sqlite::{Options, SqlitePlace, UpgradeError};
use kkt_scratch as scratch;
use std::path::{Path, PathBuf};

/// A `kkt` 1.1.0, which takes no guard, to run as well as this one.
/// kkt-db-sqlite's tests hold a database with the connections 1.1.0 keeps;
/// this runs the released program itself.
const OLD_KKT: &str = "KKT_TEST_KKT_1_1_0";

/// Tries to upgrade the database `kkt serve` has open, run from `program`,
/// and returns why it was refused.
async fn refused_while_serving(program: &Path, home: &scratch::Dir) -> UpgradeError {
    let db = home.join("kkt.db");
    let (server, _) = common::serving::start_quiet(|_| {
        let mut command = tokio::process::Command::new(program);
        command
            .args(["serve", "--no-access-key", "--db"])
            .arg(&db)
            .own_home(home)
            .kill_on_drop(true);
        command
    })
    .await;
    let bytes =
        || ["", "-wal"].map(|s| std::fs::read(format!("{}{s}", db.display())).expect("read"));
    let before = bytes();

    let refused = SqlitePlace::new(&db, Options::DEFAULT)
        .upgrade_staged(|_| panic!("the upgrade started"))
        .expect_err("refused");

    assert!(bytes() == before, "the database changed");
    assert!(!home.join("kkt.db.staging").exists());
    drop(server);
    refused
}

#[tokio::test]
async fn a_running_server_makes_the_upgrade_refuse() {
    let home = scratch::Dir::new("staged-serve");
    let refused = refused_while_serving(Path::new(env!("CARGO_BIN_EXE_kkt")), &home).await;
    assert!(matches!(refused, UpgradeError::GuardHeld), "{refused}");
}

#[tokio::test]
async fn a_running_1_1_0_server_makes_the_upgrade_refuse() {
    let Some(program) = std::env::var_os(OLD_KKT).map(PathBuf::from) else {
        eprintln!("not run: {OLD_KKT} names no kkt 1.1.0");
        return;
    };
    let home = scratch::Dir::new("staged-serve-1-1-0");
    let refused = refused_while_serving(&program, &home).await;
    assert!(matches!(refused, UpgradeError::InUse(_)), "{refused}");
}
