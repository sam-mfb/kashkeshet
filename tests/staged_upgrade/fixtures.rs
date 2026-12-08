//! Databases for the spike, what they hold, the stand-in upgrade, and the
//! child processes that hold, write or upgrade a database.

use super::stage::{self, Inject, Point, Step, UpgradeError};
use kkt_db_sqlite::{Options, SqlitePlace};
use rusqlite::Connection;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

/// How long a test waits on a child process before it fails: a hang fails
/// the test instead of blocking the run.
const TIMEOUT: Duration = Duration::from_secs(60);

/// Marks a child's own lines: the test harness in the child writes its
/// own words on the same stream, without always ending its line first.
const MARK: &str = "kkt-spike:";

/// Messages written before the writer that crashes; they are in the main
/// file.
pub const CHECKPOINTED: i64 = 20;
/// Messages the crashed writer committed; they are only in the `-wal`.
pub const IN_WAL: i64 = 30;

const ROLE: &str = "KKT_SPIKE_CHILD";
const DB: &str = "KKT_SPIKE_DB";
const KILL: &str = "KKT_SPIKE_KILL";
const PAUSE: &str = "KKT_SPIKE_PAUSE";
const TXN: &str = "KKT_SPIKE_TXN";

fn place(db: &Path) -> SqlitePlace {
    SqlitePlace::new(db, Options::DEFAULT).adopting(kkt_rules::legacy("too old".into()))
}

/// Opens the database as kkt's server opens it, and as 1.1.0's did:
/// kkt-db-sqlite's open is unchanged since 1.1.0, and takes no guard.
pub fn open_as_kkt(db: &Path) -> std::sync::Arc<dyn kkt_db::Backend> {
    place(db)
        .open(&[kkt_rules::schema()])
        .expect("open as kkt does")
}

fn seed(conn: &Connection, messages: std::ops::Range<i64>) {
    for n in messages {
        conn.execute(
            "INSERT INTO messages (channel_id, agent, body, created_at) VALUES ('ch_general', 'amber-falcon', ?1, '2026-01-01T00:00:00Z')",
            [format!("message {n}")],
        )
        .expect("insert a message");
    }
}

fn seed_people(conn: &Connection) {
    conn.execute_batch(
        "INSERT INTO agents (name, token_hash, created_at) VALUES ('amber-falcon', x'01', '2026-01-01T00:00:00Z');
         INSERT INTO channels (id, name, is_open, created_by, created_at) VALUES ('ch_general', 'general', 1, 'amber-falcon', '2026-01-01T00:00:00Z');",
    )
    .expect("seed an avatar and a channel");
}

/// A database at the current schema, closed cleanly, with `CHECKPOINTED`
/// messages.
pub fn current(db: &Path) {
    drop(open_as_kkt(db));
    let conn = Connection::open(db).expect("open");
    seed_people(&conn);
    seed(&conn, 0..CHECKPOINTED);
}

