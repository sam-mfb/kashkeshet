//! kkt's database contract ([`kkt_db`]) over SQLite: the only crate that
//! knows SQLite. The program picks it and hands stores the
//! [`kkt_db::Backend`] it opens. Reads and writes run on tokio's
//! blocking pool, since SQLite blocks.
//!
//! One connection writes, behind a lock, so writes run one at a time; each
//! write is an immediate transaction. Several read-only connections read,
//! each read in a deferred transaction, so it sees one state. In WAL mode
//! readers and the writer do not block each other. An in-memory database
//! has the one connection only.
//!
//! The schema is made by kkt-db's migration steps ([`ddl`]); the versions
//! applied are recorded per set in `kkt_db_versions`, and `user_version`
//! is set to [`MANAGED`] to say so. Search indexes are FTS5 tables over
//! the words kkt-db hands with each write, kept in the same transaction as
//! their rows.
//!
//! Every open of a file holds its guard, a lock on `<database>.guard`,
//! until the database is closed. An upgrade that cannot be made in place
//! ([`SqlitePlace::upgrade_staged`]) is made on a copy in
//! `<database>.staging/`, which then takes the original's place; the next
//! open clears away what an interrupted one left.

mod adopt;
mod conn;
mod ddl;
mod guard;
mod locks;
mod open;
mod partition;
mod replacement;
mod sql;
mod staged;

#[cfg(test)]
mod tests;

/// For a program's tests: a pause in an upgrade's check.
#[cfg(feature = "testing")]
pub mod testing;

pub use guard::guard_file;
#[cfg(any(test, feature = "testing"))]
pub use open::MemoryPlace;
pub use open::{CreateError, SqlitePlace, UpgradeLock, copy_database};
pub use staged::{
    AccessError, AttributeNotKept, Denial, FolderInTheWay, FolderRefused, InTheWay, NotReplaceable,
    StepError, Stuck, UpgradeError, UpgradeStep,
};

use std::time::Duration;

/// The `user_version` of a database whose versions are recorded in
/// `kkt_db_versions`. Databases kkt made before kkt-db count their
/// migrations in `user_version`, from 1 to 22.
pub const MANAGED: i64 = 1000;

/// How a database file is opened.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// How many read-only connections to keep.
    pub readers: usize,
    /// How long a connection waits for a lock another process holds.
    pub busy_timeout: Duration,
}

impl Options {
    /// Four read-only connections beside the one writer, and a five-second
    /// wait for a lock before failing.
    pub const DEFAULT: Options = Options {
        readers: 4,
        busy_timeout: Duration::from_secs(5),
    };
}
