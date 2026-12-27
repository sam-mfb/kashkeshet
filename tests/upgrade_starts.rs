//! `kkt serve` on a database a 1.1.0 server left, as a service manager runs
//! it: again and again when it fails, and killed at any moment. What stays
//! on the disk, and which backups are still there.

mod common;
#[path = "common/home.rs"]
mod home;

use home::OwnHome;
use kkt_db_sqlite::{Options, SqlitePlace};
use kkt_scratch as scratch;
use rusqlite::Connection;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::{Child, Command};

/// A `kkt` 1.1.0, to run as well as this one (see `tests/staged_upgrade.rs`).
const OLD_KKT: &str = "KKT_TEST_KKT_1_1_0";
const KKT: &str = env!("CARGO_BIN_EXE_kkt");
const MARK: &str = "upgrade-unfinished";
/// What the check's file at the staging folder's name holds.
const CHECK_MARK: &[u8] = b"kkt upgrade check: kkt removes this file\n";
const TIMES: usize = 20;
const TIMEOUT: Duration = Duration::from_secs(120);

/// One home with a 1.1.0 database in it.
struct Install {
    home: scratch::Dir,
    db: PathBuf,
}

impl Install {
    fn new(test: &str) -> Install {
        let home = scratch::Dir::new(&format!("upgrade-starts-{test}"));
        let db = home.canonicalize().expect("the folder").join("kkt.db");
        copy_fixture(&db);
        Install { home, db }
    }

    fn sql(&self, sql: &str) {
        let conn = Connection::open(&self.db).expect("open");
        conn.pragma_update(None, "foreign_keys", "OFF")
            .expect("foreign keys off");
        conn.execute_batch(sql).expect("change the database");
    }

    /// A message in no channel: the upgrade's own check refuses it.
    fn break_it(&self) {
        self.sql(
            "INSERT INTO messages (channel_id, agent, body, created_at)
             VALUES ('ch_none', 'operator', 'lost', 't')",
        );
    }

    fn add_messages(&self, count: usize, bytes: usize) {
        self.sql(&format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {count})
             INSERT INTO messages (channel_id, agent, body, created_at)
             SELECT (SELECT id FROM channels LIMIT 1), 'operator',
                    i || ' ' || hex(zeroblob({bytes} / 2)), 't' FROM n"
        ));
    }

    fn folder(&self) -> PathBuf {
        self.db.with_file_name("upgrade-backups")
    }

    /// A backup made earlier, by this version or an older one.
    fn earlier(&self, name: &str) -> PathBuf {
        let backup = self.folder().join(name);
        std::fs::create_dir_all(&backup).expect("a backup folder");
        std::fs::write(backup.join("kashkeshet.db"), name).expect("its database");
        backup
    }

    /// `kkt serve`, from `program`, on `db`, at no address yet.
    fn serve(&self, program: &Path, db: &Path) -> Command {
        let mut command = Command::new(program);
        command
            .args(["serve", "--no-access-key"])
            .args(["--upgrade-backups-kept", "2", "--db"])
            .arg(db)
            .own_home(&self.home)
            .kill_on_drop(true);
        command
    }

    /// This version's, at an address no other server needs.
    fn this_version(&self) -> Command {
        let mut command = self.serve(Path::new(KKT), &self.db);
        command.args(["--bind", "127.0.0.1:0"]);
        command
    }

    /// Runs a start that must fail, and returns what it said.
    async fn fails(&self) -> String {
        let out = within(self.this_version().output()).await.expect("run kkt");
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!out.status.success(), "{said}");
        said
    }

    /// Starts the server on `db` and stops it once it answers.
    async fn serves(&self, program: &Path, db: &Path) {
        let (mut server, _) = common::serving::start_quiet(|_| self.serve(program, db)).await;
        server.kill().await.expect("stop kkt");
    }

    /// Starts the server and kills it as soon as `now` holds. A start that
    /// ends before that fails the test.
    async fn killed_when(&self, now: impl Fn() -> bool) {
        let mut child: Child = self
            .this_version()
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("start kkt");
        within(async {
            while !now() {
                assert!(child.try_wait().expect("ask").is_none(), "it ended first");
                tokio::task::yield_now().await;
            }
        })
        .await;
        child.kill().await.expect("kill kkt");
    }

    /// The names in the backup folder that end as `of` says, sorted.
    fn names(&self, of: impl Fn(&Path) -> bool) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(self.folder()) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .map(|e| e.expect("entry").path())
            .filter(|path| of(path))
            .map(|path| name(&path))
            .collect();
        names.sort();
        names
    }

    fn partial(&self) -> Vec<String> {
        self.names(|path| name(path).ends_with(".partial"))
    }

    fn marked(&self) -> Vec<String> {
        self.names(|path| !name(path).ends_with(".partial") && path.join(MARK).exists())
    }

    fn messages(&self) -> i64 {
        Connection::open(&self.db)
            .and_then(|c| c.query_row("SELECT count(*) FROM messages_v2", [], |r| r.get(0)))
            .expect("the upgraded messages")
    }
}

fn name(path: &Path) -> String {
    path.file_name()
        .expect("a name")
        .to_string_lossy()
        .into_owned()
}

fn copy_fixture(to: &Path) {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/migrations/v1_1_0.sqlite");
    std::fs::write(to, std::fs::read(fixture).expect("the fixture")).expect("a copy");
}

#[expect(
    clippy::disallowed_methods,
    reason = "kkt runs as a real process; this bounds the real wait so a hang fails the test"
)]
async fn within<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(TIMEOUT, work)
        .await
        .expect("kkt took too long")
}

/// Every file under `folder`, with what it holds.
fn everything(folder: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(folder).expect("list") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            found.extend(everything(&path));
            found.insert(path, Vec::new());
        } else {
            let holds = std::fs::read(&path).expect("read");
            found.insert(path, holds);
        }
    }
    found
}

/// A start that fails leaves the disk as it found it, however often it is
/// tried, and the version before can go on with the database.
#[tokio::test]
async fn failed_starts_leave_every_backup_and_take_no_space() {
    let install = Install::new("failed");
    install.break_it();
    for day in 1..=4 {
        install.earlier(&format!("kkt-202001{day:02}T000000.000Z-v1.1.0"));
    }
    let said = install.fails().await;
    assert!(said.contains("the database was not changed"), "{said}");
    assert!(
        said.contains("the previous version of kkt still opens the database"),
        "{said}"
    );
    assert!(!said.contains("the backup made before"), "{said}");
    let after_one = everything(&install.home);
    assert_eq!(install.names(|_| true).len(), 4);

    for _ in 1..TIMES {
        install.fails().await;
    }

    let after_all = everything(&install.home);
    assert!(
        after_all == after_one,
        "{:?} became {:?}",
        after_one.keys(),
        after_all.keys()
    );
    // As 1.1.0 opens it, and by 1.1.0 itself if there is one to run.
    SqlitePlace::new(&install.db, Options::DEFAULT)
        .open(&[kkt_rules::schema()])
        .expect("1.1.0's tables open");
    match std::env::var_os(OLD_KKT).map(PathBuf::from) {
        Some(old) => install.serves(&old, &install.db).await,
        None => eprintln!("not run: {OLD_KKT} names no kkt 1.1.0"),
    }
}

