//! Exercise the checked contract using SQLite itself.

use super::{Evolver, MemoryPlace, Options, SqlitePlace};
use crate::{partition, sql};
use kkt_db::search::{Excerpt, Search};
use kkt_db::testing::{
    CheckedPlace, IndexCorruption, Place, conformance_checked, conformance_partitioned,
};
use kkt_db::{
    Backend, BackendExt, CheckedMigration, CheckedStep, Column, Constraint, DbError, Evolve,
    EvolveChecked, Insert, Legacy, Migration, Pair, Plan, Schema, Select, Set, Step, Table,
    Upgrade,
};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{Connection, ffi};
use std::cell::Cell;
use std::sync::Arc;

struct CheckedMemory {
    db: MemoryPlace,
    damage: Cell<Option<(&'static str, IndexCorruption)>>,
}

impl CheckedMemory {
    fn new() -> Self {
        Self {
            db: MemoryPlace::new().unwrap(),
            damage: Cell::new(None),
        }
    }

    fn evolver(&self) -> Evolver<'_> {
        Evolver {
            conn: &self.db.conn,
        }
    }
}

impl Place for CheckedMemory {
    fn open(&self, sets: &[Set]) -> Result<Arc<dyn Backend>, DbError> {
        self.db.open(sets)
    }

    fn pending(&self, sets: &[Set]) -> Result<Vec<Upgrade>, DbError> {
        self.db.pending(sets)
    }
}

impl Evolve for CheckedMemory {
    fn version(&self, set: &'static str) -> Result<u32, DbError> {
        self.evolver().version(set)
    }

    fn apply(
        &self,
        set: &'static str,
        version: u32,
        before: &Schema,
        after: &Schema,
        steps: &[Step],
    ) -> Result<(), DbError> {
        self.evolver().apply(set, version, before, after, steps)
    }
}

impl EvolveChecked for CheckedMemory {
    fn apply_checked(
        &self,
        set: &'static str,
        version: u32,
        before: &Schema,
        after: &Schema,
        migration: &CheckedMigration,
    ) -> Result<(), DbError> {
        self.evolver()
            .apply_checked(set, version, before, after, migration)
    }

    fn pending_plans(&self, plans: &[Plan]) -> Result<Vec<Upgrade>, DbError> {
        self.evolver().pending_plans(plans)
    }

    fn migrate_plans(&self, plans: &[Plan]) -> Result<Vec<Upgrade>, DbError> {
        let Some((table, corruption)) = self.damage.take() else {
            return self.evolver().migrate_plans(plans);
        };
        let mut plans = plans.to_vec();
        let pair = plans
            .iter_mut()
            .flat_map(|plan| &mut plan.migrations)
            .find_map(|migration| {
                let Migration::Checked(migration) = migration else {
                    return None;
                };
                migration.pairs.iter_mut().find(|pair| pair.new == table)
            })
            .expect("fixture has a copy to corrupt");
        // SAFETY: the place owns this handle until the synchronous migration
        // and its callbacks finish. The test uses it only inside the callback,
        // while the production evolver holds the lock.
        let handle = unsafe { self.db.conn.lock().unwrap().handle() };
        let copy = std::mem::replace(&mut pair.copy, damage_after_copy);
        DAMAGE.with(|slot| {
            assert!(
                slot.replace(Some(Damage {
                    table,
                    corruption,
                    copy,
                    handle
                }))
                .is_none()
            )
        });
        let result = self.evolver().migrate_plans(&plans);
        DAMAGE.with(|slot| assert!(slot.take().is_none(), "the index was never damaged"));
        result
    }
}

impl CheckedPlace for CheckedMemory {
    fn open_plans(&self, plans: &[Plan]) -> Result<Arc<dyn Backend>, DbError> {
        self.db.open_plans(plans)
    }

