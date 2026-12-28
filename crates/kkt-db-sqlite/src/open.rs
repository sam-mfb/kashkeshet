//! Opening a database: the connections, reads and writes over them,
//! and migrations.

use crate::Options;
use crate::adopt::{adopt, adopt_steps};
use crate::conn::{SqliteConnection, db_error, index_words};
use crate::guard::{Guard, IfMissing, Locking};
use crate::staged::{self, AttributeNotKept, StepError, UpgradeError};
use crate::{MANAGED, ddl, replacement, sql};
use kkt_db::Legacy;
use kkt_db::{
    Backend, BackendConnection, CheckedMigration, DbError, Done, Evolve, EvolveChecked, Migration,
    Plan, Schema, Set, Step, Upgrade, Work,
};
use rusqlite::{Connection, TransactionBehavior};
#[cfg(any(test, feature = "testing"))]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

#[cfg(test)]
#[path = "checked_tests.rs"]
mod checked_tests;

/// Where versions are recorded: one row per set.
const VERSIONS: &str = "kkt_db_versions";

fn poisoned<T>(_: T) -> DbError {
    DbError::Backend("a database connection's lock is poisoned".into())
}

fn lock(conn: &Mutex<Connection>) -> Result<MutexGuard<'_, Connection>, DbError> {
    conn.lock().map_err(poisoned)
}

fn failed(e: rusqlite::Error) -> DbError {
    DbError::Backend(e.to_string())
}

/// An open database: what `open` gives as a kkt-db [`Backend`]. Its work
/// runs on tokio's blocking pool, since SQLite blocks.
struct Store(Arc<Connections>);

struct Connections {
    writer: Arc<Mutex<Connection>>,
    /// Empty for an in-memory database: reads use the writer.
    readers: Vec<Mutex<Connection>>,
    next_reader: AtomicUsize,
    schema: Schema,
    /// Held until the connections above are closed, so it stays last:
    /// fields drop in order. `None` in memory, and where an open needs
    /// none.
    _guard: Option<Guard>,
}

impl Connections {
    fn read(&self, work: Work) -> Result<(), DbError> {
        let connection = if self.readers.is_empty() {
            &*self.writer
        } else {
            let i = self.next_reader.fetch_add(1, Ordering::Relaxed) % self.readers.len();
            &self.readers[i]
        };
        let mut conn = lock(connection)?;
        // A deferred transaction takes its snapshot at its first read and
        // keeps it to the end: one state. Dropping it ends it.
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(failed)?;
        let connection = SqliteConnection::new(&tx, &self.schema, false);
        work(&connection.connection(&self.schema))
    }

    fn write(&self, work: Work) -> Result<(), DbError> {
        let mut conn = lock(&self.writer)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failed)?;
        let connection = SqliteConnection::new(&tx, &self.schema, true);
        work(&connection.connection(&self.schema))?;
        connection.check_write()?;
        tx.commit().map_err(failed)
    }
}

/// Runs `job` on tokio's blocking pool.
async fn blocking(
    job: impl FnOnce() -> Result<(), DbError> + Send + 'static,
) -> Result<(), DbError> {
    match tokio::task::spawn_blocking(job).await {
        Ok(done) => done,
        Err(join) => Err(DbError::Task(join.to_string())),
    }
}

impl Backend for Store {
    fn read(&self, work: Work) -> Done<'_> {
        let connections = self.0.clone();
        Box::pin(blocking(move || connections.read(work)))
    }

    fn write(&self, work: Work) -> Done<'_> {
        let connections = self.0.clone();
        Box::pin(blocking(move || connections.write(work)))
    }
}

fn configure(conn: &Connection, busy_timeout: Duration) -> Result<(), DbError> {
    conn.pragma_update(None, "foreign_keys", "ON")
        .map_err(failed)?;
    conn.busy_timeout(busy_timeout).map_err(failed)
}

/// What a file holds, as far as opening it goes.
pub(crate) enum Found {
    /// Nothing, or kkt-db's tables: migrations take it from here.
    Ready,
    /// A database from before kkt-db, to adopt as this version of the
    /// legacy set.
    Adopt(u32),
}

/// What the file on `conn` holds: refuses a database from before kkt-db
/// that `legacy` does not adopt, and a file with tables kkt did not make.
pub(crate) fn found(conn: &Connection, legacy: Option<&Legacy>) -> Result<Found, DbError> {
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(failed)?;
    if version == MANAGED {
        return Ok(Found::Ready);
    }
    if version == 0 {
        // A new file has no tables; one with tables but no record of
        // versions was not made by kkt.
        let tables: bool = conn
            .query_row("SELECT EXISTS (SELECT 1 FROM sqlite_master)", [], |r| {
                r.get(0)
            })
            .map_err(failed)?;
        if !tables {
            return Ok(Found::Ready);
        }
        return Err(DbError::Backend(
            "this file holds tables kkt did not make; kkt will not open it".into(),
        ));
    }
    let Some(legacy) = legacy else {
        return Err(DbError::Backend(format!(
            "this database's tables are at kkt schema {version}, from before kkt-db; this version cannot open it"
        )));
    };
    if let Some((_, adopted)) = legacy.adopted.iter().find(|(v, _)| *v == version) {
        return Ok(Found::Adopt(*adopted));
    }
    let oldest = legacy.adopted.iter().map(|(v, _)| *v).min().unwrap_or(0);
    if version < oldest {
        return Err(DbError::Backend(legacy.too_old.clone()));
    }
    Err(DbError::Backend(format!(
        "this database's tables are at kkt schema {version}, which this version does not know"
    )))
}