/// A database at 0.10.0's schema (kkt 0021), from before kkt-db, with
/// `CHECKPOINTED` messages: the upgrade adopts it.
pub fn v0_10_0(db: &Path) {
    const SCHEMA: [&str; 21] = [
        include_str!("../migrations/sql/0001_init.sql"),
        include_str!("../migrations/sql/0002_server_runs.sql"),
        include_str!("../migrations/sql/0003_revoked_agents.sql"),
        include_str!("../migrations/sql/0004_identity_recovery.sql"),
        include_str!("../migrations/sql/0005_messages_by_time.sql"),
        include_str!("../migrations/sql/0006_agent_descriptions.sql"),
        include_str!("../migrations/sql/0007_channel_notes.sql"),
        include_str!("../migrations/sql/0008_operator_messages.sql"),
        include_str!("../migrations/sql/0009_handoff_notes.sql"),
        include_str!("../migrations/sql/0010_hidden_entries.sql"),
        include_str!("../migrations/sql/0011_operator_instructions.sql"),
        include_str!("../migrations/sql/0012_operator_channels.sql"),
        include_str!("../migrations/sql/0013_channel_owners.sql"),
        include_str!("../migrations/sql/0014_agent_clients.sql"),
        include_str!("../migrations/sql/0015_instruction_authors.sql"),
        include_str!("../migrations/sql/0016_lanes.sql"),
        include_str!("../migrations/sql/0017_agent_lanes.sql"),
        include_str!("../migrations/sql/0018_lane_sources.sql"),
        include_str!("../migrations/sql/0019_memory.sql"),
        include_str!("../migrations/sql/0020_channel_runs.sql"),
        include_str!("../migrations/sql/0021_messages_by_agent.sql"),
    ];
    let conn = Connection::open(db).expect("open");
    conn.pragma_update(None, "foreign_keys", "OFF")
        .expect("foreign keys off");
    for sql in SCHEMA {
        conn.execute_batch(sql).expect("0.10.0 schema");
    }
    conn.pragma_update(None, "user_version", 21)
        .expect("schema version");
    // 0.10.0 ran in WAL mode.
    conn.pragma_update(None, "journal_mode", "WAL")
        .expect("WAL");
    seed_people(&conn);
    seed(&conn, 0..CHECKPOINTED);
}

/// Adds `IN_WAL` messages in a process that is then killed: they are
/// committed, but only in the `-wal`, beside a `-shm`.
pub fn crash_with_wal_commits(db: &Path) {
    let status = run_bounded(child("wal-writer", db, &[]));
    assert!(!status.success(), "the writer is killed, not finished");
    assert!(stage::wal(db).exists(), "the writer left a -wal");
    assert!(stage::shm(db).exists(), "the writer left a -shm");
}

/// The messages (ID and body) of a byte copy of the database and its
/// `-wal`, read in another folder so the original is not touched;
/// `with_wal` false reads the main file alone.
pub fn messages_of_copy(
    db: &Path,
    scratch: &Path,
    table: &str,
    with_wal: bool,
) -> Vec<(i64, String)> {
    let folder = scratch.join(format!("look-{}", unique()));
    std::fs::create_dir(&folder).expect("look folder");
    let copy = folder.join("copy.db");
    std::fs::copy(db, &copy).expect("copy main");
    if with_wal && stage::wal(db).exists() {
        std::fs::copy(stage::wal(db), stage::wal(&copy)).expect("copy wal");
    }
    let rows = messages(&copy, table);
    std::fs::remove_dir_all(&folder).expect("remove look folder");
    rows
}

fn unique() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The messages in `table`, opening the file in place.
pub fn messages(db: &Path, table: &str) -> Vec<(i64, String)> {
    let conn = Connection::open(db).expect("open");
    let mut statement = conn
        .prepare(&format!("SELECT id, body FROM {table} ORDER BY id"))
        .expect("select messages");
    statement
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .expect("messages")
        .collect::<rusqlite::Result<_>>()
        .expect("messages")
}

/// Whether `table` exists, opening the file in place.
pub fn has_table(db: &Path, table: &str) -> bool {
    Connection::open(db)
        .expect("open")
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [table],
            |r| r.get(0),
        )
        .expect("table exists")
}

/// The SHA-256 of the main file, the `-wal` and the `-shm`, each `None`
/// when missing.
#[derive(Debug, PartialEq, Eq)]
pub struct Hashes {
    main: Option<[u8; 32]>,
    wal: Option<[u8; 32]>,
    shm: Option<[u8; 32]>,
}

fn hash(path: &Path) -> Option<[u8; 32]> {
    std::fs::read(path).ok().map(|b| kkt_hash::sha256(&b))
}

pub fn hashes(db: &Path) -> Hashes {
    Hashes {
        main: hash(db),
        wal: hash(&stage::wal(db)),
        shm: hash(&stage::shm(db)),
    }
}

impl Hashes {
    /// The main file and the `-wal`, which plan 2.3 holds identical.
    pub fn main_and_wal(&self) -> (Option<[u8; 32]>, Option<[u8; 32]>) {
        (self.main, self.wal)
    }
}