    fn fail_next_drop(&self, table: &'static str) -> DbError {
        let mut armed = true;
        self.db.conn.lock().unwrap().authorizer(Some(move |context: AuthContext<'_>| {
            if armed && matches!(context.action, AuthAction::DropTable { table_name } if table_name == table) {
                armed = false;
                Authorization::Deny
            } else {
                Authorization::Allow
            }
        })).unwrap();
        DbError::Backend("not authorized".into())
    }

    fn corrupt_next_index(&self, table: &'static str, corruption: IndexCorruption) {
        self.damage.set(Some((table, corruption)));
    }
}

struct Damage {
    table: &'static str,
    corruption: IndexCorruption,
    copy: fn(&kkt_db::Connection) -> Result<(), DbError>,
    handle: *mut ffi::sqlite3,
}

thread_local! {
    static DAMAGE: Cell<Option<Damage>> = const { Cell::new(None) };
}

fn damage_after_copy(connection: &kkt_db::Connection) -> Result<(), DbError> {
    let damage = DAMAGE.with(|slot| slot.take().expect("index damage was scheduled"));
    (damage.copy)(connection)?;
    // SAFETY: this borrows the same handle for one synchronous callback,
    // with no statement running on it. The temporary wrapper never closes
    // the handle, and the evolver still owns its mutex guard.
    let conn = unsafe { Connection::from_handle(damage.handle) }.unwrap();
    let indexes = partition::indexes(&conn, damage.table).unwrap();
    let from = &indexes[0];
    let rowid: i64 = conn
        .query_row(
            &format!("SELECT rowid FROM {} ORDER BY rowid LIMIT 1", sql::q(from)),
            [],
            |row| row.get(0),
        )
        .unwrap();
    match damage.corruption {
        IndexCorruption::MissingRow => partition::remove(&conn, from, rowid).unwrap(),
        IndexCorruption::WrongPartition => partition::set(&conn, &indexes[1], rowid, None).unwrap(),
    }
    Ok(())
}

#[tokio::test]
async fn sqlite_keeps_the_checked_contract() {
    conformance_checked(|| Box::new(CheckedMemory::new())).await;
}

#[tokio::test]
async fn sqlite_keeps_the_partitioned_contract() {
    conformance_partitioned(|| Box::new(CheckedMemory::new())).await;
}

fn table(name: &'static str) -> Table {
    Table::new(
        name,
        vec![Column::key("id"), Column::text("body")],
        vec!["id"],
    )
}

fn legacy_plan() -> Plan {
    Plan {
        name: "notes",
        migrations: vec![
            Migration::Ordinary(vec![Step::AddTable(table("notes"))]),
            Migration::Checked(CheckedMigration {
                steps: vec![Step::AddTable(table("new_notes"))],
                checked: vec![],
                pairs: vec![Pair {
                    old: "notes",
                    new: "new_notes",
                    carry_key: true,
                    copy: |c| {
                        assert_eq!(c.last_key()?, 9);
                        for row in c.select(&Select::columns("notes", &["id", "body"]))? {
                            c.insert(
                                &Insert::new("new_notes")
                                    .value("id", row.get::<i64>(0)?)
                                    .value("body", row.get::<String>(1)?),
                            )?;
                        }
                        Ok(())
                    },
                    check: |c| {
                        assert_eq!(c.last_key()?, 9);
                        let old = c.select(&Select::columns("notes", &["id", "body"]))?;
                        assert_eq!(
                            old,
                            c.select(&Select::columns("new_notes", &["id", "body"]))?
                        );
                        Ok(())
                    },
                }],
            }),
        ],
    }
}