fn versions_table(conn: &Connection) -> Result<bool, DbError> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [VERSIONS],
        |r| r.get(0),
    )
    .map_err(failed)
}

/// Migrations over one connection.
struct Evolver<'a> {
    conn: &'a Mutex<Connection>,
}

impl Evolve for Evolver<'_> {
    fn version(&self, set: &'static str) -> Result<u32, DbError> {
        let conn = lock(self.conn)?;
        read_version(&conn, set)
    }

    fn apply(
        &self,
        set: &'static str,
        version: u32,
        before: &Schema,
        _after: &Schema,
        steps: &[Step],
    ) -> Result<(), DbError> {
        let mut conn = lock(self.conn)?;
        // A step may add a column that references another table with a
        // default (SQLite allows that only with foreign keys off); every
        // reference is checked before the migration commits instead.
        conn.pragma_update(None, "foreign_keys", "OFF")
            .map_err(failed)?;
        let result = apply(&mut conn, set, version, before, steps);
        let restored = conn
            .pragma_update(None, "foreign_keys", "ON")
            .map_err(failed);
        result.and(restored)
    }
}

fn read_version(conn: &Connection, set: &'static str) -> Result<u32, DbError> {
    if !versions_table(conn)? {
        return Ok(0);
    }
    let version: Option<i64> = conn
        .query_row(
            &format!("SELECT version FROM {VERSIONS} WHERE name = ?1"),
            [set],
            |r| r.get(0),
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e),
        })
        .map_err(failed)?;
    Ok(version.map_or(0, |v| u32::try_from(v).unwrap_or(u32::MAX)))
}

fn recorded_versions<'a>(
    conn: &Connection,
    plans: &'a [Plan],
    adoption: Option<(&Legacy, u32)>,
) -> Result<Vec<(&'a Plan, u32)>, DbError> {
    plans
        .iter()
        .map(|plan| {
            let version = match adoption {
                Some((legacy, version)) if legacy.set == plan.name => version,
                Some(_) => 0,
                None => read_version(conn, plan.name)?,
            };
            Ok((plan, version))
        })
        .collect()
}

fn plan_adoption<'a>(
    conn: &Connection,
    legacy: Option<&'a Legacy>,
) -> Result<Option<(&'a Legacy, u32)>, DbError> {
    match found(conn, legacy)? {
        Found::Ready => Ok(None),
        Found::Adopt(version) => Ok(legacy.map(|legacy| (legacy, version))),
    }
}

fn adopt_plan(
    conn: &Connection,
    plans: &[Plan],
    legacy: &Legacy,
    version: u32,
) -> Result<(), DbError> {
    let plan = plans
        .iter()
        .find(|plan| plan.name == legacy.set)
        .ok_or_else(|| {
            DbError::Schema(format!("no plan {} to adopt the database as", legacy.set))
        })?;
    let migrations = plan
        .migrations
        .iter()
        .take(version as usize)
        .map(|migration| match migration {
            Migration::Ordinary(steps) => Ok(steps.clone()),
            Migration::Checked(_) => Err(DbError::Schema(format!(
                "the adopted version of {} includes a checked migration",
                legacy.set
            ))),
        })
        .collect::<Result<_, _>>()?;
    adopt_steps(
        conn,
        &Set {
            name: legacy.set,
            migrations,
        },
        version,
        legacy,
    )
}

fn migration_transaction<T>(
    conn: &mut Connection,
    run: impl FnOnce(&Connection) -> Result<T, DbError>,
) -> Result<T, DbError> {
    conn.pragma_update(None, "foreign_keys", "OFF")
        .map_err(failed)?;
    let result = (|| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(failed)?;
        let value = run(&tx)?;
        tx.commit().map_err(failed)?;
        Ok(value)
    })();
    let restored = conn
        .pragma_update(None, "foreign_keys", "ON")
        .map_err(failed);
    result.and_then(|value| restored.map(|()| value))
}

#[derive(Clone, Copy)]
enum PlanUpdate {
    Migrate,
    Initialize,
}

impl Evolver<'_> {
    fn apply_plans(
        &self,
        plans: &[Plan],
        legacy: Option<&Legacy>,
        update: PlanUpdate,
    ) -> Result<Vec<Upgrade>, DbError> {
        migration_transaction(&mut *lock(self.conn)?, |conn| {
            let adoption = plan_adoption(conn, legacy)?;
            let versions = recorded_versions(conn, plans, adoption)?;
            let (upgrades, migrations) = kkt_db::plan_migrations(&versions)?;
            if adoption.is_none() && migrations.is_empty() {
                return Ok(upgrades);
            }
            if matches!(update, PlanUpdate::Initialize)
                && (adoption.is_some() || versions.iter().any(|(_, version)| *version != 0))
            {
                return Err(DbError::Schema(
                    "the database needs a plan migration before it can open".into(),
                ));
            }
            if let Some((legacy, version)) = adoption {
                adopt_plan(conn, plans, legacy, version)?;
            }
            for next in migrations {
                match next.migration {
                    Migration::Ordinary(steps) => {
                        apply_steps(conn, &next.before, steps)?;
                        check_references(conn)?;
                        record(conn, next.set, next.version)?;
                    }
                    Migration::Checked(migration) => {
                        replacement::apply(
                            conn,
                            next.set,
                            next.version,
                            &next.before,
                            &next.after,
                            migration,
                        )?;
                    }
                }
            }
            check_references(conn)?;
            Ok(upgrades)
        })
    }
}