/// A failed start that removes the backup it made says so, after the line
/// that named it.
#[tokio::test]
async fn a_failed_starts_log_says_its_backup_was_removed() {
    let install = Install::new("removal-said");
    install.break_it();
    let said = install.fails().await;
    let made = said
        .lines()
        .find_map(|line| line.split_once("backed up the database to "))
        .and_then(|(_, rest)| rest.split_once(" before upgrading"))
        .map(|(made, _)| made.to_owned())
        .unwrap_or_else(|| panic!("no backup named in {said}"));
    assert!(!Path::new(&made).exists(), "{said}");
    let removed = format!("removed the backup {made}, since the upgrade failed");
    let at = |what: &str| {
        said.find(what)
            .unwrap_or_else(|| panic!("no {what:?} in {said}"))
    };
    assert!(at(&made) < at(&removed), "{said}");
}

/// macOS can deny deleting a file in its access list, and the upgraded file
/// must take the old one's place. Each start refuses before it backs up or
/// copies anything, and never stops a later one: once the entry is gone, the
/// next start upgrades.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_list_that_denies_replacing_the_database_stops_each_start_before_its_backup() {
    for (entry, on_folder) in [
        ("everyone deny delete", false),
        ("everyone deny delete_child", true),
    ] {
        denied_starts(entry, on_folder).await;
    }
}

#[cfg(target_os = "macos")]
async fn denied_starts(entry: &str, on_folder: bool) {
    let install = Install::new(if on_folder {
        "deny-delete-child"
    } else {
        "deny-delete"
    });
    let on = if on_folder {
        install.home.canonicalize().expect("the folder")
    } else {
        install.db.clone()
    };
    let chmod = |how: &str| {
        std::process::Command::new("/bin/chmod")
            .args([how, entry])
            .arg(&on)
            .output()
            .expect("run chmod")
    };
    let given = chmod("+a");
    if !given.status.success() {
        let said = String::from_utf8_lossy(&given.stderr);
        assert!(
            std::env::var_os("KKT_TEST_ACL_REQUIRED").is_none(),
            "KKT_TEST_ACL_REQUIRED is set, and this disk keeps no access lists: {said}"
        );
        eprintln!("SKIPPED: this disk keeps no access lists: {said}");
        return;
    }
    let held: i64 = Connection::open(&install.db)
        .and_then(|c| c.query_row("SELECT count(*) FROM messages", [], |r| r.get(0)))
        .expect("the old messages");

    let mut first = None;
    for _ in 0..3 {
        let said = install.fails().await;
        assert!(said.contains("could not replace"), "{entry}: {said}");
        assert!(said.contains("the database was not changed"), "{said}");
        assert!(!said.contains("backed up the database"), "{said}");
        assert!(!said.contains("the backup made before"), "{said}");
        assert!(install.names(|_| true).is_empty());
        let now = everything(&install.home);
        assert!(!now.keys().any(|path| name(path).contains(".staging")));
        assert!(
            first.get_or_insert(now.clone()) == &now,
            "a start left something"
        );
    }

    let taken = chmod("-a");
    assert!(taken.status.success(), "{taken:?}");
    install.serves(Path::new(KKT), &install.db).await;
    assert_eq!(install.names(|_| true).len(), 1);
    assert_eq!(install.messages(), held);
}

/// The backups folder an upgrade makes, and the database's guard file, are
/// their owner's alone, as kkt's other private files are.
#[cfg(unix)]
#[tokio::test]
async fn an_upgrade_makes_its_backups_folder_and_guard_private() {
    use std::os::unix::fs::PermissionsExt;
    let install = Install::new("private");
    let mode = |path: &Path| std::fs::metadata(path).expect("made").permissions().mode() & 0o777;

    install.serves(Path::new(KKT), &install.db).await;

    assert_eq!(install.names(|_| true).len(), 1);
    assert_eq!(mode(&install.folder()), 0o700);
    assert_eq!(mode(&install.db.with_file_name("kkt.db.guard")), 0o600);
}

/// A backups folder and guard file an earlier kkt made with wider modes,
/// owned by this user, are narrowed when kkt next uses them, and it says
/// so: here a local command, whose lines go to its error output, and then
/// a server start.
#[cfg(unix)]
#[tokio::test]
async fn wider_modes_left_by_an_earlier_kkt_are_narrowed_when_next_used() {
    use std::os::unix::fs::PermissionsExt;
    let install = Install::new("narrowed");
    let guard = install.db.with_file_name("kkt.db.guard");
    let mode = |path: &Path| std::fs::metadata(path).expect("there").permissions().mode() & 0o777;
    let widen = || {
        std::fs::create_dir_all(install.folder()).expect("a backups folder");
        std::fs::set_permissions(install.folder(), std::fs::Permissions::from_mode(0o755))
            .expect("set mode");
        std::fs::write(&guard, "").expect("a guard file");
        std::fs::set_permissions(&guard, std::fs::Permissions::from_mode(0o644)).expect("set mode");
    };
    widen();

    let mut list = Command::new(KKT);
    list.args(["agent", "list", "--db"])
        .arg(&install.db)
        .own_home(&install.home);
    let out = within(list.output()).await.expect("run kkt");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}");
    assert_eq!(mode(&install.folder()), 0o700);
    assert_eq!(mode(&guard), 0o600);
    for (path, was, now) in [(&install.folder(), "755", "700"), (&guard, "644", "600")] {
        let line = format!("changed the mode of {} from {was} to {now}", path.display());
        assert_eq!(said.matches(&line).count(), 1, "{said}");
    }

    // Upgraded now: a server start, with nothing to upgrade, uses both.
    widen();
    install.serves(Path::new(KKT), &install.db).await;
    assert_eq!(mode(&install.folder()), 0o700);
    assert_eq!(mode(&guard), 0o600);
}