#[tokio::test]
async fn file_plan_adopts_and_migrates_in_one_transaction_and_preserves_journal_mode() {
    for journal in ["delete", "wal"] {
        let scratch = kkt_scratch::Dir::new(&format!("sqlite-plan-adoption-{journal}"));
        let path = scratch.join("old.db");
        let missing = SqlitePlace::new(&path, Options::DEFAULT);
        assert_eq!(
            missing.pending_plans(&[legacy_plan()]).unwrap(),
            [Upgrade {
                set: "notes",
                from: 0,
                to: 2
            }]
        );
        assert!(!path.exists());
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "journal_mode", journal).unwrap();
        conn.execute_batch(
            "CREATE TABLE notes (id INTEGER PRIMARY KEY AUTOINCREMENT, body TEXT NOT NULL);
             INSERT INTO notes VALUES (4, 'old'), (9, 'deleted');
             DELETE FROM notes WHERE id = 9;
             PRAGMA user_version = 42;",
        )
        .unwrap();
        drop(conn);
        let original = std::fs::read(&path).unwrap();
        let place = SqlitePlace::new(&path, Options::DEFAULT).adopting(Legacy {
            set: "notes",
            adopted: vec![(42, 1)],
            dropped: Vec::new(),
            too_old: "unsupported legacy file".into(),
        });
        let expect_upgrade = vec![Upgrade {
            set: "notes",
            from: 1,
            to: 2,
        }];
        assert_eq!(
            place.pending_plans(&[legacy_plan()]).unwrap(),
            expect_upgrade
        );
        assert_eq!(std::fs::read(&path).unwrap(), original);

        let mut plan = legacy_plan();
        let Migration::Checked(migration) = &mut plan.migrations[1] else {
            unreachable!("the fixture has a checked replacement");
        };
        let check = std::mem::replace(&mut migration.pairs[0].check, |_| {
            Err(DbError::Backend("notes replacement check refused".into()))
        });
        assert_eq!(
            place.migrate_plans(std::slice::from_ref(&plan)),
            Err(DbError::Backend("notes replacement check refused".into()))
        );
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(
            place.pending_plans(std::slice::from_ref(&plan)).unwrap(),
            expect_upgrade
        );

        let Migration::Checked(migration) = &mut plan.migrations[1] else {
            unreachable!("the fixture has a checked replacement");
        };
        migration.pairs[0].check = check;
        let plans = [plan];
        assert_eq!(place.migrate_plans(&plans).unwrap(), expect_upgrade);
        assert!(place.pending_plans(&plans).unwrap().is_empty());
        let conn = Connection::open(&path).unwrap();
        assert_eq!(
            conn.pragma_query_value::<String, _>(None, "journal_mode", |row| row.get(0))
                .unwrap(),
            journal
        );
        drop(conn);

        let db = place.open_plans(&plans).unwrap();
        let next = BackendExt::write(&*db, |c| {
            c.insert(&Insert::new("new_notes").value("body", "new"))
        })
        .await
        .unwrap();
        assert_eq!(next, Some(10));
    }
}

/// The names of the files in `folder`.
fn files_in(folder: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .unwrap()
        .map(|file| file.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// A finished copy, before its plan's last upgrade and after it, says which
/// it is and gives its rows. It keeps write-ahead mode, in which an ordinary
/// open would make files beside it; none is made, and the file is unchanged.
#[tokio::test]
async fn a_finished_copy_is_described_and_read_by_its_plan_and_left_alone() {
    let scratch = kkt_scratch::Dir::new("sqlite-plan-snapshot");
    let path = scratch.join("copy.db");
    let place = SqlitePlace::new(&path, Options::DEFAULT);
    let full = legacy_plan();
    let first = Plan {
        name: full.name,
        migrations: full.migrations[..1].to_vec(),
    };
    for (plan, table, lacks) in [(first, "notes", vec![(1, 2)]), (full, "new_notes", vec![])] {
        if table == "notes" {
            drop(place.create_plans(std::slice::from_ref(&plan)).unwrap());
            let conn = Connection::open(&path).unwrap();
            conn.execute("INSERT INTO notes VALUES (9, 'kept')", [])
                .unwrap();
        } else {
            place.migrate_plans(std::slice::from_ref(&plan)).unwrap();
        }
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "journal_mode", "wal").unwrap();
        drop(conn);
        // The opens above made the guard; a copy comes with none.
        std::fs::remove_file(scratch.join("copy.db.guard")).unwrap();
        let (files, bytes) = (files_in(&scratch), std::fs::read(&path).unwrap());
        assert_eq!(files, ["copy.db"]);

        let upgrades: Vec<_> = place
            .snapshot_upgrades(&[legacy_plan()])
            .unwrap()
            .iter()
            .map(|upgrade| (upgrade.from, upgrade.to))
            .collect();
        assert_eq!(upgrades, lacks, "{table}");
        let db = place.open_snapshot_plans(&[plan]).unwrap();
        let rows = BackendExt::read(&*db, move |c| c.select(&Select::columns(table, &["body"])))
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].get::<String>(0).unwrap(), "kept", "{table}");
        let written = BackendExt::write(&*db, move |c| {
            c.insert(&Insert::new(table).value("body", "new"))
        })
        .await;
        assert!(written.is_err(), "{table}");
        assert_eq!(files_in(&scratch), files, "{table}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "{table}");
    }
}