impl EvolveChecked for Evolver<'_> {
    fn apply_checked(
        &self,
        set: &'static str,
        version: u32,
        before: &Schema,
        after: &Schema,
        migration: &CheckedMigration,
    ) -> Result<(), DbError> {
        migration_transaction(&mut *lock(self.conn)?, |conn| {
            if read_version(conn, set)?.checked_add(1) != Some(version) {
                return Err(DbError::Schema(
                    "the checked migration no longer matches the database".into(),
                ));
            }
            replacement::apply(conn, set, version, before, after, migration)
        })
    }

    fn pending_plans(&self, plans: &[Plan]) -> Result<Vec<Upgrade>, DbError> {
        kkt_db::pending_plans(&recorded_versions(&*lock(self.conn)?, plans, None)?)
    }

    fn migrate_plans(&self, plans: &[Plan]) -> Result<Vec<Upgrade>, DbError> {
        self.apply_plans(plans, None, PlanUpdate::Migrate)
    }
}

fn apply(
    conn: &mut Connection,
    set: &'static str,
    version: u32,
    before: &Schema,
    steps: &[Step],
) -> Result<(), DbError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(failed)?;
    apply_steps(&tx, before, steps)?;
    record(&tx, set, version)?;
    check_references(&tx)?;
    tx.commit().map_err(failed)
}

pub(crate) fn apply_steps(
    conn: &Connection,
    before: &Schema,
    steps: &[Step],
) -> Result<(), DbError> {
    let mut schema = before.clone();
    for step in steps {
        make(conn, step)?;
        step.apply_to(&mut schema)?;
        match step {
            Step::AddConstraint { table, constraint } => {
                if let Some(query) = ddl::breaking(table, constraint) {
                    let broken: bool = conn
                        .prepare(&query)
                        .and_then(|mut s| s.exists([]))
                        .map_err(failed)?;
                    if broken {
                        return Err(DbError::Constraint {
                            table: table.to_string(),
                            column: None,
                            kind: kkt_db::ConstraintKind::Positive,
                        });
                    }
                }
            }
            Step::AddSearch { table, column } => {
                let rows: Vec<(i64, Option<String>)> = conn
                    .prepare(&format!(
                        "SELECT rowid, {} FROM {}",
                        sql::q(column),
                        sql::q(table)
                    ))
                    .and_then(|mut s| {
                        s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                            .collect::<rusqlite::Result<Vec<_>>>()
                    })
                    .map_err(failed)?;
                let indexer = kkt_db::search::Indexer::new();
                for (rowid, text) in rows {
                    if let Some(text) = text {
                        index_words(conn, table, rowid, &indexer.words(&text)).map_err(failed)?;
                    }
                }
            }
            Step::Fill { run, .. } => {
                let connection = SqliteConnection::new(conn, &schema, true);
                run(&connection.connection(&schema))?;
                connection.check_write()?;
            }
            Step::AddTable(_) | Step::AddColumn { .. } | Step::AddIndex { .. } => {}
        }
    }
    Ok(())
}

/// Makes what a step declares: its tables, columns, indexes, triggers or
/// search index. Fills and backfills are the caller's.
pub(crate) fn make(conn: &Connection, step: &Step) -> Result<(), DbError> {
    let (table, statements) = match step {
        Step::AddTable(t) => (t.name, ddl::add_table(t)),
        Step::AddColumn { table, column } => (*table, ddl::add_column(table, column)),
        Step::AddIndex { table, index } => (
            *table,
            vec![ddl::add_index(table, index.name, &index.columns)],
        ),
        Step::AddConstraint { table, constraint } => {
            (*table, ddl::add_constraint(table, constraint))
        }
        Step::AddSearch { table, .. } => (*table, vec![ddl::add_search(table)]),
        Step::Fill { .. } => ("", Vec::new()),
    };
    for statement in statements {
        conn.execute(&statement, [])
            .map_err(|e| db_error(e, table))?;
    }
    Ok(())
}

/// Records `version` of `set` in `kkt_db_versions`, and marks the file as
/// recording its versions there.
pub(crate) fn record(conn: &Connection, set: &str, version: u32) -> Result<(), DbError> {
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {VERSIONS} (name TEXT PRIMARY KEY NOT NULL, version INTEGER NOT NULL)"
    ))
    .map_err(failed)?;
    conn.execute(
        &format!(
            "INSERT INTO {VERSIONS} (name, version) VALUES (?1, ?2)
             ON CONFLICT (name) DO UPDATE SET version = excluded.version"
        ),
        rusqlite::params![set, version],
    )
    .map_err(failed)?;
    conn.pragma_update(None, "user_version", MANAGED)
        .map_err(failed)
}