/// A file at the backups folder's name is not kkt's folder: its mode is
/// left as it is, and the backup refuses it.
#[cfg(unix)]
#[tokio::test]
async fn a_file_at_the_backups_folders_name_keeps_its_mode() {
    use std::os::unix::fs::PermissionsExt;
    let install = Install::new("backups-file");
    std::fs::write(install.folder(), "the operator's").expect("a file");
    std::fs::set_permissions(install.folder(), std::fs::Permissions::from_mode(0o644))
        .expect("set mode");

    let mut list = Command::new(KKT);
    list.args(["agent", "list", "--db"])
        .arg(&install.db)
        .own_home(&install.home);
    let out = within(list.output()).await.expect("run kkt");
    let said = String::from_utf8_lossy(&out.stderr);

    assert!(!out.status.success(), "{said}");
    assert!(!said.contains("changed the mode"), "{said}");
    let mode = std::fs::metadata(install.folder())
        .expect("still there")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o644);
    assert_eq!(
        std::fs::read(install.folder()).expect("its text"),
        b"the operator's"
    );
}

/// What an upgrade can touch beside the database, with what each holds:
/// the database, its guard, SQLite's files, the staging folder and the
/// backups folder.
fn upgrade_files(install: &Install) -> BTreeMap<PathBuf, Vec<u8>> {
    let folder = install.db.parent().expect("a folder");
    everything(folder)
        .into_iter()
        .filter(|(path, _)| {
            let first = path
                .strip_prefix(folder)
                .expect("in the folder")
                .components()
                .next()
                .expect("a name")
                .as_os_str()
                .to_string_lossy()
                .into_owned();
            first.starts_with("kkt.db") || first == "upgrade-backups"
        })
        .collect()
}

/// Runs three starts that must each be refused, saying `says`, before
/// their backup, and checks that each left what an upgrade can touch as it
/// was before the first: no backup, staging folder, guard file or file of
/// SQLite's that was not there.
async fn refused_before_backup(install: &Install, says: &str) {
    let before = upgrade_files(install);
    for _ in 0..3 {
        let said = install.fails().await;
        assert!(said.contains(says), "{said}");
        assert!(said.contains("the database was not changed"), "{said}");
        assert!(!said.contains("backed up the database"), "{said}");
        assert!(!said.contains("guard file"), "{said}");
        assert!(
            upgrade_files(install) == before,
            "a start left something: {:?}",
            upgrade_files(install).keys().collect::<Vec<_>>()
        );
    }
}

/// A `sqlite3` shell that has read the database holds it open. Each start
/// says so and stops before its backup; once the shell has gone, the next
/// start upgrades it.
#[tokio::test]
async fn a_database_another_program_has_open_stops_each_start_before_its_backup() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let install = Install::new("held-by-sqlite3");
    let started = Command::new("sqlite3")
        .arg(&install.db)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let Ok(mut shell) = started else {
        eprintln!("SKIPPED: no sqlite3 command here");
        return;
    };
    let mut input = shell.stdin.take().expect("its input");
    input
        .write_all(b"SELECT count(*) FROM messages;\n")
        .await
        .expect("ask the shell");
    let mut output = BufReader::new(shell.stdout.take().expect("its output")).lines();
    let held: i64 = within(output.next_line())
        .await
        .expect("read its answer")
        .expect("an answer")
        .parse()
        .expect("a count");

    refused_before_backup(&install, "another program has the database open").await;

    drop(input);
    within(shell.wait()).await.expect("the shell's end");
    install.serves(Path::new(KKT), &install.db).await;
    assert_eq!(install.names(|_| true).len(), 1);
    assert_eq!(install.messages(), held);
}

/// The rename would leave another name with the old database: each start
/// says so and stops before its backup.
#[tokio::test]
async fn a_database_with_another_name_stops_each_start_before_its_backup() {
    let install = Install::new("hard-link");
    let other = install.db.with_file_name("other-name.db");
    std::fs::hard_link(&install.db, &other).expect("a hard link");

    refused_before_backup(&install, "has 2 names (hard links)").await;
    // A guard file that was there stays, and nothing else is made.
    std::fs::write(install.db.with_file_name("kkt.db.guard"), "").expect("a guard file");
    refused_before_backup(&install, "has 2 names (hard links)").await;

    std::fs::remove_file(&other).expect("remove the other name");
    install.serves(Path::new(KKT), &install.db).await;
    assert_eq!(install.names(|_| true).len(), 1);
}

/// A database mounted on its own, as a single file mounted into a
/// container is, cannot be renamed over: the start says so before its
/// backup. It runs in a mount namespace of its own, where this system lets
/// a user make one.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_database_mounted_on_its_own_stops_a_start_before_its_backup() {
    let install = Install::new("mounted");
    let source = install.home.join("elsewhere.db");
    std::fs::rename(&install.db, &source).expect("move the database");
    std::fs::write(&install.db, "").expect("a file to mount on");
    let allowed = Command::new("unshare")
        .args(["--user", "--map-root-user", "--mount", "true"])
        .output()
        .await;
    if !allowed.as_ref().is_ok_and(|out| out.status.success()) {
        eprintln!("SKIPPED: this system lets no user make a mount namespace: {allowed:?}");
        return;
    }
    let before = std::fs::read(&source).expect("the database");
    let files = upgrade_files(&install);

    let mut start = Command::new("unshare");
    start
        .args(["--user", "--map-root-user", "--mount", "sh", "-c"])
        .arg(r#"mount --bind "$1" "$2" && exec "$3" serve --no-access-key --bind 127.0.0.1:0 --db "$2""#)
        .args(["sh"])
        .args([&source, &install.db])
        .arg(KKT)
        .own_home(&install.home);
    let out = within(start.output()).await.expect("run kkt");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert!(!out.status.success(), "{said}");
    assert!(said.contains("is mounted on its own"), "{said}");
    assert!(said.contains("the database was not changed"), "{said}");
    assert!(!said.contains("backed up the database"), "{said}");
    assert!(install.names(|_| true).is_empty(), "{said}");
    assert!(std::fs::read(&source).expect("the database") == before);
    assert!(upgrade_files(&install) == files, "the start left something");
}

/// Killed while it upgrades, a start leaves its backup; the next one makes
/// its own and removes that one, which holds the same.
#[tokio::test]
async fn starts_killed_while_they_upgrade_leave_one_backup() {
    const MESSAGES: usize = 20_000;
    let install = Install::new("killed");
    install.add_messages(MESSAGES, 400);
    let older = [
        "kkt-20200101T000000.000Z-v1.1.0",
        "kkt-20200102T000000.000Z-v1.1.0",
    ];
    for name in older {
        install.earlier(name);
    }
    let staging = install.db.with_file_name("kkt.db.staging");
    let full = std::fs::metadata(&install.db).expect("the database").len();
    let mut while_migrating = 0;
    for n in 0..TIMES as u64 {
        // First as the copy appears, then further into its migration each
        // time: the copy outgrows the original.
        let reached = full * n / 19 + full * n / 90;
        install
            .killed_when(|| {
                std::fs::metadata(staging.join("main.db")).is_ok_and(|m| m.len() >= reached)
            })
            .await;
        while_migrating += usize::from(staging.join("main.db-journal").exists());
        assert_eq!(install.marked().len(), 1);
        assert_eq!(install.partial(), [""; 0]);
        assert_eq!(install.names(|_| true).len(), 3);
    }
    assert!(
        while_migrating > 2,
        "only {while_migrating} in the migration"
    );
    let last = install.marked();

    install.serves(Path::new(KKT), &install.db).await;

    assert_eq!(install.messages(), 27 + MESSAGES as i64);
    assert_eq!(install.marked(), [""; 0]);
    let left = install.names(|_| true);
    assert_eq!(left.len(), 2, "pruned to two: {left:?}");
    assert_eq!(left[0], older[1]);
    assert!(left[1] > last[0], "its own backup: {left:?}");
}