#[test]
fn creating_by_plans_refuses_a_file_that_is_there() {
    let scratch = kkt_scratch::Dir::new("sqlite-plan-create");
    let path = scratch.join("there.db");
    std::fs::write(&path, "someone's file").unwrap();
    let made = SqlitePlace::new(&path, Options::DEFAULT).create_plans(&[legacy_plan()]);
    assert!(matches!(made, Err(crate::CreateError::Exists)));
    assert_eq!(std::fs::read(&path).unwrap(), b"someone's file");
}

fn partition_plan() -> Plan {
    Plan {
        name: "notes",
        migrations: vec![Migration::Checked(CheckedMigration {
            steps: vec![Step::AddTable(
                Table::new(
                    "notes",
                    vec![
                        Column::key("id"),
                        Column::text("partition"),
                        Column::text("body"),
                    ],
                    vec!["id"],
                )
                .constraint(Constraint::Fixed("partition")),
            )],
            checked: vec![CheckedStep::AddSearch {
                table: "notes",
                column: "body",
                partition: "partition",
            }],
            pairs: Vec::new(),
        })],
    }
}

#[tokio::test]
async fn rollback_removes_a_new_partitions_physical_index() {
    let place = MemoryPlace::new().unwrap();
    let db = place.open_plans(&[partition_plan()]).unwrap();
    let failed = BackendExt::write(&*db, |c| {
        c.insert(
            &Insert::new("notes")
                .value("partition", "rollback")
                .value("body", "green bird"),
        )?;
        Err::<(), _>(DbError::Backend("abort the write".into()))
    })
    .await;
    assert_eq!(failed, Err(DbError::Backend("abort the write".into())));
    let conn = place.conn.lock().unwrap();
    assert!(!partition::exists(&conn, &partition::name("notes", "rollback")).unwrap());
}