/// A reference that names no row: the table and rowid of the row that
/// holds it, and the table it names.
pub(crate) fn dangling(
    conn: &Connection,
) -> Result<Option<(String, Option<i64>, String)>, DbError> {
    let mut statement = conn
        .prepare(r#"SELECT "table", rowid, parent FROM pragma_foreign_key_check"#)
        .map_err(failed)?;
    let mut rows = statement.query([]).map_err(failed)?;
    match rows.next().map_err(failed)? {
        Some(r) => Ok(Some((
            r.get(0).map_err(failed)?,
            r.get(1).map_err(failed)?,
            r.get(2).map_err(failed)?,
        ))),
        None => Ok(None),
    }
}

/// Fails if any reference names no row, naming the table that holds it.
pub(crate) fn check_references(conn: &Connection) -> Result<(), DbError> {
    if let Some((table, _, _)) = dangling(conn)? {
        return Err(DbError::Constraint {
            table,
            column: None,
            kind: kkt_db::ConstraintKind::Reference,
        });
    }
    Ok(())
}

/// Brings the database on `writer` up to date with `sets` and opens it.
/// With `migrate` false, the database must already be up to date; the
/// caller has refused it otherwise, so nothing here writes.
fn open_with(
    writer: Arc<Mutex<Connection>>,
    sets: &[Set],
    legacy: Option<&Legacy>,
    file: bool,
    migrate: bool,
    guard: Option<Guard>,
    readers: impl FnOnce() -> Result<Vec<Mutex<Connection>>, DbError>,
) -> Result<Arc<dyn Backend>, DbError> {
    let found = found(&*lock(&writer)?, legacy)?;
    if let (Found::Adopt(version), Some(legacy)) = (found, legacy) {
        let Some(set) = sets.iter().find(|s| s.name == legacy.set) else {
            return Err(DbError::Schema(format!(
                "no set {} to adopt the database as",
                legacy.set
            )));
        };
        adopt(&mut *lock(&writer)?, set, version, legacy)?;
    }
    if file {
        lock(&writer)?
            .pragma_update(None, "journal_mode", "WAL")
            .map_err(failed)?;
    }
    if migrate {
        Evolver { conn: &writer }.migrate(sets)?;
    }
    let schema = Schema::latest(sets)?;
    Ok(Arc::new(Store(Arc::new(Connections {
        writer,
        readers: readers()?,
        next_reader: AtomicUsize::new(0),
        schema,
        _guard: guard,
    }))))
}

/// A database locked for an upgrade ([`SqlitePlace::lock_for_upgrade`]),
/// until the upgrade ends or this is dropped. A program that does not know
/// the guard is not kept out before the upgrade itself: what it commits
/// until then is in the upgraded database.
pub struct UpgradeLock {
    place: SqlitePlace,
    locked: staged::Locked,
}

impl UpgradeLock {
    /// As [`SqlitePlace::pending_plans`].
    pub fn pending_plans(&self, plans: &[Plan]) -> Result<Vec<Upgrade>, DbError> {
        self.place.pending_plans_guarded(plans)
    }

    /// As [`SqlitePlace::adoption`].
    pub fn adoption(&self) -> Result<Option<i64>, DbError> {
        self.place.adoption_guarded()
    }

    /// Refuses, before anything is made, an upgrade whose new file could not
    /// take the database's place: another program has the database open
    /// ([`UpgradeError::InUse`]), it has more than one name, it is mounted
    /// on its own, it belongs to another user, a new file in its folder
    /// cannot be given its owner, mode and access list (ACL), the database
    /// or its folder is marked immutable or append-only, or an access list
    /// denies replacing it. [`UpgradeLock::upgrade`] checks this too, first;
    /// this is for a program that does more before the upgrade, such as a
    /// backup. A program that opens the database after the check is found
    /// when the upgrade itself starts, if it holds SQLite's locks then.
    pub fn check(&self) -> Result<(), UpgradeError> {
        staged::check(&self.locked)
    }

    /// Lets the database go after [`UpgradeLock::check`] refused the
    /// upgrade, leaving its folder as the lock found it: the guard file is
    /// removed, while it is still held, if this lock made it. The reads and
    /// the check before it make nothing else there.
    pub fn refused(self) -> Result<(), StepError> {
        self.locked.refused()
    }

    /// As [`copy_database`], to the new file `to`.
    pub fn copy_to(&self, to: &std::path::Path) -> Result<(), DbError> {
        copy_guarded(&self.place.path, to, self.place.options.busy_timeout)
    }

    /// Upgrades the database on a copy, as [`SqlitePlace::upgrade_staged`]
    /// describes. The database stays locked until this is dropped, for what
    /// a program does about the upgrade before anyone else opens it. Drop it
    /// before opening the database: this process's own opens are refused
    /// until then.
    ///
    /// Each call is an upgrade of its own, of the database as the last one
    /// left it: as it was, after one that did not change it, and upgraded,
    /// after one that succeeded, where migrations already made are not made
    /// again.
    ///
    /// Returns the extended attributes the new file does not have, for the
    /// caller to report.
    pub fn upgrade(
        &self,
        upgrade: impl FnOnce(&SqlitePlace) -> Result<(), DbError>,
    ) -> Result<Vec<AttributeNotKept>, UpgradeError> {
        staged::upgrade(&self.locked, |copy| upgrade(&self.place.at(copy)))
    }
}

/// Why creating a new database file did not succeed.
#[derive(Debug, thiserror::Error)]
pub enum CreateError {
    /// A file or folder already exists at that path; it was not opened.
    #[error("a database file already exists")]
    Exists,
    /// Opening a missing path failed.
    #[error("{0}")]
    Open(#[source] DbError),
}

/// A database file.
pub struct SqlitePlace {
    pub(crate) path: std::path::PathBuf,
    options: Options,
    legacy: Option<Legacy>,
    pub(crate) locking: Locking,
}

impl SqlitePlace {
    /// Whether the database path exists, without opening it.
    pub fn exists(path: &std::path::Path) -> bool {
        path.exists()
    }

    pub fn new(path: &std::path::Path, options: Options) -> SqlitePlace {
        SqlitePlace {
            path: path.to_path_buf(),
            options,
            legacy: None,
            locking: Locking::SYSTEM,
        }
    }

    /// Adopts a database from before kkt-db as `legacy` says, instead of
    /// refusing it.
    pub fn adopting(mut self, legacy: Legacy) -> SqlitePlace {
        self.legacy = Some(legacy);
        self
    }

    /// The `user_version` of a database from before kkt-db that opening
    /// the file would adopt; `None` for any other file. Changes nothing.
    pub fn adoption(&self) -> Result<Option<i64>, DbError> {
        if !self.path.exists() {
            return Ok(None);
        }
        // Declared first, so dropped after the connection.
        let _guard = Guard::for_open(&self.path, IfMissing::GoOn, self.locking)?;
        self.adoption_guarded()
    }

    /// The caller holds the guard.
    fn adoption_guarded(&self) -> Result<Option<i64>, DbError> {
        let conn = recorded_reader(&self.path)?;
        match found(&conn, self.legacy.as_ref())? {
            Found::Adopt(_) => conn
                .pragma_query_value(None, "user_version", |r| r.get(0))
                .map(Some)
                .map_err(failed),
            Found::Ready => Ok(None),
        }
    }

    /// Opens a new database file, refusing an existing path before opening it.
    pub fn create(&self, sets: &[Set]) -> Result<Arc<dyn Backend>, CreateError> {
        if self.path.exists() {
            return Err(CreateError::Exists);
        }
        self.open(sets).map_err(CreateError::Open)
    }

    /// Opens the file (creating it if needed) and brings its tables up to
    /// date with `sets`.
    pub fn open(&self, sets: &[Set]) -> Result<Arc<dyn Backend>, DbError> {
        let guard = Guard::for_open(&self.path, IfMissing::Make, self.locking)?;
        let writer = Connection::open(&self.path).map_err(failed)?;
        configure(&writer, self.options.busy_timeout)?;
        // Nothing is written before the file is known to be one kkt opens,
        // or has been adopted: a refused file is left exactly as it was.
        // Only then does it go over to WAL.
        let (path, options) = (self.path.clone(), self.options);
        open_with(
            Arc::new(Mutex::new(writer)),
            sets,
            self.legacy.as_ref(),
            true,
            true,
            guard,
            move || {
                (0..options.readers)
                    .map(|_| {
                        let reader = read_only(&path)?;
                        configure(&reader, options.busy_timeout)?;
                        Ok(Mutex::new(reader))
                    })
                    .collect()
            },
        )
    }

    /// As [`SqlitePlace::create`], with checked migration plans.
    pub fn create_plans(&self, plans: &[Plan]) -> Result<Arc<dyn Backend>, CreateError> {
        if self.path.exists() {
            return Err(CreateError::Exists);
        }
        self.migrate_plans(plans).map_err(CreateError::Open)?;
        self.open_plans(plans).map_err(CreateError::Open)
    }

    /// Upgrades the file on a copy, which then takes its place: for an
    /// upgrade that drops or rebuilds tables, so that nothing short of a
    /// whole, checked upgrade ever reaches the original. `upgrade` is given
    /// the copy as a place with this one's options and legacy adoption, and
    /// must have closed every connection to it when it returns. When this
    /// returns, the upgraded file is closed; open it as usual.
    ///
    /// The upgrade is offline. No other program may have the database open
    /// from its start to its end. This crate's own opens keep to that by
    /// themselves. The upgrade also refuses to start while another process
    /// holds SQLite's default locks on the database, and keeps such a
    /// process out until the end. It cannot see a connection that takes no lock: one opened
    /// `immutable=1` or with locking off, an idle one to a file in a
    /// rollback journal mode, or one that has not used the database yet.
    /// Nor can it see a connection of this process made outside this
    /// crate. Those are the operator's to stop.
    ///
    /// Before the copy, SQLite writes what is in the database's log into its
    /// main file, as it does when a program closes the database. That is all
    /// that is written to the original: until the copy takes its place, an
    /// error leaves it with the same rows, and says it was not changed. If
    /// the process ends at any point, the file in place is the old database
    /// with every commit, or the upgraded one, for any program that opens
    /// it; the next open through this crate removes the unfinished copy.
    /// Nothing is ever put back beside the database, so a backup restored
    /// over it by then is what opens.
    ///
    /// The upgrade needs file locks (`flock`). Where the file system has
    /// none, it is refused before anything is written, though the database
    /// still opens as usual.
    ///
    /// The new file has the old one's owner, permissions and access list
    /// (ACL), or the upgrade is refused. It has the old one's other extended
    /// attributes too, on Linux and macOS, but for those returned. A database
    /// that could not be replaced, for any reason [`UpgradeLock::check`]
    /// gives, is refused before anything is made, and the folder is left as
    /// it was found ([`UpgradeLock::refused`]). The folder needs
    /// room for a second copy of the database and for what upgrading it
    /// adds.
    pub fn upgrade_staged(
        &self,
        upgrade: impl FnOnce(&SqlitePlace) -> Result<(), DbError>,
    ) -> Result<Vec<AttributeNotKept>, UpgradeError> {
        let lock = self.lock_for_upgrade()?;
        if let Err(refusal) = lock.check() {
            return Err(match lock.refused() {
                Ok(()) => refusal,
                Err(left) => UpgradeError::RefusedGuardLeft {
                    refusal: Box::new(refusal),
                    left,
                },
            });
        }
        lock.upgrade(upgrade)
    }

    /// Keeps every other open through this crate out of the database until
    /// the lock is dropped, and clears away one that was
    /// interrupted: for a program that has more to do under the same lock,
    /// such as a backup before [`UpgradeLock::upgrade`] and tidying after it.
    ///
    /// It is refused while another open holds the database, and where the
    /// file system has no file locks. While this is held, this process's
    /// own opens of the database are refused too: use the lock's methods.
    pub fn lock_for_upgrade(&self) -> Result<UpgradeLock, UpgradeError> {
        Ok(UpgradeLock {
            place: self.at(&self.path),
            locked: staged::lock(&self.path, self.locking)?,
        })
    }

    /// The same place, for another file.
    pub(crate) fn at(&self, path: &std::path::Path) -> SqlitePlace {
        SqlitePlace {
            path: path.to_path_buf(),
            options: self.options,
            legacy: self.legacy.clone(),
            locking: self.locking,
        }
    }

    /// Reports plan upgrades without creating a database or applying a
    /// migration. A missing database has every plan at version zero.
    pub fn pending_plans(&self, plans: &[Plan]) -> Result<Vec<Upgrade>, DbError> {
        if !self.path.exists() {
            let versions: Vec<_> = plans.iter().map(|plan| (plan, 0)).collect();
            return kkt_db::pending_plans(&versions);
        }
        // Declared first, so dropped after the connection.
        let _guard = Guard::for_open(&self.path, IfMissing::GoOn, self.locking)?;
        self.pending_plans_guarded(plans)
    }

    /// The caller holds the guard.
    fn pending_plans_guarded(&self, plans: &[Plan]) -> Result<Vec<Upgrade>, DbError> {
        let conn = recorded_reader(&self.path)?;
        let adoption = plan_adoption(&conn, self.legacy.as_ref())?;
        kkt_db::pending_plans(&recorded_versions(&conn, plans, adoption)?)
    }

    /// Applies all pending plans and any configured legacy adoption in
    /// one transaction. The file keeps its journal mode, and the
    /// connection closes before this returns, on success or error. It
    /// changes the file at this place: to leave the original alone until
    /// the migration is whole, run it on the copy that
    /// [`SqlitePlace::upgrade_staged`] gives.
    pub fn migrate_plans(&self, plans: &[Plan]) -> Result<Vec<Upgrade>, DbError> {
        self.update_plans(plans, PlanUpdate::Migrate)
    }

    /// Creates the planned tables in a new database. An up-to-date database
    /// is left alone, and an older one must be migrated separately. The
    /// check and initialization use one transaction.
    pub fn initialize_plans(&self, plans: &[Plan]) -> Result<(), DbError> {
        self.update_plans(plans, PlanUpdate::Initialize).map(drop)
    }

    fn update_plans(&self, plans: &[Plan], update: PlanUpdate) -> Result<Vec<Upgrade>, DbError> {
        Schema::latest_plans(plans)?;
        // Declared first, so dropped after the connection.
        let _guard = Guard::for_open(&self.path, IfMissing::Make, self.locking)?;
        let conn = Connection::open(&self.path).map_err(failed)?;
        configure(&conn, self.options.busy_timeout)?;
        let writer = Mutex::new(conn);
        Evolver { conn: &writer }.apply_plans(plans, self.legacy.as_ref(), update)
    }

    /// Opens a database already migrated to the supplied plans.
    pub fn open_plans(&self, plans: &[Plan]) -> Result<Arc<dyn Backend>, DbError> {
        let schema = Schema::latest_plans(plans)?;
        let guard = Guard::for_open(&self.path, IfMissing::Make, self.locking)?;
        let conn =
            Connection::open_with_flags(&self.path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
                .map_err(failed)?;
        configure(&conn, self.options.busy_timeout)?;
        let adoption = plan_adoption(&conn, self.legacy.as_ref())?;
        let pending = kkt_db::pending_plans(&recorded_versions(&conn, plans, adoption)?)?;
        if adoption.is_some() || !pending.is_empty() {
            return Err(DbError::Schema(
                "the database needs a plan migration before it can open".into(),
            ));
        }

        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(failed)?;
        let readers = (0..self.options.readers)
            .map(|_| {
                let reader = read_only(&self.path)?;
                configure(&reader, self.options.busy_timeout)?;
                Ok(Mutex::new(reader))
            })
            .collect::<Result<Vec<_>, DbError>>()?;
        Ok(Arc::new(Store(Arc::new(Connections {
            writer: Arc::new(Mutex::new(conn)),
            readers,
            next_reader: AtomicUsize::new(0),
            schema,
            _guard: guard,
        }))))
    }

    /// Opens the finished database file at this place read-only, for a
    /// read nobody else is writing to (a backup's copy): every connection
    /// is immutable, so SQLite creates no file beside it — no `-wal` or
    /// `-shm`, even for a WAL-mode database whose sidecars are gone — and
    /// nothing is written or migrated. A database that would need a
    /// migration first is refused before any write path, with
    /// [`DbError::Backend`] saying it is not at the current schema; a
    /// database from before kkt-db is likewise refused, the legacy
    /// adoption this place may carry notwithstanding. Because the file
    /// is immutable, only its main file is read: a copy whose data is
    /// still only in a `-wal` beside it is not this method's to read.
    ///
    /// It holds the file's guard if there is one, and makes none. With no
    /// guard file it cannot keep a staged upgrade from starting, and an
    /// immutable connection takes no lock the upgrade could see: each
    /// connection goes on reading the file it opened, old or new.
    pub fn open_read_only(&self, sets: &[Set]) -> Result<Arc<dyn Backend>, DbError> {
        let guard = Guard::for_open(&self.path, IfMissing::GoOn, self.locking)?;
        let first = immutable(&self.path)?;
        configure(&first, self.options.busy_timeout)?;
        let writer = Arc::new(Mutex::new(first));
        let pending = Evolver { conn: &writer }.pending(sets)?;
        if !pending.is_empty() {
            return Err(DbError::Backend(format!(
                "the database at {} is not at the current schema ({} set(s) would be upgraded); a read-only open does not migrate it",
                self.path.display(),
                pending.len()
            )));
        }
        let (path, options) = (self.path.clone(), self.options);
        open_with(writer, sets, None, false, false, guard, move || {
            (0..options.readers)
                .map(|_| {
                    let reader = immutable(&path)?;
                    configure(&reader, options.busy_timeout)?;
                    Ok(Mutex::new(reader))
                })
                .collect()
        })
    }

    /// Opens a finished, immutable copy for reads of columns shared between
    /// schema versions. The supplied sets describe the queries' column
    /// types. No migration history is consulted or changed; a query using
    /// a column absent from the copy fails at read time. It uses the guard as
    /// [`SqlitePlace::open_read_only`] does.
    pub fn open_snapshot(&self, sets: &[Set]) -> Result<Arc<dyn Backend>, DbError> {
        self.snapshot(Schema::latest(sets)?)
    }

    /// As [`SqlitePlace::open_snapshot`], with the tables and columns of
    /// `plans` at their latest versions.
    pub fn open_snapshot_plans(&self, plans: &[Plan]) -> Result<Arc<dyn Backend>, DbError> {
        self.snapshot(Schema::latest_plans(plans)?)
    }

    fn snapshot(&self, schema: Schema) -> Result<Arc<dyn Backend>, DbError> {
        let guard = Guard::for_open(&self.path, IfMissing::GoOn, self.locking)?;
        let conn = immutable(&self.path)?;
        conn.busy_timeout(Duration::ZERO).map_err(failed)?;
        Ok(Arc::new(Store(Arc::new(Connections {
            writer: Arc::new(Mutex::new(conn)),
            readers: Vec::new(),
            next_reader: AtomicUsize::new(0),
            schema,
            _guard: guard,
        }))))
    }

    /// Whether a finished, immutable copy has `table`, so a caller can tell
    /// which of a product's tables to read. It asks the file alone, whatever
    /// version it is at and whether or not it could be upgraded. SQLite
    /// creates no file beside it.
    pub fn snapshot_has_table(&self, table: &str) -> Result<bool, DbError> {
        // Declared first, so dropped after the connection.
        let _guard = Guard::for_open(&self.path, IfMissing::GoOn, self.locking)?;
        let conn = immutable(&self.path)?;
        conn.busy_timeout(Duration::ZERO).map_err(failed)?;
        conn.table_exists(None::<&str>, table).map_err(failed)
    }

    /// The upgrades opening the file with `sets` would make. Changes
    /// nothing; a file that is not there would be made from nothing.
    pub fn pending(&self, sets: &[Set]) -> Result<Vec<Upgrade>, DbError> {
        if !self.path.exists() {
            return Empty.pending(sets);
        }
        let _guard = Guard::for_open(&self.path, IfMissing::GoOn, self.locking)?;
        let conn = read_only(&self.path)?;
        if let Found::Adopt(version) = found(&conn, self.legacy.as_ref())? {
            // After adopting, the legacy set is at that version and the
            // others are new.
            return Ok(sets
                .iter()
                .map(|set| {
                    let from = match &self.legacy {
                        Some(l) if l.set == set.name => version,
                        _ => 0,
                    };
                    Upgrade {
                        set: set.name,
                        from,
                        to: set.latest(),
                    }
                })
                .filter(|u| u.from < u.to)
                .collect());
        }
        Evolver {
            conn: &Mutex::new(conn),
        }
        .pending(sets)
    }
}

/// A connection for reading what the database at `path` records, which
/// makes no file beside it. SQLite makes a `-wal` and a `-shm` for a
/// read-only connection to a database in WAL mode when they are missing,
/// so where the main file holds the whole database (WAL mode, and no
/// `-wal` that holds anything) it is read alone, as an immutable file.
/// Otherwise it is opened read-only, with the files already beside it; a
/// `-wal` that holds data with no `-shm` beside it, which only a removed
/// `-shm` leaves, is the one case in which SQLite makes one.
fn recorded_reader(path: &std::path::Path) -> Result<Connection, DbError> {
    if in_wal_mode(path)? && !log_holds_data(path)? {
        immutable(path)
    } else {
        read_only(path)
    }
}

/// Whether the header of the database file at `path` says WAL mode: its
/// read and write versions, bytes 18 and 19, are 2. A file too short to
/// say is not.
fn in_wal_mode(path: &std::path::Path) -> Result<bool, DbError> {
    use std::io::Read;
    let mut header = [0; 20];
    let read = std::fs::File::open(path).and_then(|mut file| file.read_exact(&mut header));
    match read {
        Ok(()) => Ok(header[18..20] == [2, 2]),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(DbError::Backend(format!(
            "could not read {}: {e}",
            path.display()
        ))),
    }
}

/// Whether a `-wal` beside the database at `path` holds anything.
fn log_holds_data(path: &std::path::Path) -> Result<bool, DbError> {
    // SQLite's files sit beside the file it opens, with symlinks followed.
    let real = crate::guard::real_path(path).map_err(|e| DbError::Backend(e.to_string()))?;
    let log = staged::beside(&real, "-wal");
    match std::fs::metadata(&log) {
        Ok(found) => Ok(found.len() > 0),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(DbError::Backend(format!(
            "could not look at {}: {e}",
            log.display()
        ))),
    }
}

pub(crate) fn read_only(path: &std::path::Path) -> Result<Connection, DbError> {
    use rusqlite::OpenFlags;
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(failed)
}

/// The path's own bytes, for the URI below: on Unix a path is bytes,
/// valid UTF-8 or not; on other platforms a path this cannot name is an
/// error, said as such rather than assumed UTF-8.
#[cfg(unix)]
fn path_bytes(path: &std::path::Path) -> Result<Vec<u8>, DbError> {
    use std::os::unix::ffi::OsStrExt;
    Ok(path.as_os_str().as_bytes().to_vec())
}

#[cfg(not(unix))]
fn path_bytes(path: &std::path::Path) -> Result<Vec<u8>, DbError> {
    path.to_str()
        .map(|text| text.as_bytes().to_vec())
        .ok_or_else(|| {
            DbError::Backend(format!(
                "{} is not valid UTF-8, which this platform's SQLite URI needs",
                path.display()
            ))
        })
}

/// A read-only connection that treats the file as immutable, so SQLite
/// creates nothing beside it (no `-wal` or `-shm`): for a finished file
/// nobody else is writing. The path's bytes are percent-encoded into
/// the URI.
pub(crate) fn immutable(path: &std::path::Path) -> Result<Connection, DbError> {
    use rusqlite::OpenFlags;
    let bytes = path_bytes(path)?;
    let mut uri = String::from("file:");
    for byte in &bytes {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'.' | b'-' | b'_' | b'~' => {
                uri.push(*byte as char)
            }
            other => uri.push_str(&format!("%{other:02X}")),
        }
    }
    uri.push_str("?immutable=1");
    Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(failed)
}

/// A database with no tables: every set at version 0.
struct Empty;

impl Evolve for Empty {
    fn version(&self, _: &'static str) -> Result<u32, DbError> {
        Ok(0)
    }

    fn apply(
        &self,
        _: &'static str,
        _: u32,
        _: &Schema,
        _: &Schema,
        _: &[Step],
    ) -> Result<(), DbError> {
        Err(DbError::Backend(
            "an empty database cannot be migrated".into(),
        ))
    }
}

/// A SQLite database held in memory, with one connection. Opening the same
/// place again finds what was written there.
#[cfg(any(test, feature = "testing"))]
#[derive(Clone)]
pub struct MemoryPlace {
    conn: Arc<Mutex<Connection>>,
}

#[cfg(any(test, feature = "testing"))]
impl MemoryPlace {
    pub fn new() -> Result<MemoryPlace, DbError> {
        let conn = Connection::open_in_memory().map_err(failed)?;
        configure(&conn, Duration::ZERO)?;
        Ok(MemoryPlace {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn open(&self, sets: &[Set]) -> Result<Arc<dyn Backend>, DbError> {
        open_with(self.conn.clone(), sets, None, false, true, None, || {
            Ok(Vec::new())
        })
    }

    /// Opens this in-memory database using checked migration plans.
    pub fn open_plans(&self, plans: &[Plan]) -> Result<Arc<dyn Backend>, DbError> {
        let schema = Schema::latest_plans(plans)?;
        Evolver { conn: &self.conn }.migrate_plans(plans)?;
        Ok(Arc::new(Store(Arc::new(Connections {
            writer: self.conn.clone(),
            readers: Vec::new(),
            next_reader: AtomicUsize::new(0),
            schema,
            _guard: None,
        }))))
    }

    pub fn pending(&self, sets: &[Set]) -> Result<Vec<Upgrade>, DbError> {
        Evolver { conn: &self.conn }.pending(sets)
    }

    /// Counts the steps SQLite takes on this database from now on. The same
    /// question over the same rows takes the same steps, so a test can tell
    /// how the work grows with no clock.
    pub fn count_steps(&self) -> Result<Arc<AtomicU64>, DbError> {
        let steps = Arc::new(AtomicU64::new(0));
        let counted = steps.clone();
        lock(&self.conn)?
            .progress_handler(
                1,
                Some(move || {
                    counted.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            )
            .map_err(failed)?;
        Ok(steps)
    }
}

/// Writes a copy of the database file at `from` to the new file `to` with
/// SQLite's online backup, so the copy is consistent even while a server
/// writes to `from`. The copy is one file (no write-ahead log beside it),
/// and it passes SQLite's integrity check before this returns.
pub fn copy_database(
    from: &std::path::Path,
    to: &std::path::Path,
    busy_timeout: Duration,
) -> Result<(), DbError> {
    let _guard = Guard::for_open(from, IfMissing::GoOn, Locking::SYSTEM)?;
    copy_guarded(from, to, busy_timeout)
}

/// The caller holds the guard of `from`.
fn copy_guarded(
    from: &std::path::Path,
    to: &std::path::Path,
    busy_timeout: Duration,
) -> Result<(), DbError> {
    use rusqlite::backup::{Backup, StepResult};
    let source = read_only(from)?;
    configure(&source, busy_timeout)?;
    // Reserve a private destination before SQLite opens it. create_new also
    // makes refusal of an existing destination atomic.
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(to).map_err(|e| match e.kind() {
        std::io::ErrorKind::AlreadyExists => {
            DbError::Backend(format!("{} already exists", to.display()))
        }
        _ => DbError::Backend(format!("could not create {}: {e}", to.display())),
    })?;
    let mut copy = Connection::open_with_flags(to, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(failed)?;
    configure(&copy, busy_timeout)?;
    {
        let backup = Backup::new(&source, &mut copy).map_err(failed)?;
        // All pages in one step (-1): one read transaction, so the copy is
        // the database at one moment. In WAL mode it does not block writers.
        // Both connections wait `busy_timeout` for locks, so busy is final.
        loop {
            match backup.step(-1).map_err(failed)? {
                StepResult::Done => break,
                StepResult::More => continue,
                waiting => {
                    return Err(DbError::Backend(format!(
                        "the database stayed {waiting:?}; try again"
                    )));
                }
            }
        }
    }
    copy.pragma_update(None, "journal_mode", "DELETE")
        .map_err(failed)?;
    let check: String = copy
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(failed)?;
    if check != "ok" {
        return Err(DbError::Backend(format!(
            "the copy failed SQLite's integrity check: {check}"
        )));
    }
    Ok(())
}
