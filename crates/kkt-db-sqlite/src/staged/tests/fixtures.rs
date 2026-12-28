//! Databases to upgrade, the stand-in upgrade, and the child processes that
//! hold, write or upgrade a database.

use super::super::{Point, StepError, UpgradeError, beside, lock, staging_path};
use crate::guard::{Guard, IfMissing, Locking};
use crate::{Options, SqlitePlace};
use kkt_db::{
    CheckedMigration, Column, DbError, Insert, Migration, Pair, Plan, Select, Set, Step, Table,
};
use rusqlite::Connection;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

/// Notes in the main file.
pub const IN_MAIN: usize = 20;
/// Notes committed after those, which are only in the log.
pub const IN_LOG: usize = 30;

/// How a program that commits a note goes on: it stays, closes the database,
/// or is killed with the note only in its log.
pub const WRITERS: [&str; 3] = ["commit-and-stay", "commit-and-close", "commit-and-die"];

/// Where a child is killed inside the stand-in upgrade's transaction.
pub const IN_TRANSACTION: &str = "in-transaction";

/// How long a test waits on a child before it fails, so that a hang fails
/// the test and not the run.
const TIMEOUT: Duration = Duration::from_secs(60);

/// Starts a child's own lines; the test harness in it writes lines too.
const MARK: &str = "staged-child:";

const ROLE: &str = "KKT_STAGED_CHILD";
const DB: &str = "KKT_STAGED_DB";
const KILL: &str = "KKT_STAGED_KILL";
const PAUSE: &str = "KKT_STAGED_PAUSE";

pub fn options() -> Options {
    Options {
        readers: 2,
        busy_timeout: Duration::ZERO,
    }
}

fn notes_table(name: &'static str) -> Step {
    Step::AddTable(Table::new(
        name,
        vec![Column::key("id"), Column::text("text")],
        vec!["id"],
    ))
}

pub fn sets() -> [Set; 1] {
    [Set {
        name: "notes",
        migrations: vec![vec![notes_table("notes")]],
    }]
}

/// `sets` as a plan: a database at its version needs nothing.
pub fn plans_now() -> [Plan; 1] {
    [Plan {
        name: "notes",
        migrations: vec![Migration::Ordinary(vec![notes_table("notes")])],
    }]
}

/// What [`move_notes`] does, as a checked migration. `check` is called
/// with the transaction open, before the old table goes.
pub fn plans_moving(check: fn(&kkt_db::ReadOnly<'_>) -> Result<(), DbError>) -> [Plan; 1] {
    let [mut plan] = plans_now();
    plan.migrations.push(Migration::Checked(CheckedMigration {
        steps: vec![notes_table("notes_v2")],
        checked: vec![],
        pairs: vec![Pair {
            old: "notes",
            new: "notes_v2",
            carry_key: true,
            copy: |c| {
                for row in c.select(&Select::columns("notes", &["id", "text"]))? {
                    c.insert(
                        &Insert::new("notes_v2")
                            .value("id", row.get::<i64>(0)?)
                            .value("text", row.get::<String>(1)?),
                    )?;
                }
                Ok(())
            },
            check,
        }],
    }));
    [plan]
}

pub fn injected() -> StepError {
    StepError::Database(DbError::Backend("injected".into()))
}

/// Long enough for another thread to have tried and started waiting, and
/// well within the wait for the guard.
#[expect(
    clippy::disallowed_methods,
    reason = "lets another thread of the test reach a wait made in real time"
)]
pub fn moment() {
    std::thread::sleep(Duration::from_millis(100));
}

fn add_notes(conn: &Connection, notes: std::ops::Range<usize>) {
    for n in notes {
        conn.execute(
            "INSERT INTO notes (text) VALUES (?1)",
            [format!("note {n}")],
        )
        .expect("add a note");
    }
}

/// The notes in `table`, opening the file as it is.
pub fn notes(db: &Path, table: &str) -> Vec<(i64, String)> {
    let conn = Connection::open(db).expect("open");
    let mut statement = conn
        .prepare(&format!("SELECT id, text FROM {table} ORDER BY id"))
        .expect("select notes");
    statement
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .and_then(|rows| rows.collect())
        .expect("notes")
}

