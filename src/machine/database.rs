//! The database file: opening it with the core's tables, what opening it
//! would upgrade, and copying it. The file is SQLite's (`kkt-db-sqlite`);
//! the store sees only the database it opens.

use kkt_db::{DbError, Upgrade};
use kkt_db_sqlite::{
    AttributeNotKept, Options, SqlitePlace, UpgradeError, UpgradeLock, copy_database,
};
use kkt_log::{Level, Log};
use kkt_log_tracing::TracingLog;
use kkt_rules::Db;
use std::path::{Path, PathBuf};

/// Why the database file could not be opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("could not open {}: {source}", path.display())]
    Open {
        path: PathBuf,
        #[source]
        source: DbError,
    },
    /// Its tables are an older version's, and were not brought up to date.
    #[error("could not upgrade {}: {source}", path.display())]
    Upgrade {
        path: PathBuf,
        #[source]
        source: Box<UpgradeError>,
    },
}

impl OpenError {
    /// Whether the upgrade was refused because another program has the
    /// database open.
    pub fn in_use(&self) -> bool {
        matches!(
            self,
            OpenError::Upgrade { source, .. }
                if matches!(**source, UpgradeError::GuardHeld | UpgradeError::InUse(_))
        )
    }
}

/// Why the upgrade opening the database file would make could not be read.
#[derive(Debug, thiserror::Error)]
#[error("could not read {}: {source}", path.display())]
pub struct PendingError {
    pub path: PathBuf,
    #[source]
    pub source: DbError,
}

fn place(path: &Path) -> SqlitePlace {
    SqlitePlace::new(path, Options::DEFAULT).adopting(kkt_rules::legacy(TOO_OLD.into()))
}

/// What a database older than kkt-rules' history adopts is told: older
/// databases upgrade through 0.10 first.
const TOO_OLD: &str = "this database is from a kkt version older than 0.10.0; upgrade it with kkt 0.10 first, then with this version";

/// An upgrade opening the file would make, for the log and the backup
/// before it: from what, to what.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingUpgrade {
    pub from: String,
    pub to: String,
}

/// Opens the database file at `path`, creating it if needed, and brings its
/// tables up to date: on a copy, if it has an older version's. `kkt serve`
/// makes that upgrade itself first, after a backup.
pub fn open(path: &Path) -> Result<Db, OpenError> {
    let pending = pending_upgrade(path)
        .map_err(|PendingError { path, source }| OpenError::Open { path, source })?;
    if pending.is_some() {
        let not_kept = lock_for_upgrade(path)
            .and_then(|locked| locked.upgrade())
            .map_err(|source| OpenError::Upgrade {
                path: path.to_path_buf(),
                source: Box::new(source),
            })?;
        for attribute in not_kept {
            TracingLog.record(
                Level::Warn,
                module_path!(),
                format_args!("{attribute}"),
                &[],
            );
        }
    }
    let place = place(path);
    let plans = [kkt_rules::plan()];
    place
        .migrate_plans(&plans)
        .and_then(|_| place.open_plans(&plans))
        .map(Db::new)
        .map_err(|source| OpenError::Open {
            path: path.to_path_buf(),
            source,
        })
}

/// The upgrade opening the file at `path` would make to tables already
/// there, adopting a database from before kkt-db included. `None` when
/// there is no file, it has no tables yet, or they are up to date.
/// Changes nothing.
pub fn pending_upgrade(path: &Path) -> Result<Option<PendingUpgrade>, PendingError> {
    let place = place(path);
    place
        .pending_plans(&[kkt_rules::plan()])
        .and_then(|upgrades| Ok(described(upgrades, place.adoption()?)))
        .map_err(|source| PendingError {
            path: path.to_path_buf(),
            source,
        })
}

/// The upgrade to tables already there, if `upgrades` has one or an older
/// file is adopted, from its version `adopted`.
fn described(upgrades: Vec<Upgrade>, adopted: Option<i64>) -> Option<PendingUpgrade> {
    let core = |u: &Upgrade| format!("{} {}", u.set, u.to);
    if let Some(old) = adopted {
        let to = match upgrades.first() {
            Some(u) => core(u),
            None => format!("{} {}", kkt_rules::CORE, kkt_rules::plan().migrations.len()),
        };
        return Some(PendingUpgrade {
            from: old.to_string(),
            to,
        });
    }
    upgrades
        .into_iter()
        .find(|u| u.from > 0)
        .map(|u| PendingUpgrade {
            from: format!("{} {}", u.set, u.from),
            to: core(&u),
        })
}