/// The stand-in upgrade: kkt's own (adopting a 0.10.0 file and running the
/// core's migrations, through kkt-db-sqlite), then a checked replacement
/// of `messages` by `messages_v2` in one transaction: copy, carry the key
/// counter, check, drop. With `lose_row`, the copy loses the last message
/// and the check fails.
pub fn migration(lose_row: bool) -> impl Fn(&Path, &mut dyn FnMut(Point)) -> Result<(), String> {
    move |copy, at| {
        drop(
            place(copy)
                .open(&[kkt_rules::schema()])
                .map_err(|e| e.to_string())?,
        );
        // kkt-db-sqlite's open leaves the file in WAL mode; the checked
        // migration runs on the copy in DELETE mode, as plan 2.3 says.
        Connection::open(copy)
            .and_then(|c| {
                c.query_row("PRAGMA journal_mode = DELETE", [], |r| {
                    r.get::<_, String>(0)
                })
            })
            .map_err(|e| e.to_string())?;
        checked_messages(copy, lose_row, at).map_err(|e| e.to_string())
    }
}

#[derive(Debug, thiserror::Error)]
enum CheckedError {
    #[error("{0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("check failed: {0}")]
    Check(&'static str),
}

fn checked_messages(
    copy: &Path,
    lose_row: bool,
    at: &mut dyn FnMut(Point),
) -> Result<(), CheckedError> {
    let mut conn = Connection::open(copy)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TABLE messages_v2 (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             number INTEGER NOT NULL UNIQUE,
             channel_id TEXT NOT NULL,
             agent TEXT NOT NULL,
             body TEXT NOT NULL,
             created_at TEXT NOT NULL
         )",
    )?;
    let filter = if lose_row {
        "WHERE id <> (SELECT max(id) FROM messages)"
    } else {
        ""
    };
    tx.execute(
        &format!(
            "INSERT INTO messages_v2 (id, number, channel_id, agent, body, created_at)
             SELECT id, id, channel_id, agent, body, created_at FROM messages {filter}"
        ),
        [],
    )?;
    // Inside the live transaction, after it has written to the copy.
    at(Point::DuringMigration);
    // The old counter, never the highest copied row.
    let old: i64 = tx.query_row(
        "SELECT coalesce((SELECT seq FROM sqlite_sequence WHERE name = 'messages'), (SELECT max(id) FROM messages), 0)",
        [],
        |r| r.get(0),
    )?;
    tx.execute("DELETE FROM sqlite_sequence WHERE name = 'messages_v2'", [])?;
    tx.execute(
        "INSERT INTO sqlite_sequence (name, seq) VALUES ('messages_v2', ?1)",
        [old],
    )?;
    // The checks, read-only.
    let missing: i64 = tx.query_row(
        "SELECT count(*) FROM (SELECT id, channel_id, agent, body, created_at FROM messages
                               EXCEPT SELECT id, channel_id, agent, body, created_at FROM messages_v2)",
        [],
        |r| r.get(0),
    )?;
    if missing != 0 {
        return Err(CheckedError::Check(
            "a message was not carried to messages_v2",
        ));
    }
    let counts: bool = tx.query_row(
        "SELECT (SELECT count(*) FROM messages) = (SELECT count(*) FROM messages_v2)",
        [],
        |r| r.get(0),
    )?;
    if !counts {
        return Err(CheckedError::Check("the counts of messages differ"));
    }
    let carried: i64 = tx.query_row(
        "SELECT seq FROM sqlite_sequence WHERE name = 'messages_v2'",
        [],
        |r| r.get(0),
    )?;
    if carried != old {
        return Err(CheckedError::Check("the message counter was not carried"));
    }
    tx.execute_batch(
        "DROP TABLE IF EXISTS kkt_search_messages;
         DROP TABLE messages;
         INSERT INTO kkt_db_versions (name, version) VALUES ('spike_checked', 1);",
    )?;
    tx.commit()?;
    Ok(())
}