/// The notes in a backup, read from a copy of it so that the backup keeps
/// its bytes.
pub fn notes_of_copy(backup: &Path) -> Vec<(i64, String)> {
    let look = backup.with_file_name("look.db");
    std::fs::copy(backup, &look).expect("copy");
    notes(&look, "notes")
}

/// What a person restores.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backup {
    /// A backup made by kkt, with other notes.
    Other,
    /// The main file as it was when the upgrade began, without its log.
    SameMain,
}

/// The stand-in upgrade: `notes` to `notes_v2` in one transaction, with a
/// check before the old table goes. With `lose_one` the copy loses a note,
/// which the check finds. `inside` is called with the transaction open.
pub fn move_notes(copy: &Path, lose_one: bool, inside: impl FnOnce()) -> Result<(), DbError> {
    let failed = |e: rusqlite::Error| DbError::Backend(e.to_string());
    let mut conn = Connection::open(copy).map_err(failed)?;
    let tx = conn.transaction().map_err(failed)?;
    tx.execute_batch(
        "CREATE TABLE notes_v2 (id INTEGER PRIMARY KEY AUTOINCREMENT, text TEXT NOT NULL);
         INSERT INTO notes_v2 (id, text) SELECT id, text FROM notes;",
    )
    .map_err(failed)?;
    if lose_one {
        tx.execute("DELETE FROM notes_v2 WHERE id = 1", [])
            .map_err(failed)?;
    }
    inside();
    let missing: bool = tx
        .query_row(
            "SELECT EXISTS (SELECT id, text FROM notes EXCEPT SELECT id, text FROM notes_v2)",
            [],
            |r| r.get(0),
        )
        .map_err(failed)?;
    if missing {
        return Err(DbError::Backend("a note was not moved".into()));
    }
    tx.execute_batch("DROP TABLE notes").map_err(failed)?;
    tx.commit().map_err(failed)
}

/// The bytes of a main file, its `-wal` and its `-journal`. Compare with
/// `assert!(a == b)`, which does not print them.
#[derive(PartialEq, Eq)]
pub struct Bytes(pub Option<Vec<u8>>, Option<Vec<u8>>, Option<Vec<u8>>);

/// A database with `IN_MAIN` notes in its main file and `IN_LOG` more that
/// a stopped program left for its log to say.
pub struct Database {
    dir: kkt_scratch::Dir,
    pub path: PathBuf,
    expected: Vec<(i64, String)>,
}

impl Database {
    /// The later notes are committed, and only in the `-wal`.
    pub fn new(name: &str) -> Database {
        Database::left_by(name, &["", "-wal", "-shm"], |conn| {
            conn.pragma_update(None, "wal_autocheckpoint", 0)
                .expect("no checkpoints");
            add_notes(conn, IN_MAIN..IN_MAIN + IN_LOG);
        })
    }

    /// The later notes are committed in the main file, which also holds
    /// part of a transaction that was never committed; its `-journal` says
    /// how to undo it.
    pub fn with_hot_journal(name: &str) -> Database {
        let db = Database::left_by(name, &["", "-journal"], |conn| {
            conn.pragma_update(None, "journal_mode", "DELETE")
                .expect("DELETE mode");
            add_notes(conn, IN_MAIN..IN_MAIN + IN_LOG);
            // Written to the main file, as SQLite does when it runs out of
            // room in memory, and never committed.
            conn.execute_batch("BEGIN; UPDATE notes SET text = upper(text);")
                .and_then(|()| conn.cache_flush())
                .expect("half a transaction");
        });
        assert!(
            db.notes_without_log() != db.expected,
            "the main file alone has part of the transaction"
        );
        db
    }

    /// Makes a database, then takes a byte copy of `files` while `write`'s
    /// connection is still open: what a program killed there would leave.
    fn left_by(name: &str, files: &[&str], write: impl FnOnce(&Connection)) -> Database {
        let dir = kkt_scratch::Dir::new(&format!("staged-{name}"));
        let writing = dir.join("writing");
        let left = dir.join("left");
        for folder in [&writing, &left] {
            std::fs::create_dir(folder).expect("a folder");
        }
        let (from, path) = (writing.join("kkt.db"), left.join("kkt.db"));
        drop(
            SqlitePlace::new(&from, options())
                .open(&sets())
                .expect("a new database"),
        );
        let conn = Connection::open(&from).expect("open");
        add_notes(&conn, 0..IN_MAIN);
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .expect("checkpoint");
        write(&conn);
        for suffix in files {
            std::fs::copy(beside(&from, suffix), beside(&path, suffix)).expect("copy");
        }
        let expected = (0..IN_MAIN + IN_LOG)
            .map(|n| (n as i64 + 1, format!("note {n}")))
            .collect();
        Database {
            dir,
            path,
            expected,
        }
    }