/// A start is killed while it upgrades, and the ones after it fail. One
/// backup was there before them, so one is there after each.
#[tokio::test]
async fn starts_that_fail_after_one_was_killed_keep_one_backup() {
    let install = Install::new("killed-then-failed");
    install.break_it();
    install.add_messages(3_000, 200);
    // The copy, which only the upgrade makes, after the backup.
    let copy = install.db.with_file_name("kkt.db.staging").join("main.db");
    install.killed_when(|| copy.exists()).await;
    let held = |name: &String| {
        let database = install.folder().join(name).join("kashkeshet.db");
        std::fs::read(database).expect("the backup")
    };
    let killed = install.marked();
    let before = held(&killed[0]);

    for _ in 0..3 {
        install.fails().await;
        let left = install.names(|_| true);
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(install.marked(), left);
        assert!(held(&left[0]) == before, "it holds something else");
    }
}

/// A start killed while it checks that the database could be replaced,
/// with its file at the staging folder's name marked, has made no backup.
/// The next start clears the file away, and when its own upgrade then
/// fails, no backup is left and the database is as it was. The start
/// waits there, as the test asks, until it is killed.
#[tokio::test]
async fn a_start_killed_during_its_check_leaves_nothing_the_next_one_keeps() {
    use std::os::unix::process::ExitStatusExt;
    let install = Install::new("killed-check");
    install.break_it();
    let before = std::fs::read(&install.db).expect("the database");
    let staging = install.db.with_file_name("kkt.db.staging");
    let never = install.home.join("never-made");

    let mut start = install.this_version();
    start
        .env(kkt_db_sqlite::testing::PAUSE_AFTER_CHECK_FILE, &never)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut child: Child = start.spawn().expect("start kkt");
    within(async {
        while std::fs::read(&staging).ok().as_deref() != Some(CHECK_MARK) {
            assert!(child.try_wait().expect("ask").is_none(), "it ended first");
            tokio::task::yield_now().await;
        }
    })
    .await;
    child.start_kill().expect("kill kkt");
    let ended = within(child.wait()).await.expect("wait for kkt");
    assert_eq!(ended.signal(), Some(9), "{ended}");

    assert_eq!(
        std::fs::read(&staging).expect("the check's file"),
        CHECK_MARK
    );
    assert!(install.names(|_| true).is_empty(), "a backup was made");

    install.fails().await;

    assert!(!staging.exists(), "the check's file is still there");
    assert!(install.names(|_| true).is_empty(), "a backup was left");
    assert!(
        std::fs::read(&install.db).expect("the database") == before,
        "it changed"
    );
}

/// An operator's file at the staging folder's name is not kkt's: every
/// start and command refuses, saying to move it, and it stays as it was.
#[tokio::test]
async fn an_operators_file_at_the_staging_name_is_kept() {
    let install = Install::new("in-the-way");
    let staging = install.db.with_file_name("kkt.db.staging");
    std::fs::write(&staging, "the operator's").expect("a file");
    let said = install.fails().await;
    let in_the_way = format!("{} is in the way", staging.display());
    assert!(said.contains(&in_the_way), "{said}");
    assert!(said.contains("move it elsewhere"), "{said}");
    assert!(install.names(|_| true).is_empty(), "a backup was made");

    std::fs::remove_file(&staging).expect("moved");
    install.serves(Path::new(KKT), &install.db).await;
    std::fs::write(&staging, "the operator's").expect("a file");
    let mut list = Command::new(KKT);
    list.args(["agent", "list", "--db"])
        .arg(&install.db)
        .own_home(&install.home);
    let out = within(list.output()).await.expect("run kkt");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{said}");
    assert!(said.contains(&in_the_way), "{said}");
    assert_eq!(
        std::fs::read(&staging).expect("still there"),
        b"the operator's"
    );
}

/// An operator's folder at the staging folder's name is not touched,
/// whether it is empty, holds only a file named as kkt's copy, or holds
/// files and folders of its own: a command refuses, naming it.
#[tokio::test]
async fn an_operators_folder_at_the_staging_name_is_kept() {
    for kind in ["empty", "copy", "more"] {
        let install = Install::new(&format!("folder-in-the-way-{kind}"));
        install.serves(Path::new(KKT), &install.db).await;
        let staging = install.db.with_file_name("kkt.db.staging");
        std::fs::create_dir(&staging).expect("a folder");
        if kind != "empty" {
            std::fs::write(staging.join("main.db"), "the operator's").expect("a file");
        }
        if kind == "more" {
            std::fs::create_dir(staging.join("sub")).expect("a folder");
            std::fs::write(staging.join("notes.txt"), "the operator's").expect("a file");
            std::fs::write(staging.join("sub").join("inside"), "the operator's").expect("a file");
        }
        let before = everything(&staging);

        let mut list = Command::new(KKT);
        list.args(["agent", "list", "--db"])
            .arg(&install.db)
            .own_home(&install.home);
        let out = within(list.output()).await.expect("run kkt");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{kind}: {said}");
        let named = format!("{} is in the way", staging.display());
        assert!(said.contains(&named), "{kind}: {said}");
        assert!(staging.is_dir(), "{kind}: the folder is gone");
        assert_eq!(everything(&staging), before, "{kind}: the folder changed");
    }
}

/// Killed while it backs up, a start leaves a partial backup, and the next
/// one removes it. A start killed before its mark is written leaves an
/// empty folder, which nothing claims and which takes no space.
#[tokio::test]
async fn starts_killed_while_they_back_up_leave_at_most_one_partial_copy() {
    let install = Install::new("killed-backup");
    install.add_messages(300, 200_000);
    let older = name(&install.earlier("kkt-20200101T000000.000Z-v1.1.0.partial"));
    let copies = || {
        install
            .names(|path| name(path).ends_with(".partial") && path.join("kashkeshet.db").exists())
    };
    let mut left_one = 0;
    for _ in 0..TIMES {
        let before = copies();
        install
            .killed_when(|| copies().iter().any(|name| !before.contains(name)))
            .await;
        let left = copies();
        assert!(left.contains(&older), "1.1.0's own was removed");
        assert!(left.len() <= 2, "{left:?}");
        left_one += left.len() - 1;
    }
    assert!(left_one > TIMES / 2, "only {left_one} were killed in time");
}

