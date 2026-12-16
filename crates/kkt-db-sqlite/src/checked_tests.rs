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
/// tables it has and gives its rows. It keeps write-ahead mode, in which an ordinary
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
    for (plan, table) in [(first, "notes"), (full, "new_notes")] {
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

        for named in ["notes", "new_notes"] {
            let has = place.snapshot_has_table(named).unwrap();
            assert_eq!(has, named == table, "{named}");
        }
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

fn search_notes(term: &str) -> Search {
    Search {
        select: Select::columns("notes", &["id"]),
        terms: vec![term.into()],
        excerpt: Excerpt {
            open: "[",
            close: "]",
            ellipsis: "...",
            words: 5,
        },
    }
}

/// New-row inserts (`insert` and `insert_unless_present`) index directly
/// from the supplied partition without probing `sqlite_schema`, re-reading
/// the inserted row, or deleting a non-existent FTS entry, while `save`
/// (replacing a row) and `update` still take the delete-then-insert path so
/// old words do not linger in the contentless FTS5 table.
#[tokio::test]
async fn new_row_inserts_use_the_fast_fts_path_while_save_and_update_clear_prior_entries() {
    let place = MemoryPlace::new().unwrap();
    let plan = Plan {
        name: "notes",
        migrations: vec![Migration::Checked(CheckedMigration {
            steps: vec![Step::AddTable(
                Table::new(
                    "notes",
                    vec![
                        Column::int("id"),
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
    };
    let db = place.open_plans(&[plan]).unwrap();
    let fts = partition::name("notes", "p1");

    // Seed partition p1 so its FTS5 table exists and its insert statement is cached.
    BackendExt::write(&*db, |c| {
        c.insert(
            &Insert::new("notes")
                .value("id", 1)
                .value("partition", "p1")
                .value("body", "alpha bird"),
        )?;
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();

    let reads = Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));
    let fts_deletes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    {
        let reads = reads.clone();
        let fts_deletes = fts_deletes.clone();
        let fts = fts.clone();
        place
            .conn
            .lock()
            .unwrap()
            .authorizer(Some(move |ctx: AuthContext<'_>| {
                match ctx.action {
                    AuthAction::Read {
                        table_name,
                        column_name,
                    } => {
                        reads
                            .lock()
                            .unwrap()
                            .push((table_name.to_string(), column_name.to_string()));
                    }
                    AuthAction::Delete { table_name } if table_name == fts => {
                        fts_deletes.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    _ => {}
                }
                Authorization::Allow
            }))
            .unwrap();
    }

    BackendExt::write(&*db, |c| {
        c.insert(
            &Insert::new("notes")
                .value("id", 2)
                .value("partition", "p1")
                .value("body", "bravo bird"),
        )?;
        assert!(
            c.insert_unless_present(
                &Insert::new("notes")
                    .value("id", 3)
                    .value("partition", "p1")
                    .value("body", "charlie bird")
            )?
        );
        // Ignored conflict leaves row 1's words untouched.
        assert!(
            !c.insert_unless_present(
                &Insert::new("notes")
                    .value("id", 1)
                    .value("partition", "p1")
                    .value("body", "ignored words")
            )?
        );
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();

    {
        let observed_reads = reads.lock().unwrap();
        assert!(
            !observed_reads.iter().any(|(t, c)| {
                t == "sqlite_master" || t == "sqlite_schema" || (t == "notes" && c == "partition")
            }),
            "unexpected schema or partition reads during new-row inserts: {observed_reads:?}"
        );
        assert_eq!(
            fts_deletes.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "new-row inserts must not run DELETE on the FTS5 table"
        );
    }

    // `save` (replacing row 1) and `update` (changing row 2) still delete the old FTS entry.
    BackendExt::write(&*db, |c| {
        c.save(
            &Insert::new("notes")
                .value("id", 1)
                .value("partition", "p1")
                .value("body", "delta bird"),
        )?;
        c.update(
            &kkt_db::Update::new("notes", kkt_db::Condition::Eq(kkt_db::col("id"), 2.into()))
                .set("body", "echo bird"),
        )?;
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();

    assert!(
        fts_deletes.load(std::sync::atomic::Ordering::Relaxed) >= 2,
        "save and update must clear prior FTS5 entries via DELETE"
    );
    place
        .conn
        .lock()
        .unwrap()
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();

    BackendExt::read(&*db, |c| {
        for stale in ["alpha", "bravo", "ignored"] {
            assert!(
                c.search_in(&search_notes(stale), &"p1".into())?.is_empty(),
                "stale word {stale} remained indexed"
            );
        }
        for (term, expected_id) in [("delta", 1_i64), ("echo", 2), ("charlie", 3)] {
            let hits = c.search_in(&search_notes(term), &"p1".into())?;
            assert_eq!(hits.len(), 1, "term {term}");
            assert_eq!(hits[0].row.get::<i64>(0)?, expected_id);
        }
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
}

/// When a brand-new partition's FTS5 table is lost to an outer transaction
/// rollback or an inner savepoint rollback after its insert statement was
/// cached, the next new-row insert recreates the table and indexes cleanly.
#[tokio::test]
async fn a_partitions_fts_table_lost_to_rollback_is_recreated_on_the_next_insert() {
    let place = MemoryPlace::new().unwrap();
    let db = place.open_plans(&[partition_plan()]).unwrap();

    // 1. Outer write rollback after creating `"outer-lost"` and caching its FTS insert.
    let aborted = BackendExt::write(&*db, |c| {
        c.insert(
            &Insert::new("notes")
                .value("partition", "outer-lost")
                .value("body", "vanished bird"),
        )?;
        Err::<(), _>(DbError::Backend("abort outer write".into()))
    })
    .await;
    assert_eq!(aborted, Err(DbError::Backend("abort outer write".into())));
    assert!(
        !partition::exists(
            &place.conn.lock().unwrap(),
            &partition::name("notes", "outer-lost")
        )
        .unwrap()
    );

    BackendExt::write(&*db, |c| {
        c.insert(
            &Insert::new("notes")
                .value("partition", "outer-lost")
                .value("body", "recovered outer"),
        )?;
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();

    // 2. Inner savepoint rollback inside one `write`, handled by the caller.
    let inner_fts = partition::name("notes", "inner-lost");
    let deny_once = Arc::new(std::sync::atomic::AtomicBool::new(true));
    {
        let deny_once = deny_once.clone();
        let inner_fts = inner_fts.clone();
        place
            .conn
            .lock()
            .unwrap()
            .authorizer(Some(move |ctx: AuthContext<'_>| {
                if matches!(ctx.action, AuthAction::Insert { table_name } if table_name == inner_fts)
                    && deny_once.swap(false, std::sync::atomic::Ordering::Relaxed)
                {
                    return Authorization::Deny;
                }
                Authorization::Allow
            }))
            .unwrap();
    }

    BackendExt::write(&*db, |c| {
        let first = c.insert(
            &Insert::new("notes")
                .value("partition", "inner-lost")
                .value("body", "rolled back inner"),
        );
        assert!(first.is_err(), "the denied FTS insert fails the savepoint");
        // Retrying in the same write transaction recreates `"inner-lost"`'s FTS5 table.
        c.insert(
            &Insert::new("notes")
                .value("partition", "inner-lost")
                .value("body", "recovered inner"),
        )?;
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
    place
        .conn
        .lock()
        .unwrap()
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();

    BackendExt::read(&*db, |c| {
        assert!(
            c.search_in(&search_notes("vanished"), &"outer-lost".into())?
                .is_empty()
        );
        assert_eq!(
            c.search_in(&search_notes("recovered"), &"outer-lost".into())?
                .len(),
            1
        );
        assert!(
            c.search_in(&search_notes("rolled"), &"inner-lost".into())?
                .is_empty()
        );
        assert_eq!(
            c.search_in(&search_notes("recovered"), &"inner-lost".into())?
                .len(),
            1
        );
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
}

/// A checked migration's `pair.copy` runs without per-row savepoints and
/// fails the migration if any SQL write in the copy failed (even when the
/// copy's own closure swallows the error), while ordinary writes keep their
/// per-operation savepoint.
#[tokio::test]
async fn a_copy_skips_savepoints_and_latches_any_write_failure_while_ordinary_writes_keep_theirs() {
    let base_table = |name: &'static str| {
        Table::new(
            name,
            vec![
                Column::int("id"),
                Column::text("partition"),
                Column::text("body"),
            ],
            vec!["id"],
        )
    };

    // 1. Swallowed SQL write failure in `pair.copy` (both partitioned and unpartitioned)
    //    poisons later writes and fails `migrate_plans`, leaving the old table intact.
    for partitioned in [true, false] {
        let place = MemoryPlace::new().unwrap();
        let initial = Set {
            name: "notes",
            migrations: vec![vec![Step::AddTable(base_table("old_notes"))]],
        };
        let db = place.open(std::slice::from_ref(&initial)).unwrap();
        BackendExt::write(&*db, |c| {
            c.insert(
                &Insert::new("old_notes")
                    .value("id", 1)
                    .value("partition", "p1")
                    .value("body", "first"),
            )?;
            Ok::<_, DbError>(())
        })
        .await
        .unwrap();

        let new_table = if partitioned {
            base_table("notes").constraint(Constraint::Fixed("partition"))
        } else {
            base_table("notes")
        };
        let checked = if partitioned {
            vec![CheckedStep::AddSearch {
                table: "notes",
                column: "body",
                partition: "partition",
            }]
        } else {
            Vec::new()
        };
        let failing_plan = Plan {
            name: "notes",
            migrations: vec![
                Migration::Ordinary(initial.migrations[0].clone()),
                Migration::Checked(CheckedMigration {
                    steps: vec![Step::AddTable(new_table)],
                    checked,
                    pairs: vec![Pair {
                        old: "old_notes",
                        new: "notes",
                        carry_key: false,
                        copy: |c| {
                            c.insert(
                                &Insert::new("notes")
                                    .value("id", 1)
                                    .value("partition", "p1")
                                    .value("body", "first"),
                            )?;
                            // Duplicate primary key fails in SQLite; the closure swallows it.
                            let dup = c.insert(
                                &Insert::new("notes")
                                    .value("id", 1)
                                    .value("partition", "p1")
                                    .value("body", "duplicate"),
                            );
                            let expected = DbError::Constraint {
                                table: "notes".into(),
                                column: Some("id".into()),
                                kind: kkt_db::ConstraintKind::PrimaryKey,
                            };
                            assert_eq!(dup, Err(expected.clone()));
                            // Any subsequent write sees the latched first error.
                            let after = c.insert(
                                &Insert::new("notes")
                                    .value("id", 2)
                                    .value("partition", "p1")
                                    .value("body", "second"),
                            );
                            assert_eq!(after, Err(expected));
                            // Even returning Ok(()) cannot hide the failed write.
                            Ok(())
                        },
                        check: |_| Ok(()),
                    }],
                }),
            ],
        };
        let result = Evolver { conn: &place.conn }.migrate_plans(&[failing_plan]);
        assert_eq!(
            result,
            Err(DbError::Constraint {
                table: "notes".into(),
                column: Some("id".into()),
                kind: kkt_db::ConstraintKind::PrimaryKey,
            }),
            "partitioned={partitioned}"
        );
        assert_eq!(Evolver { conn: &place.conn }.version("notes").unwrap(), 1);
    }

    // 2. A valid partitioned copy uses zero savepoints, and ordinary writes afterwards still use savepoints.
    let place = MemoryPlace::new().unwrap();
    let initial = Set {
        name: "notes",
        migrations: vec![vec![Step::AddTable(base_table("old_notes"))]],
    };
    let db = place.open(std::slice::from_ref(&initial)).unwrap();
    BackendExt::write(&*db, |c| {
        for id in [1_i64, 2] {
            c.insert(
                &Insert::new("old_notes")
                    .value("id", id)
                    .value("partition", "p1")
                    .value("body", format!("note {id}")),
            )?;
        }
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();

    let savepoints = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    {
        let savepoints = savepoints.clone();
        place
            .conn
            .lock()
            .unwrap()
            .authorizer(Some(move |ctx: AuthContext<'_>| {
                if matches!(ctx.action, AuthAction::Savepoint { .. }) {
                    savepoints.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                Authorization::Allow
            }))
            .unwrap();
    }

    let valid_plan = Plan {
        name: "notes",
        migrations: vec![
            Migration::Ordinary(initial.migrations[0].clone()),
            Migration::Checked(CheckedMigration {
                steps: vec![Step::AddTable(
                    base_table("notes").constraint(Constraint::Fixed("partition")),
                )],
                checked: vec![CheckedStep::AddSearch {
                    table: "notes",
                    column: "body",
                    partition: "partition",
                }],
                pairs: vec![Pair {
                    old: "old_notes",
                    new: "notes",
                    carry_key: false,
                    copy: |c| {
                        for row in
                            c.select(&Select::columns("old_notes", &["id", "partition", "body"]))?
                        {
                            c.insert(
                                &Insert::new("notes")
                                    .value("id", row.get::<i64>(0)?)
                                    .value("partition", row.get::<String>(1)?)
                                    .value("body", row.get::<String>(2)?),
                            )?;
                        }
                        Ok(())
                    },
                    check: |_| Ok(()),
                }],
            }),
        ],
    };
    let db = place.open_plans(&[valid_plan]).unwrap();
    assert_eq!(
        savepoints.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "pair.copy must not emit per-row savepoints"
    );

    // Ordinary `BackendExt::write` keeps its savepoint so a handled error rolls back cleanly.
    BackendExt::write(&*db, |c| {
        c.insert(
            &Insert::new("notes")
                .value("id", 3)
                .value("partition", "p1")
                .value("body", "kept before"),
        )?;
        assert!(
            c.insert(
                &Insert::new("notes")
                    .value("id", 3)
                    .value("partition", "p1")
                    .value("body", "duplicate")
            )
            .is_err()
        );
        c.insert(
            &Insert::new("notes")
                .value("id", 4)
                .value("partition", "p1")
                .value("body", "kept after"),
        )?;
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
    assert!(
        savepoints.load(std::sync::atomic::Ordering::Relaxed) > 0,
        "ordinary partitioned writes must still use savepoints"
    );
    BackendExt::read(&*db, |c| {
        assert_eq!(c.select(&Select::columns("notes", &["id"]))?.len(), 4);
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
}

/// Every kind of write in a checked migration's `pair.copy` — `insert`,
/// `insert_unless_present`, `save` on an ordinary table, `save` on a
/// partitioned table, `update` and `delete` — latches a real failure (both
/// constraint clashes and FTS5 index failures) so swallowing the error in
/// `pair.copy` still aborts `migrate_plans` and leaves the old table intact.
#[tokio::test]
async fn every_kind_of_swallowed_write_failure_in_a_copy_aborts_the_migration() {
    #[derive(Clone, Copy, Debug)]
    enum Kind {
        InsertClash,
        InsertFtsDenied,
        InsertUnlessPresentClash,
        InsertUnlessPresentFtsDenied,
        SaveOrdinaryClash,
        SaveOrdinaryFtsDenied,
        SavePartitionedClash,
        SavePartitionedFtsDenied,
        UpdateMultiRowClash,
        UpdatePartitionedFtsDenied,
        DeleteRefused,
        DeletePartitionedFtsDenied,
    }

    async fn run_swallowed(kind: Kind, copy: fn(&kkt_db::Connection) -> Result<(), DbError>) {
        let place = MemoryPlace::new().unwrap();
        let old_table = Table::new(
            "old_notes",
            vec![
                Column::int("id"),
                Column::text("code"),
                Column::text("partition"),
                Column::text("body"),
            ],
            vec!["id"],
        );
        let initial = Set {
            name: "notes",
            migrations: vec![vec![Step::AddTable(old_table)]],
        };
        let db = place.open(std::slice::from_ref(&initial)).unwrap();
        BackendExt::write(&*db, |c| {
            c.insert(
                &Insert::new("old_notes")
                    .value("id", 1)
                    .value("code", "c1")
                    .value("partition", "p1")
                    .value("body", "kept old row"),
            )?;
            Ok::<_, DbError>(())
        })
        .await
        .unwrap();

        let partitioned = matches!(
            kind,
            Kind::InsertFtsDenied
                | Kind::InsertUnlessPresentFtsDenied
                | Kind::SavePartitionedClash
                | Kind::SavePartitionedFtsDenied
                | Kind::UpdatePartitionedFtsDenied
                | Kind::DeletePartitionedFtsDenied
        );
        let ordinary_search = matches!(kind, Kind::SaveOrdinaryFtsDenied);

        let mut new_table = Table::new(
            "notes",
            vec![
                Column::int("id"),
                Column::text("code").unique(),
                Column::text("partition"),
                Column::text("body"),
            ],
            vec!["id"],
        )
        .constraint(Constraint::Fixed("partition"));
        if matches!(kind, Kind::DeleteRefused) {
            new_table = new_table.constraint(Constraint::NoDelete);
        }
        let mut steps = vec![Step::AddTable(new_table)];
        if ordinary_search {
            steps.push(Step::AddSearch {
                table: "notes",
                column: "body",
            });
        }
        let checked = if partitioned {
            vec![CheckedStep::AddSearch {
                table: "notes",
                column: "body",
                partition: "partition",
            }]
        } else {
            Vec::new()
        };

        let fts_p1 = partition::name("notes", "p1");
        let fts_ordinary = sql::search_table("notes");
        {
            let conn = place.conn.lock().unwrap();
            let inserts_seen = std::sync::atomic::AtomicUsize::new(0);
            conn.authorizer(Some(move |ctx: AuthContext<'_>| {
                match (kind, ctx.action) {
                    (
                        Kind::InsertFtsDenied | Kind::InsertUnlessPresentFtsDenied,
                        AuthAction::Insert { table_name },
                    ) if table_name == fts_p1 => Authorization::Deny,
                    (Kind::SaveOrdinaryFtsDenied, AuthAction::Insert { table_name })
                        if table_name == fts_ordinary =>
                    {
                        Authorization::Deny
                    }
                    (Kind::SavePartitionedFtsDenied, AuthAction::Insert { table_name })
                        if table_name == fts_p1 =>
                    {
                        Authorization::Deny
                    }
                    (Kind::UpdatePartitionedFtsDenied, AuthAction::Delete { table_name })
                        if table_name == fts_p1 =>
                    {
                        // Let the initial seed insert succeed, then deny the update's FTS delete.
                        let _ = &inserts_seen;
                        Authorization::Deny
                    }
                    (Kind::DeletePartitionedFtsDenied, AuthAction::Delete { table_name })
                        if table_name == fts_p1 =>
                    {
                        Authorization::Deny
                    }
                    _ => Authorization::Allow,
                }
            }))
            .unwrap();
        }

        let plan = Plan {
            name: "notes",
            migrations: vec![
                Migration::Ordinary(initial.migrations[0].clone()),
                Migration::Checked(CheckedMigration {
                    steps,
                    checked,
                    pairs: vec![Pair {
                        old: "old_notes",
                        new: "notes",
                        carry_key: false,
                        copy,
                        check: |_| Ok(()),
                    }],
                }),
            ],
        };

        let result = Evolver { conn: &place.conn }.migrate_plans(&[plan]);
        place
            .conn
            .lock()
            .unwrap()
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
            .unwrap();
        assert!(
            result.is_err(),
            "swallowed {kind:?} in pair.copy should have aborted migrate_plans"
        );
        assert_eq!(
            Evolver { conn: &place.conn }.version("notes").unwrap(),
            1,
            "{kind:?}"
        );
        let kept = BackendExt::read(&*db, |c| {
            c.select(&Select::columns("old_notes", &["id", "body"]))
        })
        .await
        .unwrap();
        assert_eq!(kept.len(), 1, "{kind:?}");
        assert_eq!(
            kept[0].get::<String>(1).unwrap(),
            "kept old row",
            "{kind:?}"
        );
    }

    fn row(id: i64, code: &str, body: &str) -> Insert {
        Insert::new("notes")
            .value("id", id)
            .value("code", code)
            .value("partition", "p1")
            .value("body", body)
    }

    fn check_latched(c: &kkt_db::Connection, err: DbError) -> Result<(), DbError> {
        let later = c.insert(&row(99, "c99", "after failure"));
        assert_eq!(later, Err(err));
        Ok(())
    }

    run_swallowed(Kind::InsertClash, |c| {
        c.insert(&row(1, "c1", "first"))?;
        let err = c.insert(&row(1, "c2", "dup pk")).unwrap_err();
        check_latched(c, err)
    })
    .await;
    run_swallowed(Kind::InsertFtsDenied, |c| {
        let err = c.insert(&row(1, "c1", "denied fts")).unwrap_err();
        check_latched(c, err)
    })
    .await;
    run_swallowed(Kind::InsertUnlessPresentClash, |c| {
        c.insert(&row(1, "c1", "first"))?;
        // Distinct PK (2), but clashes on unique `code` ("c1").
        let err = c
            .insert_unless_present(&row(2, "c1", "dup unique"))
            .unwrap_err();
        check_latched(c, err)
    })
    .await;
    run_swallowed(Kind::InsertUnlessPresentFtsDenied, |c| {
        let err = c
            .insert_unless_present(&row(1, "c1", "denied fts"))
            .unwrap_err();
        check_latched(c, err)
    })
    .await;
    run_swallowed(Kind::SaveOrdinaryClash, |c| {
        c.insert(&row(1, "c1", "first"))?;
        // Distinct PK (2), but `ON CONFLICT (id) DO UPDATE` does not mask unique `code` clash.
        let err = c.save(&row(2, "c1", "dup unique")).unwrap_err();
        check_latched(c, err)
    })
    .await;
    run_swallowed(Kind::SaveOrdinaryFtsDenied, |c| {
        let err = c.save(&row(1, "c1", "denied fts")).unwrap_err();
        check_latched(c, err)
    })
    .await;
    run_swallowed(Kind::SavePartitionedClash, |c| {
        c.insert(&row(1, "c1", "first"))?;
        let err = c.save(&row(2, "c1", "dup unique")).unwrap_err();
        check_latched(c, err)
    })
    .await;
    run_swallowed(Kind::SavePartitionedFtsDenied, |c| {
        let err = c.save(&row(1, "c1", "denied fts")).unwrap_err();
        check_latched(c, err)
    })
    .await;
    run_swallowed(Kind::UpdateMultiRowClash, |c| {
        c.insert(&row(1, "c1", "first"))?;
        c.insert(&row(2, "c2", "second"))?;
        let err = c
            .update(&kkt_db::Update::new("notes", kkt_db::Condition::True).set("code", "same"))
            .unwrap_err();
        check_latched(c, err)
    })
    .await;
    run_swallowed(Kind::UpdatePartitionedFtsDenied, |c| {
        c.insert(&row(1, "c1", "first"))?;
        let err = c
            .update(
                &kkt_db::Update::new("notes", kkt_db::Condition::Eq(kkt_db::col("id"), 1.into()))
                    .set("body", "updated words"),
            )
            .unwrap_err();
        check_latched(c, err)
    })
    .await;
    run_swallowed(Kind::DeleteRefused, |c| {
        c.insert(&row(1, "c1", "first"))?;
        let err = c
            .delete(&kkt_db::Delete::new("notes", kkt_db::Condition::True))
            .unwrap_err();
        check_latched(c, err)
    })
    .await;
    run_swallowed(Kind::DeletePartitionedFtsDenied, |c| {
        c.insert(&row(1, "c1", "first"))?;
        let err = c
            .delete(&kkt_db::Delete::new(
                "notes",
                kkt_db::Condition::Eq(kkt_db::col("id"), 1.into()),
            ))
            .unwrap_err();
        check_latched(c, err)
    })
    .await;
}

/// On a file-backed SQLite database as well, attempting to update the row ID
/// of a partitioned table is refused before any SQL write or savepoint runs.
#[tokio::test]
async fn updating_a_partitioned_tables_row_id_executes_no_sqlite_writes() {
    let scratch = kkt_scratch::Dir::new("sqlite-partition-rowid-update");
    let path = scratch.join("notes.db");
    let plan = Plan {
        name: "notes",
        migrations: vec![Migration::Checked(CheckedMigration {
            steps: vec![Step::AddTable(
                Table::new(
                    "notes",
                    vec![
                        Column::int("id"),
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
    };

    let mem = MemoryPlace::new().unwrap();
    let mem_db = mem.open_plans(std::slice::from_ref(&plan)).unwrap();
    BackendExt::write(&*mem_db, |c| {
        c.insert(
            &Insert::new("notes")
                .value("id", 1)
                .value("partition", "p1")
                .value("body", "alpha bird"),
        )
    })
    .await
    .unwrap();

    let writes_attempted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    {
        let writes_attempted = writes_attempted.clone();
        mem.conn
            .lock()
            .unwrap()
            .authorizer(Some(move |ctx: AuthContext<'_>| {
                if matches!(
                    ctx.action,
                    AuthAction::Insert { .. }
                        | AuthAction::Update { .. }
                        | AuthAction::Delete { .. }
                        | AuthAction::Savepoint { .. }
                ) {
                    writes_attempted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                Authorization::Allow
            }))
            .unwrap();
    }

    BackendExt::write(&*mem_db, |c| {
        let refused = c.update(
            &kkt_db::Update::new("notes", kkt_db::Condition::Eq(kkt_db::col("id"), 1.into()))
                .set("body", "mutated")
                .set("id", 2),
        );
        assert_eq!(
            refused,
            Err(DbError::Schema(
                "notes.id is the row ID of a partitioned table and cannot be updated".into()
            ))
        );
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
    assert_eq!(
        writes_attempted.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "refusal must happen before SQLite executes any write or savepoint"
    );

    let file_place = SqlitePlace::new(&path, Options::DEFAULT);
    let file_db = file_place.create_plans(&[plan]).unwrap();
    BackendExt::write(&*file_db, |c| {
        c.insert(
            &Insert::new("notes")
                .value("id", 1)
                .value("partition", "p1")
                .value("body", "alpha bird"),
        )?;
        let refused = c.update(
            &kkt_db::Update::new("notes", kkt_db::Condition::Eq(kkt_db::col("id"), 1.into()))
                .set("body", "mutated")
                .set("id", 2),
        );
        assert_eq!(
            refused,
            Err(DbError::Schema(
                "notes.id is the row ID of a partitioned table and cannot be updated".into()
            ))
        );
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
}

/// Streaming `partition::verify` compares rowids in step across interleaved
/// partitions without loading them into memory, accepting an empty FTS5
/// table and refusing every missing, extra or misplaced entry with the same
/// error as before.
#[tokio::test]
async fn streaming_partition_verify_refuses_every_disagreement() {
    let place = MemoryPlace::new().unwrap();
    let db = place.open_plans(&[partition_plan()]).unwrap();
    BackendExt::write(&*db, |c| {
        for (partition, body) in [
            ("p1", "one"),
            ("p2", "two"),
            ("p3", "three"),
            ("p1", "four"),
            ("p2", "five"),
            ("p3", "six"),
            ("p1", "seven"),
            ("empty", "temporary"),
        ] {
            c.insert(
                &Insert::new("notes")
                    .value("partition", partition)
                    .value("body", body),
            )?;
        }
        c.delete(&kkt_db::Delete::new(
            "notes",
            kkt_db::Condition::Eq(kkt_db::col("partition"), "empty".into()),
        ))?;
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();

    let expected_err = Err(DbError::Backend(
        "the partitioned index of notes disagrees with its rows".into(),
    ));
    let conn = place.conn.lock().unwrap();
    let p1 = partition::name("notes", "p1");
    let p2 = partition::name("notes", "p2");
    let empty = partition::name("notes", "empty");

    // Clean state (with `empty`'s FTS5 table still present and empty) passes.
    assert_eq!(partition::verify(&conn, "notes", "partition"), Ok(()));

    // Missing middle rowid in p1 (rowid 4).
    partition::remove(&conn, &p1, 4).unwrap();
    assert_eq!(partition::verify(&conn, "notes", "partition"), expected_err);
    partition::insert_new(&conn, &p1, 4, None).unwrap();
    assert_eq!(partition::verify(&conn, "notes", "partition"), Ok(()));

    // Missing trailing rowid in p1 (rowid 7).
    partition::remove(&conn, &p1, 7).unwrap();
    assert_eq!(partition::verify(&conn, "notes", "partition"), expected_err);
    partition::insert_new(&conn, &p1, 7, None).unwrap();

    // Extra leading, middle and trailing rowids.
    for extra in [0_i64, 3, 99] {
        partition::insert_new(&conn, &p1, extra, None).unwrap();
        assert_eq!(partition::verify(&conn, "notes", "partition"), expected_err);
        partition::remove(&conn, &p1, extra).unwrap();
    }

    // Non-empty FTS5 table for a partition with zero rows in `notes`.
    partition::insert_new(&conn, &empty, 8, None).unwrap();
    assert_eq!(partition::verify(&conn, "notes", "partition"), expected_err);
    partition::remove(&conn, &empty, 8).unwrap();

    // Rowid moved to the wrong partition's FTS5 table (rowid 5 from p2 into p1).
    partition::remove(&conn, &p2, 5).unwrap();
    partition::insert_new(&conn, &p1, 5, None).unwrap();
    assert_eq!(partition::verify(&conn, "notes", "partition"), expected_err);
    partition::remove(&conn, &p1, 5).unwrap();
    partition::insert_new(&conn, &p2, 5, None).unwrap();

    // Missing FTS5 table altogether for a partition that has rows (`p2`).
    conn.execute(&format!("DROP TABLE {}", sql::q(&p2)), [])
        .unwrap();
    assert_eq!(partition::verify(&conn, "notes", "partition"), expected_err);
}

/// Starting or calling `migrate_plans` when no migration or legacy adoption
/// is pending does not read any application table (`check_references` is
/// skipped), while a pending migration or adoption still runs the reference
/// check.
#[tokio::test]
async fn migrate_plans_reads_no_tables_when_nothing_is_pending_and_checks_references_when_upgrading()
 {
    let parents_and_children = || {
        vec![
            Step::AddTable(Table::new(
                "parents",
                vec![Column::key("id"), Column::text("name")],
                vec!["id"],
            )),
            Step::AddTable(Table::new(
                "children",
                vec![
                    Column::key("id"),
                    Column::int("parent_id").references("parents", "id"),
                ],
                vec!["id"],
            )),
        ]
    };

    let plan_v1 = Plan {
        name: "family",
        migrations: vec![Migration::Ordinary(parents_and_children())],
    };
    let place = MemoryPlace::new().unwrap();
    let db = place.open_plans(std::slice::from_ref(&plan_v1)).unwrap();
    BackendExt::write(&*db, |c| {
        c.insert(&Insert::new("parents").value("name", "alice"))?;
        c.insert(&Insert::new("children").value("parent_id", 1))?;
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();

    let table_reads = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    {
        let table_reads = table_reads.clone();
        place
            .conn
            .lock()
            .unwrap()
            .authorizer(Some(move |ctx: AuthContext<'_>| {
                if let AuthAction::Read { table_name, .. } = ctx.action
                    && matches!(table_name, "parents" | "children")
                {
                    table_reads.lock().unwrap().push(table_name.to_string());
                }
                Authorization::Allow
            }))
            .unwrap();
    }

    // Nothing pending: zero reads of `parents` or `children`.
    assert_eq!(
        Evolver { conn: &place.conn }
            .migrate_plans(std::slice::from_ref(&plan_v1))
            .unwrap(),
        Vec::new()
    );
    assert!(
        table_reads.lock().unwrap().is_empty(),
        "migrate_plans read application tables with nothing pending: {:?}",
        *table_reads.lock().unwrap()
    );
    place
        .conn
        .lock()
        .unwrap()
        .authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
        .unwrap();

    // Plant a broken foreign key behind SQLite's back.
    {
        let conn = place.conn.lock().unwrap();
        conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
        conn.execute("INSERT INTO children (parent_id) VALUES (999)", [])
            .unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
    }

    // With nothing pending, `migrate_plans` still skips `check_references`.
    assert_eq!(
        Evolver { conn: &place.conn }
            .migrate_plans(std::slice::from_ref(&plan_v1))
            .unwrap(),
        Vec::new()
    );

    // As soon as a migration is pending, `check_references` runs and refuses.
    let plan_v2 = Plan {
        name: "family",
        migrations: vec![
            Migration::Ordinary(parents_and_children()),
            Migration::Ordinary(vec![Step::AddColumn {
                table: "parents",
                column: Column::text("note").nullable(),
            }]),
        ],
    };
    assert_eq!(
        Evolver { conn: &place.conn }.migrate_plans(&[plan_v2]),
        Err(DbError::Constraint {
            table: "children".into(),
            column: None,
            kind: kkt_db::ConstraintKind::Reference,
        })
    );

    // A pending legacy adoption (even with no migrations past the adopted version)
    // also runs `check_references`.
    let scratch = kkt_scratch::Dir::new("sqlite-adopt-fk-check");
    let path = scratch.join("legacy.db");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             CREATE TABLE parents (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL);
             CREATE TABLE children (id INTEGER PRIMARY KEY AUTOINCREMENT, parent_id INTEGER NOT NULL REFERENCES parents(id));
             INSERT INTO children (parent_id) VALUES (999);
             PRAGMA user_version = 42;",
        )
        .unwrap();
    }
    let adopting = SqlitePlace::new(&path, Options::DEFAULT).adopting(Legacy {
        set: "family",
        adopted: vec![(42, 1)],
        dropped: Vec::new(),
        too_old: "unsupported".into(),
    });
    let refused = adopting.migrate_plans(&[plan_v1]);
    assert!(
        matches!(refused, Err(DbError::Backend(ref m)) if m.contains("refers to a row of parents")),
        "expected adoption reference failure, got {refused:?}"
    );
}