/// The database file at `path`, locked for an upgrade: no other kkt opens
/// it until this is dropped. Clears away what an
/// interrupted upgrade left.
pub struct Locked {
    path: PathBuf,
    lock: UpgradeLock,
}

/// Locks the existing database file at `path` for an upgrade.
pub fn lock_for_upgrade(path: &Path) -> Result<Locked, UpgradeError> {
    Ok(Locked {
        path: path.to_path_buf(),
        lock: place(path).lock_for_upgrade()?,
    })
}

impl Locked {
    /// As [`pending_upgrade`].
    pub fn pending_upgrade(&self) -> Result<Option<PendingUpgrade>, PendingError> {
        self.lock
            .pending_plans(&[kkt_rules::plan()])
            .and_then(|upgrades| Ok(described(upgrades, self.lock.adoption()?)))
            .map_err(|source| PendingError {
                path: self.path.clone(),
                source,
            })
    }

    /// As [`copy`], to the new file `to`.
    pub fn copy_to(&self, to: &Path) -> Result<(), kkt_backup_os::CopyError> {
        Ok(self.lock.copy_to(to)?)
    }

    /// Brings the tables up to date on a copy, which then takes the file's
    /// place. Returns the extended attributes the new file does not have.
    pub fn upgrade(&self) -> Result<Vec<AttributeNotKept>, UpgradeError> {
        self.lock
            .upgrade(|copy| copy.migrate_plans(&[kkt_rules::plan()]).map(drop))
    }
}

/// The highest message ID in the database at `path`, for a backup's
/// about file. Reads only the finished copy, from the table messages are in
/// at the version the copy is at. It never migrates the file, creates journal files or waits for a writer.
/// `Ok(None)` when there are no messages. The read runs on this
/// runtime's blocking pool, as the database's own reads do, so it is
/// called from inside the runtime, on the finished copy a backup made.
pub fn highest_message_id(path: &Path) -> Result<Option<i64>, HighestError> {
    let place = place(path);
    let plans = [kkt_rules::plan()];
    let unopened = |source| HighestError::Open {
        path: path.to_path_buf(),
        source,
    };
    // The copy's own tables say which to read: a database too old to be
    // upgraded still has a highest message.
    let before_orgs = !place
        .snapshot_has_table(kkt_rules::MESSAGES_BY_ORG)
        .map_err(unopened)?;
    let backend = if before_orgs {
        place.open_snapshot(&[kkt_rules::schema()])
    } else {
        place.open_snapshot_plans(&plans)
    }
    .map_err(unopened)?;
    let db = kkt_rules::Db::new(backend);
    let access = kkt_rules::DirectAccess::new(
        db,
        kkt_api_agent::SwarmId::main(),
        std::sync::Arc::new(kkt_clock_system::SystemClock),
    );
    let operator = kkt_api_agent::Operator::new(
        kkt_api_agent::Permissions::of(
            &[kkt_api_agent::Permission::Read],
            kkt_api_agent::Scope::Server,
            kkt_api_agent::UserId::main(),
            None,
        ),
        kkt_api_agent::Audit::CommandLine,
    );
    tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(async {
            if before_orgs {
                access.highest_message_id_before_orgs(&operator).await
            } else {
                access.highest_message_id(&operator).await
            }
        })
    })
    .map_err(|source| HighestError::Read {
        path: path.to_path_buf(),
        source,
    })
}

/// Why the highest message ID in a database could not be read.
#[derive(Debug, thiserror::Error)]
pub enum HighestError {
    /// The database could not be opened read-only.
    #[error("could not open {} read-only: {source}", path.display())]
    Open {
        path: PathBuf,
        #[source]
        source: DbError,
    },
    /// The highest ID could not be read from the opened database.
    #[error("could not read the highest message ID in {}: {source}", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: kkt_api_agent::RuleError,
    },
}

/// Writes a consistent copy of the database file at `from` to the new file
/// `to`, even while a server writes to `from`. A failure is the database's
/// own error, for the backup to give as its cause.
pub fn copy(from: &Path, to: &Path) -> Result<(), kkt_backup_os::CopyError> {
    Ok(copy_database(from, to, Options::DEFAULT.busy_timeout)?)
}