/// The person restores an older backup after a start was killed. The killed
/// start's backup may hold the only copy of what came after, so the next
/// start keeps it, even past the number of backups it keeps.
#[tokio::test]
async fn a_killed_starts_backup_that_differs_is_kept_after_a_restore() {
    let install = Install::new("restored");
    install.add_messages(3_000, 200);
    // The copy, which only the upgrade makes, after the backup.
    let copy = install.db.with_file_name("kkt.db.staging").join("main.db");
    install.killed_when(|| copy.exists()).await;
    let killed = install.marked();
    copy_fixture(&install.db);
    let older = install.earlier("kkt-20200101T000000.000Z-v1.1.0");
    let newer = install.earlier("kkt-20990101T000000.000Z-v1.1.0");

    install.serves(Path::new(KKT), &install.db).await;

    assert_eq!(install.messages(), 27);
    assert_eq!(install.marked(), [""; 0]);
    let left = install.names(|_| true);
    assert_eq!(left.len(), 3, "{left:?}");
    assert_eq!((&left[0], &left[2]), (&killed[0], &name(&newer)));
    assert!(!older.exists(), "the two newest of the others are kept");
    let kept = install.folder().join(&left[0]).join("kashkeshet.db");
    let count: i64 = Connection::open(kept)
        .and_then(|c| c.query_row("SELECT count(*) FROM messages", [], |r| r.get(0)))
        .expect("read the kept backup");
    assert_eq!(count, 27 + 3_000);
}

fn mark(backup: &Path, db: &Path) {
    std::fs::write(backup.join(MARK), db.to_str().expect("text")).expect("a mark");
}

async fn signal(server: &Child, signal: &str) {
    let pid = server.id().expect("running").to_string();
    let sent = Command::new("kill").args([signal, &pid]).status();
    assert!(sent.await.expect("run kill").success());
}

/// The first start is stopped as it prunes, its upgrade live, a second runs to its
/// end, and then the first goes on. It still knows which backup an earlier
/// start left, so it does not prune it.
#[cfg(unix)]
#[tokio::test]
async fn a_start_between_an_upgrade_and_its_pruning_takes_no_mark_off() {
    use std::os::unix::fs::MetadataExt;
    let install = Install::new("between");
    install.add_messages(3_000, 200);
    let differs = install.earlier("kkt-20200101T000000.000Z-v2.0.0");
    mark(&differs, &install.db);
    // Enough to prune that the first start is stopped before it is done.
    let older: Vec<_> = (0..2_000)
        .map(|n| {
            install.earlier(&format!(
                "kkt-20200102T00000{}.{:03}Z-v1.1.0",
                n / 1_000,
                n % 1_000
            ))
        })
        .collect();
    let inode = || std::fs::metadata(&install.db).expect("it").ino();
    let before = inode();
    let mut first = install.this_version().spawn().expect("start kkt");
    within(async {
        while older[0].exists() {
            assert!(first.try_wait().expect("ask").is_none(), "it ended first");
            tokio::task::yield_now().await;
        }
    })
    .await;
    signal(&first, "-STOP").await;
    assert!(older[1_999].exists(), "stopped too late");
    assert_ne!(inode(), before, "the upgrade is not live");

    // At an address in use, so it ends even if it is let in.
    let taken = std::net::TcpListener::bind("127.0.0.1:0").expect("an address");
    let mut second = install.serve(Path::new(KKT), &install.db);
    second
        .arg("--bind")
        .arg(taken.local_addr().expect("it").to_string());
    let out = within(second.output()).await.expect("run kkt");
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        said.contains("another kkt process is upgrading this database"),
        "{said}"
    );
    assert!(differs.join(MARK).exists(), "its mark was taken off");

    signal(&first, "-CONT").await;
    within(async {
        while !install.marked().is_empty() {
            assert!(first.try_wait().expect("ask").is_none(), "it ended first");
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(differs.exists(), "it was pruned");
    assert_eq!(
        install.names(|_| true).len(),
        3,
        "it, the newest and its own"
    );
    first.kill().await.expect("stop kkt");
}

/// Marks come off only under the lock an upgrade takes, which a start
/// cannot have while another server has the database open. It serves all
/// the same, and a later start takes them off.
#[tokio::test]
async fn a_start_beside_another_server_leaves_the_marks_and_serves() {
    let install = Install::new("beside");
    let kkt = Path::new(KKT);
    let (mut other, _) = common::serving::start_quiet(|_| install.serve(kkt, &install.db)).await;
    let left = install.folder().join(&install.names(|_| true)[0]);
    mark(&left, &install.db);

    install.serves(kkt, &install.db).await;
    assert!(left.join(MARK).exists(), "its mark was taken off");

    other.kill().await.expect("stop kkt");
    install.serves(kkt, &install.db).await;
    assert!(left.join("kashkeshet.db").exists());
    assert_eq!(install.marked(), [""; 0]);
}

/// With the clock set back, this start's own backup is the oldest by name.
#[tokio::test]
async fn a_start_never_prunes_its_own_backup() {
    let install = Install::new("clock");
    let later = [1, 2].map(|day| {
        let name = format!("kkt-209901{day:02}T000000.000Z-v1.1.0");
        install.earlier(&name);
        name
    });

    install.serves(Path::new(KKT), &install.db).await;

    let left = install.names(|_| true);
    assert_eq!(left.len(), 2, "{left:?}");
    assert!(!later.contains(&left[0]), "its own went: {left:?}");
    assert_eq!(left[1], later[1]);
}

/// Killed once the upgrade is live and before its mark is off, which is the
/// state made here: the next start has nothing to upgrade and takes it off.
/// A mark that names another database in the folder stays.
#[tokio::test]
async fn a_start_with_nothing_to_upgrade_takes_its_own_marks_off() {
    let install = Install::new("published");
    let kkt = Path::new(KKT);
    install.serves(kkt, &install.db).await;
    let own = install.folder().join(&install.names(|_| true)[0]);
    mark(&own, &install.db);
    let other_db = install.db.with_file_name("other.db");
    let others = install.earlier("kkt-20200101T000000.000Z-v2.0.0");
    // Found to differ by the start that was killed before it was done.
    let differs = install.earlier("kkt-20191231T000000.000Z-v2.0.0");
    mark(&differs, &install.db);
    let others_partial = install.earlier("kkt-20200102T000000.000Z-v2.0.0.partial");
    mark(&others, &other_db);
    mark(&others_partial, &other_db);

    install.serves(kkt, &install.db).await;

    assert!(own.join("kashkeshet.db").exists() && differs.exists());
    assert_eq!(install.marked(), [name(&others)]);
    assert!(others_partial.join(MARK).exists());

    // The other database's own start settles them: the partial one goes,
    // and the finished one differs from its backup, so it stays.
    copy_fixture(&other_db);
    install.serves(kkt, &other_db).await;
    assert!(!others_partial.exists());
    assert_eq!(install.marked(), [""; 0]);
}

/// A second start, while the first upgrades, is refused before it makes or
/// removes anything.
#[tokio::test]
async fn a_second_start_during_an_upgrade_touches_nothing() {
    let install = Install::new("second");
    let partial = install.earlier("kkt-20200101T000000.000Z-v2.0.0.partial");
    std::fs::write(partial.join(MARK), install.db.to_str().expect("text")).expect("a mark");
    let first = SqlitePlace::new(&install.db, Options::DEFAULT)
        .lock_for_upgrade()
        .expect("the first start's lock");
    let before = everything(&install.folder());

    let said = install.fails().await;

    assert!(
        said.contains("another kkt process is upgrading this database"),
        "{said}"
    );
    assert!(
        everything(&install.folder()) == before,
        "it changed something"
    );
    drop(first);
    install.serves(Path::new(KKT), &install.db).await;
    assert!(!partial.exists());
}

/// A command that writes the database upgrades a copy and leaves a backup
/// from before the upgrade.
#[tokio::test]
async fn a_command_that_writes_the_database_upgrades_it_on_a_copy() {
    let install = Install::new("command");
    let agent: String = Connection::open(&install.db)
        .and_then(|c| {
            let sql = "SELECT name FROM agents WHERE revoked_at IS NULL LIMIT 1";
            c.query_row(sql, [], |r| r.get(0))
        })
        .expect("an agent");
    let revoke = || {
        let mut command = Command::new(KKT);
        command
            .args(["agent", "revoke", &agent, "--db"])
            .arg(&install.db)
            .own_home(&install.home);
        command
    };
    let good = std::fs::read(&install.db).expect("read");
    install.break_it();
    let broken = std::fs::read(&install.db).expect("read");
    let out = within(revoke().output()).await.expect("run kkt");
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success());
    assert!(said.contains("the database was not changed"), "{said}");
    assert!(std::fs::read(&install.db).expect("read") == broken);

    std::fs::write(&install.db, good).expect("put it back");
    let out = within(revoke().output()).await.expect("run kkt");
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{said}");
    assert_eq!(install.messages(), 27);
    let kept = install.names(|_| true);
    assert_eq!(kept.len(), 1, "the command must keep its upgrade backup");
    let backup = install.folder().join(&kept[0]);
    assert!(!backup.join(MARK).exists());
    let about = std::fs::read_to_string(backup.join("about.txt")).expect("about the backup");
    assert!(about.contains("highest message ID: "), "{about}");
    assert!(said.contains("backed up the database to "), "{said}");
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("backed up the database"),
        "backup notice on stdout"
    );
}