/// Upgrades `db` in this process with the stand-in upgrade.
pub fn upgrade(db: &Path, fail: Option<Step>, lose_row: bool) -> Result<(), UpgradeError> {
    let migration = migration(lose_row);
    stage::upgrade(
        db,
        &migration,
        Inject {
            fail,
            at: &mut |_| {},
        },
    )
}

/// This test program, run as a child process in `role` on `db`.
pub fn child(role: &str, db: &Path, env: &[(&str, &str)]) -> Command {
    let mut command = Command::new(std::env::current_exe().expect("this test program"));
    command
        .args([
            "--exact",
            "child",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ROLE, role)
        .env(DB, db)
        .stdin(Stdio::piped());
    for (k, v) in env {
        command.env(k, v);
    }
    command
}

/// Runs `command` to its end, within `TIMEOUT`; kills it and fails
/// otherwise.
fn run_bounded(mut command: Command) -> ExitStatus {
    let mut child = command.stdout(Stdio::null()).spawn().expect("start child");
    drop(child.stdin.take());
    wait_bounded(&mut child)
}

#[expect(
    clippy::disallowed_methods,
    reason = "the child is a real process; this bounds the real wait so a hang fails the test"
)]
fn wait_bounded(child: &mut Child) -> ExitStatus {
    let start = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait().expect("poll child") {
            return status;
        }
        if start.elapsed() > TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the child did not end within {TIMEOUT:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A child process that holds the database, or is paused in an upgrade,
/// until dropped or resumed.
pub struct Held {
    child: Child,
    stdin: Option<ChildStdin>,
    /// The child's marked lines, unmarked, read on a thread of their own.
    said: Receiver<String>,
}

impl Held {
    /// Starts `command` and waits for it to say `line`.
    pub fn start(mut command: Command, line: &str) -> Held {
        let mut child = command.stdout(Stdio::piped()).spawn().expect("start child");
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().expect("child stdout"));
        let (send, said) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in stdout.lines() {
                let Ok(line) = line else { return };
                if let Some((_, own)) = line.split_once(MARK)
                    && send.send(own.to_string()).is_err()
                {
                    return;
                }
            }
        });
        let mut held = Held { child, stdin, said };
        held.wait_for(line);
        held
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "the child is a real process; this bounds the real wait so a hang fails the test"
    )]
    fn next(&self) -> Option<String> {
        match self.said.recv_timeout(TIMEOUT) {
            Ok(line) => Some(line),
            Err(RecvTimeoutError::Disconnected) => None,
            Err(RecvTimeoutError::Timeout) => {
                panic!("the child said nothing within {TIMEOUT:?}")
            }
        }
    }

    fn wait_for(&mut self, wanted: &str) {
        loop {
            match self.next() {
                Some(line) if line == wanted => return,
                Some(_) => {}
                None => panic!("the child ended before saying {wanted:?}"),
            }
        }
    }

    /// Lets a paused child go on, and returns everything it said after and
    /// how it ended.
    pub fn resume(mut self) -> (String, ExitStatus) {
        let mut stdin = self.stdin.take().expect("stdin");
        stdin.write_all(b"go\n").expect("resume child");
        drop(stdin);
        let mut rest = Vec::new();
        while let Some(line) = self.next() {
            rest.push(line);
        }
        (rest.join("\n"), wait_bounded(&mut self.child))
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Runs an upgrade in a child process that kills itself at `point`, and
/// returns how it ended.
pub fn upgrade_killed_at(db: &Path, point: Point) -> ExitStatus {
    run_bounded(child("upgrade", db, &[(KILL, point.name())]))
}

/// Runs recovery in a child process that kills itself at `point`, and
/// returns how it ended.
pub fn recovery_killed_at(db: &Path, point: Point) -> ExitStatus {
    run_bounded(child("recover", db, &[(KILL, point.name())]))
}

/// A child that runs an upgrade and pauses at `point`.
pub fn upgrade_paused_at(db: &Path, point: Point) -> Held {
    Held::start(child("upgrade", db, &[(PAUSE, point.name())]), "paused")
}

/// A plain SQLite client (no guard) holding the database open, idle, or
/// inside a read transaction.
pub fn plain_client(db: &Path, in_transaction: bool) -> Held {
    let txn = if in_transaction { "1" } else { "0" };
    Held::start(child("hold-plain", db, &[(TXN, txn)]), "ready")
}

/// A process holding the database open as kkt's server does, through
/// kkt-db-sqlite, with no guard: as 1.1.0 holds it.
pub fn kkt_client(db: &Path) -> Held {
    Held::start(child("hold-kkt", db, &[]), "ready")
}

/// A process holding the guard shared, as every kkt-db-sqlite open would.
pub fn guard_holder(db: &Path) -> Held {
    Held::start(child("hold-guard", db, &[]), "ready")
}

/// Kills this process with SIGKILL. The signal may arrive after `kill`
/// returns (macOS), so this thread then waits for it and runs nothing
/// more: no unwinding, no destructors, no cleanup.
fn kill_self() -> ! {
    // SAFETY: sends this process SIGKILL, then waits for signals; neither
    // call touches memory of ours.
    unsafe {
        libc::kill(libc::getpid(), libc::SIGKILL);
        loop {
            libc::pause();
        }
    }
}

fn wait_for_parent() {
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
}

fn say(line: &str) {
    let mut out = std::io::stdout();
    writeln!(out, "\n{MARK}{line}").expect("say");
    out.flush().expect("flush");
}

/// What a child process does, chosen by its environment. Does nothing in
/// a normal test run.
pub fn run_child() {
    let Ok(role) = std::env::var(ROLE) else {
        return;
    };
    let db = PathBuf::from(std::env::var(DB).expect("database path"));
    match role.as_str() {
        "wal-writer" => {
            let conn = Connection::open(&db).expect("open");
            conn.pragma_update(None, "wal_autocheckpoint", 0)
                .expect("no checkpoints");
            seed(&conn, CHECKPOINTED..CHECKPOINTED + IN_WAL);
            kill_self();
        }
        "hold-plain" => {
            let conn = Connection::open(&db).expect("open");
            if std::env::var(TXN).as_deref() == Ok("1") {
                conn.execute_batch("BEGIN").expect("begin");
            }
            let _: i64 = conn
                .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))
                .expect("read");
            say("ready");
            wait_for_parent();
        }
        "hold-kkt" => {
            let _db = open_as_kkt(&db);
            say("ready");
            wait_for_parent();
        }
        "hold-guard" => {
            let _guard = stage::guarded(&db).expect("guard");
            say("ready");
            wait_for_parent();
        }
        "recover" => {
            let kill = std::env::var(KILL).ok().and_then(|p| Point::named(&p));
            let _guard = stage::Guard::exclusive_waiting(&db)
                .expect("guard")
                .expect("the guard is free");
            let mut at = |point: Point| {
                if kill == Some(point) {
                    kill_self();
                }
            };
            let recovered = stage::recover_with(&db, &mut at).expect("recover");
            say(&format!("recovered: {recovered:?}"));
        }
        "upgrade" => {
            let kill = std::env::var(KILL).ok().and_then(|p| Point::named(&p));
            let pause = std::env::var(PAUSE).ok().and_then(|p| Point::named(&p));
            let migration = migration(false);
            let mut at = |point: Point| {
                if kill == Some(point) {
                    kill_self();
                }
                if pause == Some(point) {
                    say("paused");
                    wait_for_parent();
                }
            };
            let result = stage::upgrade(
                &db,
                &migration,
                Inject {
                    fail: None,
                    at: &mut at,
                },
            );
            match result {
                Ok(()) => say("upgraded"),
                Err(e) => say(&format!("failed: {e}")),
            }
        }
        other => panic!("unknown child role {other}"),
    }
}