    /// Gives the database, and each file beside it, the name `name`.
    pub fn rename_to(&mut self, name: &str) {
        let path = self.path.with_file_name(name);
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let from = beside(&self.path, suffix);
            if from.exists() {
                std::fs::rename(&from, beside(&path, suffix)).expect("rename");
            }
        }
        self.path = path;
    }

    pub fn file(&self, suffix: &str) -> PathBuf {
        beside(&self.path, suffix)
    }

    pub fn place(&self) -> SqlitePlace {
        SqlitePlace::new(&self.path, options())
    }

    /// The place on a file system whose locks behave as `locking` says.
    pub fn place_locking(&self, locking: Locking) -> SqlitePlace {
        let mut place = self.place();
        place.locking = locking;
        place
    }

    pub fn main(&self) -> Option<Vec<u8>> {
        std::fs::read(&self.path).ok()
    }

    pub fn bytes(&self) -> Bytes {
        let read = |suffix| std::fs::read(self.file(suffix)).ok();
        Bytes(self.main(), read("-wal"), read("-journal"))
    }

    /// The notes in the main file alone, from a copy of it.
    pub fn notes_without_log(&self) -> Vec<(i64, String)> {
        let alone = self.dir.join("alone.db");
        std::fs::copy(&self.path, &alone).expect("copy");
        notes(&alone, "notes")
    }

    /// Finishes what was left unfinished, as every open does before SQLite
    /// sees the database.
    pub fn recover_by_opening(&self) {
        drop(Guard::for_open(&self.path, IfMissing::Make, Locking::SYSTEM).expect("recover"));
        assert!(!staging_path(&self.path).exists());
    }

    /// SQLite writes what its log holds into the main file, as when a
    /// program closes the database.
    pub fn close_cleanly(&self) {
        drop(self.place().open(&sets()).expect("open"));
        assert_eq!(self.names(), ["kkt.db"]);
    }

    /// A backup of the database from before its latest changes.
    pub fn backup(&self, kind: Backup) -> PathBuf {
        let backup = self.dir.join("backup.db");
        match kind {
            Backup::SameMain => {
                std::fs::copy(&self.path, &backup).expect("copy the main file");
            }
            Backup::Other => {
                let older = self.dir.join("older.db");
                let place = SqlitePlace::new(&older, options());
                drop(place.open(&sets()).expect("an older database"));
                let conn = Connection::open(&older).expect("open");
                for n in 0..IN_MAIN {
                    conn.execute(
                        "INSERT INTO notes (text) VALUES (?1)",
                        [format!("older {n}")],
                    )
                    .expect("an older note");
                }
                drop(conn);
                crate::copy_database(&older, &backup, Duration::ZERO).expect("a backup");
            }
        }
        backup
    }

    /// Restores a backup as the documentation says: the `-wal` and `-shm`
    /// go, and the backup takes the database's place.
    pub fn restore(&self, backup: &Path) {
        for suffix in ["-wal", "-shm"] {
            let file = self.file(suffix);
            if file.exists() {
                std::fs::remove_file(file).expect("remove a file beside it");
            }
        }
        std::fs::copy(backup, &self.path).expect("copy the backup");
    }

    /// The names beside the database, the guard left out.
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.path.parent().expect("folder"))
            .expect("list")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .filter(|n| n != "kkt.db.guard")
            .collect();
        names.sort();
        names
    }

    /// The main file alone is the old database, with every commit.
    pub fn assert_whole_and_old(&self) {
        assert_eq!(self.names(), ["kkt.db"]);
        assert_eq!(self.notes_without_log(), self.expected);
    }

    /// Another program, `how` of [`WRITERS`], opens the database as kkt
    /// 1.1.0 does and commits a note. It is returned if it stays.
    pub fn written_by(&mut self, how: &str) -> Option<Held> {
        let next = self.expected.len();
        self.expected
            .push((next as i64 + 1, format!("note {next}")));
        if how == "commit-and-stay" {
            return Some(Held::start(self.child(how)));
        }
        let status = ended(self.child(how));
        assert_eq!(status.success(), how == "commit-and-close", "{how}");
        None
    }

    pub fn assert_old(&self) {
        assert!(!staging_path(&self.path).exists());
        assert_eq!(notes(&self.path, "notes"), self.expected);
    }

    pub fn assert_upgraded(&self) {
        assert!(!staging_path(&self.path).exists());
        assert_eq!(notes(&self.path, "notes_v2"), self.expected);
        let old: bool = Connection::open(&self.path)
            .expect("open")
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'notes')",
                [],
                |r| r.get(0),
            )
            .expect("tables");
        assert!(!old, "the old table is still there");
    }

    fn child(&self, role: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().expect("this test program"));
        command
            .args(["--exact", "staged::tests::child", "--ignored"])
            .args(["--nocapture", "--test-threads=1"])
            .env(ROLE, role)
            .env(DB, &self.path)
            .stdin(Stdio::piped());
        command
    }

    /// Runs an upgrade in a child that is killed at the point of this name.
    pub fn upgrade_killed_at(&self, point: &str) -> ExitStatus {
        self.killed_at("upgrade", point)
    }

    /// The same, with `migrate_plans` as the upgrade.
    pub fn plans_killed_at(&self, point: &str) -> ExitStatus {
        self.killed_at("upgrade-plans", point)
    }

    fn killed_at(&self, role: &str, point: &str) -> ExitStatus {
        let mut child = self.child(role);
        child.env(KILL, point);
        ended(child)
    }

    /// An upgrade in a child that waits at `point`.
    pub fn upgrade_paused_at(&self, point: Point) -> Held {
        let mut child = self.child("upgrade");
        child.env(PAUSE, format!("{point:?}"));
        Held::start(child)
    }

    /// A program without the guard that has the database open: `idle`,
    /// `reading` in a transaction, `read-only`, with the connections kkt
    /// 1.1.0 keeps, or `unused`, opened and not yet read.
    pub fn held_by(&self, holding: &str) -> Held {
        Held::start(self.child(holding))
    }
}