/// A running 1.1.0 server keeps its tables: the commands refuse and say what
/// to do, and work once it has stopped.
#[tokio::test]
async fn commands_refuse_to_upgrade_under_a_running_1_1_0_server() {
    let Some(old) = std::env::var_os(OLD_KKT).map(PathBuf::from) else {
        eprintln!("not run: {OLD_KKT} names no kkt 1.1.0");
        return;
    };
    let install = Install::new("running");
    let lanes = install.lanes();
    let agent = install.agent();
    let export = install.home.join("exported");
    let run = async |args: &[&str]| {
        let mut command = Command::new(KKT);
        command
            .args(args)
            .arg("--db")
            .arg(&install.db)
            .own_home(&install.home);
        let out = within(command.output()).await.expect("run kkt");
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), said)
    };
    let commands = local_commands(&agent, &lanes, &export);

    let (mut server, _) = common::serving::start_quiet(|_| install.serve(&old, &install.db)).await;
    let before = std::fs::read(&install.db).expect("the database");
    let backups_before = install.names(|_| true);
    let page = format!("to end {agent}'s access now, hide it on the server's web page");
    for args in &commands {
        let (ok, said) = run(args).await;
        assert!(!ok, "{said}");
        assert!(
            said.contains("restart the server on this version of kkt, or stop it"),
            "{said}"
        );
        assert_eq!(said.contains(&page), args[1] == "revoke", "{said}");
        assert_eq!(std::fs::read(&install.db).expect("the database"), before);
        assert_eq!(install.names(|_| true), backups_before);
    }
    assert!(
        server.try_wait().expect("ask").is_none(),
        "the server ended"
    );
    server.kill().await.expect("stop kkt");

    for args in &commands {
        let (ok, said) = run(args).await;
        assert!(ok, "{said}");
    }
    assert_eq!(install.messages(), 27);
}

#[test]
fn opening_the_database_itself_cannot_upgrade_it() {
    let install = Install::new("open-only");
    let before = std::fs::read(&install.db).expect("the database");
    let error = kashkeshet::machine::database::open(&install.db)
        .err()
        .expect("an old database needs an upgrade");
    assert!(
        error.to_string().contains("needs a plan migration"),
        "{error}"
    );
    assert_eq!(std::fs::read(&install.db).expect("the database"), before);
    assert!(!install.folder().exists());
}

impl Install {
    fn command(&self, program: &Path) -> Command {
        let mut command = Command::new(program);
        command.own_home(&self.home).kill_on_drop(true);
        command
    }

    fn agent(&self) -> String {
        Connection::open(&self.db)
            .and_then(|c| {
                c.query_row(
                    "SELECT name FROM agents WHERE revoked_at IS NULL ORDER BY name LIMIT 1",
                    [],
                    |r| r.get(0),
                )
            })
            .expect("an agent")
    }

    fn lanes(&self) -> PathBuf {
        let lanes = self.home.join("lanes");
        std::fs::create_dir(&lanes).expect("a lanes folder");
        std::fs::write(
            lanes.join("docs.md"),
            "---\nname: docs\ndescription: The documentation\n---\n\nKeep it short.\n",
        )
        .expect("a lane");
        lanes
    }

    fn config(&self, file: &Path, keep: usize) {
        std::fs::create_dir_all(file.parent().expect("config folder")).expect("config folder");
        std::fs::write(
            file,
            format!("db = {:?}\nupgrade_backups_kept = {keep}\n", self.db),
        )
        .expect("the config");
    }