#[tokio::test]
async fn a_partition_search_reads_only_its_fts_table() {
    let place = MemoryPlace::new().unwrap();
    let db = place.open_plans(&[partition_plan()]).unwrap();
    BackendExt::write(&*db, |c| {
        for partition in ["East", "east", ""] {
            c.insert(
                &Insert::new("notes")
                    .value("partition", partition)
                    .value("body", "green bird"),
            )?;
        }
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();

    let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let reads = observed.clone();
    place
        .conn
        .lock()
        .unwrap()
        .authorizer(Some(move |ctx: AuthContext<'_>| {
            if let AuthAction::Read { table_name, .. } = ctx.action {
                reads.lock().unwrap().push(table_name.to_string());
            }
            Authorization::Allow
        }))
        .unwrap();
    BackendExt::read(&*db, |c| {
        let search = Search {
            select: Select::columns("notes", &["id"]),
            terms: vec!["green".into()],
            excerpt: Excerpt {
                open: "[",
                close: "]",
                ellipsis: "...",
                words: 5,
            },
        };
        let hits = c.search_in(&search, &"East".into())?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].row.get::<i64>(0)?, 1);
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
    let target = partition::name("notes", "East");
    let sqlite_reads = observed.lock().unwrap();
    assert!(sqlite_reads.contains(&target));
    for table in sqlite_reads
        .iter()
        .filter(|table| table.starts_with("kkt_fts_"))
    {
        assert!(
            table == &target || table.starts_with(&format!("{target}_")),
            "{table}"
        );
    }
    assert!(!sqlite_reads.contains(&sql::search_table("notes")));
    assert_eq!(target, "kkt_fts_notes_p45617374");
    assert_eq!(partition::name("notes", ""), "kkt_fts_notes_p");
}

#[tokio::test]
async fn unrelated_parent_update_does_not_read_referring_rows() {
    let place = MemoryPlace::new().unwrap();
    let plan = Plan {
        name: "matching",
        migrations: vec![Migration::Checked(CheckedMigration {
            steps: vec![
                Step::AddTable(Table::new(
                    "agents",
                    vec![
                        Column::key("id"),
                        Column::text("org"),
                        Column::text("last_seen"),
                    ],
                    vec!["id"],
                )),
                Step::AddTable(Table::new(
                    "messages",
                    vec![
                        Column::key("id"),
                        Column::int("agent_id").references("agents", "id"),
                        Column::text("org"),
                    ],
                    vec!["id"],
                )),
            ],
            checked: vec![CheckedStep::AddMatching {
                table: "messages",
                reference: "agent_id",
                columns: vec![("org", "org")],
            }],
            pairs: Vec::new(),
        })],
    };
    let db = place.open_plans(&[plan]).unwrap();
    BackendExt::write(&*db, |c| {
        c.insert(
            &Insert::new("agents")
                .value("org", "one")
                .value("last_seen", "old"),
        )?;
        c.insert(
            &Insert::new("messages")
                .value("agent_id", 1)
                .value("org", "one"),
        )?;
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();

    let read_messages = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = read_messages.clone();
    place
        .conn
        .lock()
        .unwrap()
        .authorizer(Some(move |ctx: AuthContext<'_>| {
            if let AuthAction::Read {
                table_name: "messages",
                ..
            } = ctx.action
            {
                observed.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            Authorization::Allow
        }))
        .unwrap();
    BackendExt::write(&*db, |c| {
        c.update(&kkt_db::Update::new("agents", kkt_db::Condition::True).set("last_seen", "new"))
    })
    .await
    .unwrap();
    assert!(!read_messages.load(std::sync::atomic::Ordering::Relaxed));
}

#[tokio::test]
async fn a_full_database_preserves_the_error_and_aborts_the_whole_write() {
    let place = MemoryPlace::new().unwrap();
    let mut plan = partition_plan();
    plan.migrations.insert(
        0,
        Migration::Ordinary(vec![Step::AddTable(Table::new(
            "control",
            vec![Column::key("id"), Column::text("value")],
            vec!["id"],
        ))]),
    );
    let db = place.open_plans(&[plan]).unwrap();
    BackendExt::write(&*db, |c| {
        c.insert(&Insert::new("control").value("value", "before"))?;
        c.insert(
            &Insert::new("notes")
                .value("partition", "existing")
                .value("body", "old bird"),
        )?;
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
    {
        let conn = place.conn.lock().unwrap();
        let pages = conn
            .pragma_query_value::<i64, _>(None, "page_count", |row| row.get(0))
            .unwrap();
        let limited: i64 = conn
            .query_row(&format!("PRAGMA max_page_count = {pages}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(limited, pages);
    }

    let full = DbError::Backend("database or disk is full".into());
    let seen = full.clone();
    let result = BackendExt::write(&*db, move |c| {
        c.update(&kkt_db::Update::new("control", kkt_db::Condition::True).set("value", "during"))?;
        assert_eq!(
            c.insert(
                &Insert::new("notes")
                    .value("partition", "existing")
                    .value("body", "green bird ".repeat(8_192))
            ),
            Err(seen.clone()),
        );
        // SQLite may have already ended the transaction. Handling the error
        // inside the work must not let a later operation run in autocommit.
        assert_eq!(
            c.update(
                &kkt_db::Update::new("control", kkt_db::Condition::True).set("value", "after!")
            ),
            Err(seen),
        );
        Ok::<_, DbError>(())
    })
    .await;
    assert_eq!(result, Err(full));

    BackendExt::read(&*db, |c| {
        let row = c.first(&Select::columns("control", &["value"]))?.unwrap();
        assert_eq!(row.get::<String>(0)?, "before");
        assert_eq!(c.select(&Select::columns("notes", &["id"]))?.len(), 1);
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
}