fn ended(mut command: Command) -> ExitStatus {
    let mut child = command
        .stdout(Stdio::null())
        .spawn()
        .expect("start a child");
    drop(child.stdin.take());
    wait(&mut child)
}

#[expect(
    clippy::disallowed_methods,
    reason = "bounds the wait for a real process"
)]
fn wait(child: &mut Child) -> ExitStatus {
    let start = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait().expect("ask after the child") {
            return status;
        }
        if start.elapsed() > TIMEOUT {
            child.kill().expect("kill the child");
            child.wait().expect("the child's end");
            panic!("the child did not end within {TIMEOUT:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A child that holds the database, or waits in an upgrade, until it is
/// resumed or dropped.
pub struct Held {
    child: Child,
    stdin: Option<ChildStdin>,
    said: Receiver<String>,
}

impl Held {
    /// Starts a child and waits until it says it is ready.
    fn start(mut command: Command) -> Held {
        let mut child = command
            .stdout(Stdio::piped())
            .spawn()
            .expect("start a child");
        let lines = BufReader::new(child.stdout.take().expect("its output")).lines();
        let (say, said) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in lines.map_while(Result::ok) {
                if let Some((_, own)) = line.split_once(MARK)
                    && say.send(own.to_string()).is_err()
                {
                    return;
                }
            }
        });
        let held = Held {
            stdin: child.stdin.take(),
            child,
            said,
        };
        assert_eq!(held.next().as_deref(), Some("ready"));
        held
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "bounds the wait for a real process"
    )]
    fn next(&self) -> Option<String> {
        match self.said.recv_timeout(TIMEOUT) {
            Ok(line) => Some(line),
            Err(RecvTimeoutError::Disconnected) => None,
            Err(RecvTimeoutError::Timeout) => panic!("the child said nothing within {TIMEOUT:?}"),
        }
    }

    /// Lets the child go on to its end, and returns how it said that went.
    pub fn resume(mut self) -> String {
        drop(self.stdin.take());
        let said = self.next().expect("how it went");
        assert!(wait(&mut self.child).success(), "{said}");
        said
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        // Already ended if it was resumed; then there is nothing to kill.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn say(line: &str) {
    let mut out = std::io::stdout();
    writeln!(out, "\n{MARK}{line}").expect("say");
    out.flush().expect("flush");
}

/// Says it is ready, and waits for the test to close this child's input.
fn hold() {
    say("ready");
    std::io::copy(&mut std::io::stdin(), &mut std::io::sink()).expect("wait for the test");
}

/// Ends this process with no cleanup. The signal may come after `kill`
/// returns (on macOS), so this thread waits for it and runs nothing more.
fn die() -> ! {
    // SAFETY: neither call touches this program's memory.
    unsafe {
        libc::kill(libc::getpid(), libc::SIGKILL);
        loop {
            libc::pause();
        }
    }
}

/// The connections kkt 1.1.0 keeps: the writer, then its readers.
fn open_like_1_1_0(db: &Path) -> Vec<Connection> {
    let writer = Connection::open(db).expect("open the writer");
    writer
        .pragma_update(None, "journal_mode", "WAL")
        .expect("WAL mode");
    let readers = (0..4).map(|_| crate::open::read_only(db).expect("open a reader"));
    std::iter::once(writer).chain(readers).collect()
}

/// The whole staged upgrade of `db`, calling `at` at each point.
pub fn upgrade_at(
    db: &Path,
    locking: Locking,
    work: impl FnOnce(&Path) -> Result<(), DbError>,
    at: &mut dyn FnMut(Point) -> Result<(), StepError>,
) -> Result<(), UpgradeError> {
    let not_kept = super::super::upgrade_at(&lock(db, locking)?, work, at)?;
    assert!(not_kept.is_empty(), "{not_kept:?}");
    Ok(())
}

/// What a child does, as its environment says; nothing in a test run that
/// includes ignored tests.
pub fn run_child() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    let db = PathBuf::from(std::env::var_os(DB).expect("the database"));
    let (kill, pause) = (std::env::var(KILL).ok(), std::env::var(PAUSE).ok());
    let mut at = |point: Point| {
        let name = format!("{point:?}");
        if kill.as_ref() == Some(&name) {
            die();
        }
        if pause.as_ref() == Some(&name) {
            hold();
        }
        Ok(())
    };
    match role.as_str() {
        "upgrade-plans" => {
            // The check is a plain function, so it cannot be told when.
            let plans = if kill.as_deref() == Some(IN_TRANSACTION) {
                plans_moving(|_| die())
            } else {
                plans_moving(|_| Ok(()))
            };
            let place = SqlitePlace::new(&db, options());
            upgrade_at(
                &db,
                Locking::SYSTEM,
                |copy| place.at(copy).migrate_plans(&plans).map(drop),
                &mut at,
            )
            .expect("upgrade");
        }
        "upgrade" => {
            let inside = || {
                if kill.as_deref() == Some(IN_TRANSACTION) {
                    die();
                }
            };
            match upgrade_at(
                &db,
                Locking::SYSTEM,
                |copy| move_notes(copy, false, inside),
                &mut at,
            ) {
                Ok(()) => say("upgraded"),
                Err(e) => say(&e.to_string()),
            }
        }
        "idle" | "reading" => {
            let conn = Connection::open(&db).expect("open");
            if role == "reading" {
                conn.execute_batch("BEGIN").expect("begin");
            }
            conn.query_row("SELECT count(*) FROM notes", [], |_| Ok(()))
                .expect("read");
            hold();
        }
        "unused" => {
            let _conn = Connection::open(&db).expect("open");
            hold();
        }
        "read-only" => {
            let conn = crate::open::read_only(&db).expect("open");
            conn.query_row("SELECT count(*) FROM notes", [], |_| Ok(()))
                .expect("read");
            hold();
        }
        "like-1.1.0" => {
            let _open = open_like_1_1_0(&db);
            hold();
        }
        "commit-and-stay" | "commit-and-close" | "commit-and-die" => {
            let open = open_like_1_1_0(&db);
            open[0]
                .pragma_update(None, "wal_autocheckpoint", 0)
                .expect("no checkpoints");
            let next: i64 = open[0]
                .query_row("SELECT count(*) FROM notes", [], |r| r.get(0))
                .expect("count");
            let next = usize::try_from(next).expect("a count");
            add_notes(&open[0], next..next + 1);
            match role.as_str() {
                "commit-and-stay" => hold(),
                "commit-and-die" => die(),
                _ => {}
            }
        }
        other => panic!("no child does {other}"),
    }
}