    fn completed_backup(&self) -> PathBuf {
        let kept = self.names(|path| path.join("about.txt").is_file());
        assert_eq!(kept.len(), 1, "{kept:?}");
        let backup = self.folder().join(&kept[0]);
        assert!(!backup.join(MARK).exists());
        let about = std::fs::read_to_string(backup.join("about.txt")).expect("about the backup");
        assert!(about.contains("highest message ID: "), "{about}");
        backup.join("kashkeshet.db")
    }
}

fn local_commands<'a>(agent: &'a str, lanes: &'a Path, export: &'a Path) -> [Vec<&'a str>; 4] {
    [
        vec!["agent", "list"],
        vec!["agent", "revoke", agent],
        vec!["lanes", "export", export.to_str().expect("export path")],
        vec!["lanes", "import", lanes.to_str().expect("lane path")],
    ]
}

async fn output(command: &mut Command) -> std::process::Output {
    within(command.output()).await.expect("run kkt")
}

fn passed(out: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    String::from_utf8(out.stdout.clone()).expect("text")
}

fn assert_upgrade_notice(out: &std::process::Output) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("backed up the database to "), "{stderr}");
    assert!(
        stderr.contains("upgraded the database to core 3"),
        "{stderr}"
    );
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("backed up the database"),
        "backup notice on stdout"
    );
}

async fn list_with_unwritable_upgrade_notices(test: &str, stderr: std::process::Stdio) {
    let install = Install::new(test);
    let agent = install.agent();
    let list = || {
        let mut command = install.command(Path::new(KKT));
        command.args(["agent", "list", "--db"]).arg(&install.db);
        command
    };
    let child = list()
        .stdout(std::process::Stdio::piped())
        .stderr(stderr)
        .spawn()
        .expect("run kkt with the test stderr");
    let out = within(child.wait_with_output())
        .await
        .expect("wait for kkt");
    assert!(
        out.status.success(),
        "listing the agents failed with status {}",
        out.status
    );
    let actual = passed(&out);
    assert!(
        actual.lines().any(|line| line.starts_with(&agent)),
        "{actual}"
    );
    assert_eq!(actual, passed(&output(&mut list()).await));
    assert_eq!(install.messages(), 27);
    assert_eq!(install.names(|_| true).len(), 1);
    assert!(install.completed_backup().is_file());
}

#[tokio::test]
async fn local_upgrade_completes_when_the_stderr_pipe_is_closed() {
    let (reader, writer) = std::io::pipe().expect("stderr pipe");
    drop(reader);
    list_with_unwritable_upgrade_notices("closed-stderr", writer.into()).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn local_upgrade_completes_when_stderr_returns_an_error() {
    let full = std::fs::File::options()
        .write(true)
        .open("/dev/full")
        .expect("a device that fails every write");
    list_with_unwritable_upgrade_notices("full-stderr", full.into()).await;
}

#[tokio::test]
async fn agent_list_on_a_current_database_ignores_a_missing_config_with_explicit_db() {
    let install = Install::new("current-without-config");
    install.serves(Path::new(KKT), &install.db).await;
    let before = everything(&install.folder());
    let list = || {
        let mut command = install.command(Path::new(KKT));
        command.args(["agent", "list", "--db"]).arg(&install.db);
        command
    };
    let expected = output(&mut list()).await;
    let actual = output(
        list()
            .arg("--config")
            .arg(install.home.join("missing.toml")),
    )
    .await;
    assert_eq!(passed(&actual), passed(&expected));
    assert!(actual.stderr.is_empty(), "{actual:?}");
    assert_eq!(everything(&install.folder()), before);
}

#[tokio::test]
async fn local_commands_keep_1_1_0_backups_and_stdout() {
    let old = std::env::var_os(OLD_KKT).map(PathBuf::from);
    for (index, name) in ["list", "revoke", "export", "import"]
        .into_iter()
        .enumerate()
    {
        let install = Install::new(name);
        let agent = install.agent();
        let lanes = install.lanes();
        let export = install.home.join("exported");
        let commands = local_commands(&agent, &lanes, &export);
        let args = &commands[index];
        let config = install.home.join("other.toml");
        install.config(&config, 2);
        install.config(&install.home.join(".config/kkt/config.toml"), 1);
        let earlier = install.earlier("kkt-20000101T000000.000Z-v1.1.0");
        let newer = install.earlier("kkt-20000102T000000.000Z-v1.1.0");
        let run = |program: &Path| {
            let mut command = install.command(program);
            command
                .args(args)
                .arg("--db")
                .arg(&install.db)
                .arg("--config")
                .arg(&config);
            command
        };

        let expected = if let Some(old) = &old {
            let expected = passed(&output(&mut run(old)).await);
            copy_fixture(&install.db);
            if export.exists() {
                std::fs::remove_dir_all(&export).expect("remove the test export");
            }
            Some(expected)
        } else {
            None
        };

        let out = output(&mut run(Path::new(KKT))).await;
        let actual = passed(&out);
        assert_upgrade_notice(&out);
        if let Some(expected) = expected {
            if name == "revoke" {
                // The command reports the current time of the revocation.
                let prefix = format!("revoked {agent} at ");
                assert!(expected.starts_with(&prefix), "{expected}");
                assert!(actual.starts_with(&prefix), "{actual}");
            } else {
                assert_eq!(actual, expected, "{name}");
            }
        }
        assert_eq!(install.messages(), 27);
        assert!(!earlier.exists(), "the oldest backup was pruned");
        assert!(newer.exists(), "the explicit config keeps two backups");
        let backup = install.completed_backup();
        if let Some(old) = &old {
            install.serves(old, &backup).await;
        }

        // A command on a current database keeps an earlier mark and emits
        // no upgrade notice, even when that mark belongs to this database.
        mark(backup.parent().expect("backup folder"), &install.db);
        let again = output(&mut run(Path::new(KKT))).await;
        passed(&again);
        let stderr = String::from_utf8_lossy(&again.stderr);
        assert!(!stderr.contains("upgrading the database"), "{stderr}");
        assert!(!stderr.contains("backed up the database"), "{stderr}");
        assert!(backup.parent().expect("backup folder").join(MARK).exists());
    }
}

#[tokio::test]
async fn a_backup_or_config_failure_stops_a_local_upgrade() {
    let install = Install::new("local-failures");
    let run = |config: &Path| {
        let mut command = install.command(Path::new(KKT));
        command
            .args(["agent", "list", "--db"])
            .arg(&install.db)
            .arg("--config")
            .arg(config);
        command
    };
    let before = std::fs::read(&install.db).expect("the database");
    let config = install.home.join("named.toml");
    for (keep, says) in [
        (None, "config could not be read"),
        (Some(0), "must be at least 1"),
    ] {
        if let Some(keep) = keep {
            install.config(&config, keep);
        }
        let out = output(&mut run(&config)).await;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{stderr}");
        assert!(stderr.contains(says), "{stderr}");
        assert!(out.stdout.is_empty());
        assert!(!install.folder().exists());
        assert_eq!(std::fs::read(&install.db).expect("the database"), before);
    }
    install.config(&config, 1);
    std::fs::write(install.folder(), "a file, not a folder").expect("block the backup folder");
    let out = output(&mut run(&config)).await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(
        stderr.contains("the backup failed, so the command stopped"),
        "{stderr}"
    );
    assert!(out.stdout.is_empty());
    assert_eq!(std::fs::read(&install.db).expect("the database"), before);
}

#[cfg(target_os = "linux")]
fn resumable_setup(install: &Install, program: &Path, bind: &str, lanes: &Path) -> Command {
    use kkt_setup::{Mode, Purpose, Record, Unfinished};
    use std::os::unix::fs::PermissionsExt;
    let dir = install.home.join(".config/kkt");
    let record = dir.join("setup.toml");
    if record.exists() {
        std::fs::remove_file(record).expect("reset the setup record");
    }
    let unit = install.home.join(".config/systemd/user/kashkeshet.service");
    std::fs::create_dir_all(unit.parent().expect("service folder")).expect("service folder");
    std::fs::write(unit, "[Service]\n").expect("a test unit");
    let bin = install.home.join("bin");
    std::fs::create_dir_all(&bin).expect("test command folder");
    let systemctl = bin.join("systemctl");
    std::fs::write(
        &systemctl,
        "#!/bin/sh\ncase \"$*\" in *\" stop \"*|*\" start \"*) exit 42;; esac\nexit 0\n",
    )
    .expect("a fake systemctl");
    std::fs::set_permissions(systemctl, std::fs::Permissions::from_mode(0o755))
        .expect("runnable fake systemctl");
    let path = std::env::join_paths(
        std::iter::once(bin).chain(
            std::env::var_os("PATH")
                .iter()
                .flat_map(std::env::split_paths),
        ),
    )
    .expect("test PATH");
    install.config(&dir.join("config.toml"), 1);
    let unfinished = Unfinished {
        purpose: Purpose::Service,
        tailscale: false,
        allow_hosts: vec![],
        clients: vec![],
        tailscale_login: None,
        record: Some(Record {
            mode: Mode::Service { tailscale: false },
            written_by: "1.1.0".into(),
            url: format!("http://{bind}/mcp"),
            key_file: None,
            clients: None,
        }),
    };
    std::fs::write(
        dir.join("setup-unfinished.toml"),
        unfinished.render().expect("the setup note"),
    )
    .expect("resume setup after the service install");
    let mut command = install.command(program);
    command
        .env("PATH", path)
        .args(["setup", "--no-admin-key", "--lanes"])
        .arg(lanes);
    command
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn setup_backs_up_before_importing_lanes_and_refuses_while_the_old_server_holds_the_db() {
    let Some(old) = std::env::var_os(OLD_KKT).map(PathBuf::from) else {
        eprintln!("not run: {OLD_KKT} names no kkt 1.1.0");
        return;
    };
    let install = Install::new("setup-lanes");
    let lanes = install.lanes();
    let (mut old_server, bind) =
        common::serving::start_quiet(|_| install.serve(&old, &install.db)).await;
    let before = std::fs::read(&install.db).expect("the database");
    let backups_before = install.names(|_| true);
    let refused = output(&mut resumable_setup(
        &install,
        Path::new(KKT),
        &bind,
        &lanes,
    ))
    .await;
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success(), "{refused:?}");
    assert!(
        stderr.contains("restart the server on this version of kkt, or stop it"),
        "{refused:?}"
    );
    assert_eq!(std::fs::read(&install.db).expect("the database"), before);
    assert_eq!(install.names(|_| true), backups_before);
    old_server.kill().await.expect("stop kkt");

    // The resumed setup needs a reachable server for its connection check.
    // This sibling serves another file so the database to import into is offline.
    let connection = Install::new("setup-connection");
    let (mut server, bind) =
        common::serving::start_quiet(|_| connection.serve(&old, &connection.db)).await;
    copy_fixture(&install.db);
    let expected = passed(&output(&mut resumable_setup(&install, &old, &bind, &lanes)).await);
    copy_fixture(&install.db);
    let out = output(&mut resumable_setup(
        &install,
        Path::new(KKT),
        &bind,
        &lanes,
    ))
    .await;
    assert_eq!(passed(&out), expected);
    assert_upgrade_notice(&out);
    assert_eq!(install.messages(), 27);
    server
        .kill()
        .await
        .expect("stop the connection check server");
    install.serves(&old, &install.completed_backup()).await;
}

#[tokio::test]
async fn manual_backup_and_watch_never_upgrade_the_old_database() {
    let install = Install::new("backup-and-watch");
    let before = std::fs::read(&install.db).expect("the database");
    let mut backup = install.command(Path::new(KKT));
    backup
        .arg("backup")
        .arg(install.home.join("manual"))
        .arg("--db")
        .arg(&install.db);
    passed(&output(&mut backup).await);
    assert_eq!(std::fs::read(&install.db).expect("the database"), before);
    assert!(!install.folder().exists());

    let Some(old) = std::env::var_os(OLD_KKT).map(PathBuf::from) else {
        eprintln!("not run: {OLD_KKT} names no kkt 1.1.0");
        return;
    };
    let agent = install.agent();
    let token = "act_00000000000000000000000000";
    Connection::open(&install.db)
        .expect("the old database")
        .execute(
            "UPDATE agents SET token_hash = ? WHERE name = ?",
            rusqlite::params![kkt_hash::sha256(token.as_bytes()).as_slice(), agent],
        )
        .expect("a known test avatar token");
    install.config(&install.home.join(".config/kkt/config.toml"), 1);
    let key = install.home.join("access-key");
    std::fs::write(&key, "access-0123456789abcdef0123456789abcdef").expect("test access key");
    let (mut server, bind) = common::serving::start_quiet(|_| {
        let mut command = install.command(&old);
        command
            .args(["serve", "--db"])
            .arg(&install.db)
            .arg("--access-key-file")
            .arg(&key);
        command
    })
    .await;
    let before = std::fs::read(&install.db).expect("the database");
    let backups_before = install.names(|_| true);
    let mut watch = install.command(Path::new(KKT));
    watch
        .env("KKT_TOKEN", token)
        .args([
            "watch",
            "--once",
            "--after-id",
            "0",
            "--timeout",
            "1",
            "--url",
        ])
        .arg(format!("http://{bind}/mcp"))
        .arg("--key-file")
        .arg(&key);
    passed(&output(&mut watch).await);
    assert_eq!(std::fs::read(&install.db).expect("the database"), before);
    assert_eq!(install.names(|_| true), backups_before);
    server.kill().await.expect("stop kkt");
}
