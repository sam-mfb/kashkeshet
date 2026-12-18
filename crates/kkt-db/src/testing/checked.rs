//! Conformance for backends that opt in to checked migrations.

use super::{IndexCorruption, Place};
use crate::search::{Excerpt, Search};
use crate::{
    Backend, BackendExt, CheckedMigration, CheckedStep, Column, Condition, Connection,
    ConstraintKind, Count, DbError, Delete, Evolve, EvolveChecked, Insert, Migration, Pair, Plan,
    ReadOnly, Schema, Select, Set, Sort, Step, Table, Update, Upgrade, Value, col,
};
use std::sync::Arc;

/// A migration place that supports checked plans as well as ordinary sets.
pub trait CheckedPlace: Place + EvolveChecked {
    fn open_plans(&self, plans: &[Plan]) -> Result<Arc<dyn Backend>, DbError>;

    /// Fails the next drop of this table, after any earlier drops in the
    /// same transaction. Returns the error the migration will report.
    fn fail_next_drop(&self, table: &'static str) -> DbError;

    /// Damages the next new partitioned index on this table immediately
    /// before the backend verifies it.
    fn corrupt_next_index(&self, table: &'static str, corruption: IndexCorruption);
}

/// Runs each checked-migration case on a fresh database.
pub async fn conformance_checked(make: impl Fn() -> Box<dyn CheckedPlace>) {
    replacement(make()).await;
    for initial in [0, 3] {
        empty_replacement(make(), initial).await;
    }
    checked_constraints(make()).await;
    matching_changes(make()).await;
    constraint_copy_failure(make(), ConstraintKind::Unique).await;
    constraint_copy_failure(make(), ConstraintKind::Reference).await;
    check_failure(make()).await;
    drop_failure(make()).await;
    with_an_existing_second_plan(make());
    for case in [
        Refusal::OutOfRange,
        Refusal::Duplicate,
        Refusal::OtherTable,
        Refusal::WithoutCarry,
        Refusal::CounterTooHigh,
    ] {
        refused_copy(make(), case).await;
    }
    refused_declarations(make());
}

fn tables(parent: &'static str, child: &'static str) -> Vec<Step> {
    vec![
        Step::AddTable(Table::new(
            parent,
            vec![Column::key("id"), Column::text("label")],
            vec!["id"],
        )),
        Step::AddTable(Table::new(
            child,
            vec![
                Column::key("id"),
                Column::int("parent").references(parent, "id"),
                Column::text("label"),
                Column::text("name"),
            ],
            vec!["id"],
        )),
    ]
}

fn old() -> Set {
    Set {
        name: "example",
        migrations: vec![{
            let mut steps = tables("parent", "child");
            steps.push(Step::AddSearch {
                table: "child",
                column: "label",
            });
            steps
        }],
    }
}

fn migration() -> CheckedMigration {
    CheckedMigration {
        steps: tables("new_parent", "new_child"),
        checked: vec![
            CheckedStep::AddUnique {
                table: "new_child",
                columns: vec!["parent", "name"],
            },
            CheckedStep::AddMatching {
                table: "new_child",
                reference: "parent",
                columns: vec![("label", "label")],
            },
        ],
        pairs: vec![
            Pair {
                old: "parent",
                new: "new_parent",
                copy: copy_parent,
                check: check_parent,
                carry_key: true,
            },
            Pair {
                old: "child",
                new: "new_child",
                copy: copy_child,
                check: check_child,
                carry_key: false,
            },
        ],
    }
}

fn plans(migration: CheckedMigration) -> [Plan; 1] {
    [Plan {
        name: "example",
        migrations: vec![
            Migration::Ordinary(old().migrations.remove(0)),
            Migration::Checked(migration),
        ],
    }]
}

fn count(table: &'static str) -> Count {
    Count {
        table,
        filter: Condition::True,
    }
}

fn first_id(table: &'static str, id: i64) -> Select {
    Select::columns(table, &["id", "label"]).filter(Condition::Eq(col("id"), id.into()))
}

fn schema_error<T>(result: Result<T, DbError>) {
    assert!(matches!(result, Err(DbError::Schema(_))));
}

fn copy_parent(connection: &Connection) -> Result<(), DbError> {
    let last_key = connection.last_key()?;
    schema_error(ReadOnly::new(connection).last_key());
    for row in connection
        .select(&Select::columns("parent", &["id", "label"]).order(Sort::asc(col("id"))))?
    {
        let id: i64 = row.get(0)?;
        let label: String = row.get(1)?;
        assert!(id <= last_key);
        let insert = Insert::new("new_parent")
            .value("id", id)
            .value("label", label);
        schema_error(connection.save(&insert));
        schema_error(connection.insert_unless_present(&insert));
        schema_error(connection.update(&Update::new("new_parent", Condition::True).set("id", id)));
        assert_eq!(connection.insert(&insert)?, Some(id));
    }
    Ok(())
}

fn copy_child(connection: &Connection) -> Result<(), DbError> {
    schema_error(connection.last_key());
    for row in connection.select(&Select::columns("child", &["parent", "label", "name"]))? {
        let parent: i64 = row.get(0)?;
        let label: String = row.get(1)?;
        let name: String = row.get(2)?;
        connection.insert(
            &Insert::new("new_child")
                .value("parent", parent)
                .value("label", label)
                .value("name", name),
        )?;
    }
    Ok(())
}

fn check_parent(read: &ReadOnly) -> Result<(), DbError> {
    assert_eq!(read.last_key()?, 4);
    assert_eq!(read.count(&count("parent"))?, 2);
    assert_eq!(read.count(&count("new_parent"))?, 2);
    assert_eq!(
        read.first(&first_id("parent", 3))?,
        read.first(&first_id("new_parent", 3))?
    );
    // The child copy runs before the first check, even though its pair is
    // listed after the parent. Both originals are still visible.
    assert_eq!(read.count(&count("child"))?, 1);
    assert_eq!(read.count(&count("new_child"))?, 1);
    Ok(())
}

fn check_child(read: &ReadOnly) -> Result<(), DbError> {
    schema_error(read.last_key());
    assert_eq!(
        read.count(&count("child"))?,
        read.count(&count("new_child"))?
    );
    Ok(())
}

async fn insert_then_delete(db: &dyn Backend, total: i64, keep: &'static [i64]) {
    BackendExt::write(db, move |c| {
        schema_error(c.last_key());
        schema_error(ReadOnly::new(c).last_key());
        schema_error(c.insert(&Insert::new("parent").value("id", 1).value("label", "green")));
        for id in 1..=total {
            assert_eq!(
                c.insert(&Insert::new("parent").value("label", "green"))?,
                Some(id)
            );
            if !keep.contains(&id) {
                c.delete(&Delete::new("parent", Condition::Eq(col("id"), id.into())))?;
            }
        }
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
}

async fn replacement(place: Box<dyn CheckedPlace>) {
    let set = old();
    let before = place.open(std::slice::from_ref(&set)).unwrap();
    insert_then_delete(&*before, 4, &[1, 3]).await;
    BackendExt::write(&*before, |c| {
        c.insert(
            &Insert::new("child")
                .value("parent", 3)
                .value("label", "green")
                .value("name", "one"),
        )
    })
    .await
    .unwrap();

    let migration = migration();
    let staged = migration
        .prepare(&Schema::latest(std::slice::from_ref(&set)).unwrap())
        .unwrap();
    assert_eq!(staged.drops(), ["child", "parent"]);
    let plans = plans(migration);
    let pending = vec![Upgrade {
        set: "example",
        from: 1,
        to: 2,
    }];
    assert_eq!(place.pending_plans(&plans).unwrap(), pending);
    let schema = Schema::latest_plans(&plans).unwrap();
    assert!(schema.table("parent").is_none());
    assert!(schema.table("child").is_none());
    assert!(schema.table("new_parent").is_some());
    assert!(schema.table("new_child").is_some());
    assert_eq!(place.migrate_plans(&plans).unwrap(), pending);
    assert!(place.pending_plans(&plans).unwrap().is_empty());
    assert!(matches!(
        Evolve::pending(&*place, &[set]),
        Err(DbError::Newer {
            found: 2,
            known: 1,
            ..
        })
    ));

    let db = place.open_plans(&plans).unwrap();
    BackendExt::write(&*db, |c| {
        schema_error(c.count(&count("parent")));
        schema_error(c.count(&count("child")));
        schema_error(c.last_key());
        assert_eq!(
            c.insert(&Insert::new("new_parent").value("label", "blue"))?,
            Some(5)
        );
        let child = |name, label| {
            Insert::new("new_child")
                .value("parent", 3)
                .value("name", name)
                .value("label", label)
        };
        assert!(matches!(
            c.insert(&child("one", "green")),
            Err(DbError::Constraint {
                kind: ConstraintKind::Unique,
                ..
            })
        ));
        assert!(matches!(
            c.insert(&child("two", "blue")),
            Err(DbError::Constraint {
                kind: ConstraintKind::Reference,
                ..
            })
        ));
        assert!(matches!(
            c.update(&Update::new("new_child", Condition::True).set("label", "blue")),
            Err(DbError::Constraint {
                kind: ConstraintKind::Reference,
                ..
            })
        ));
        assert!(matches!(
            c.update(
                &Update::new("new_parent", Condition::Eq(col("id"), 3.into())).set("label", "blue")
            ),
            Err(DbError::Constraint {
                kind: ConstraintKind::Reference,
                ..
            })
        ));
        assert_eq!(c.insert(&child("two", "green"))?, Some(2));
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
}

async fn empty_replacement(place: Box<dyn CheckedPlace>, total: i64) {
    let db = place.open(&[old()]).unwrap();
    insert_then_delete(&*db, total, &[]).await;
    let mut migration = migration();
    migration.pairs[0].copy = if total == 0 {
        |c| {
            assert_eq!(c.last_key()?, 0);
            copy_parent(c)
        }
    } else {
        |c| {
            assert_eq!(c.last_key()?, 3);
            copy_parent(c)
        }
    };
    migration.pairs[0].check = if total == 0 {
        |read| {
            assert_eq!(read.last_key()?, 0);
            Ok(())
        }
    } else {
        |read| {
            assert_eq!(read.last_key()?, 3);
            Ok(())
        }
    };
    let db = place.open_plans(&plans(migration)).unwrap();
    let next = BackendExt::write(&*db, |c| {
        c.insert(&Insert::new("new_parent").value("label", "blue"))
    })
    .await
    .unwrap();
    assert_eq!(next, Some(total + 1));
}

fn constraint_steps() -> Vec<Step> {
    vec![
        Step::AddTable(Table::new(
            "owners",
            vec![Column::int("id"), Column::text("label").nullable()],
            vec!["id"],
        )),
        Step::AddTable(entries("entries")),
    ]
}

fn entries(name: &'static str) -> Table {
    Table::new(
        name,
        vec![
            Column::int("id"),
            Column::int("owner")
                .nullable()
                .references("owners", "id")
                .except(-1),
            Column::text("label").nullable(),
            Column::text("bucket").nullable(),
            Column::text("name").nullable(),
        ],
        vec!["id"],
    )
}

fn constraint_plan() -> Plan {
    Plan {
        name: "entries",
        migrations: vec![
            Migration::Ordinary(constraint_steps()),
            Migration::Checked(CheckedMigration {
                steps: vec![Step::AddTable(entries("new_entries"))],
                checked: vec![
                    CheckedStep::AddUnique {
                        table: "new_entries",
                        columns: vec!["bucket", "name"],
                    },
                    CheckedStep::AddMatching {
                        table: "new_entries",
                        reference: "owner",
                        columns: vec![("label", "label")],
                    },
                ],
                pairs: vec![Pair {
                    old: "entries",
                    new: "new_entries",
                    copy: |c| {
                        for row in c.select(
                            &Select::columns(
                                "entries",
                                &["id", "owner", "label", "bucket", "name"],
                            )
                            .order(Sort::asc(col("id"))),
                        )? {
                            c.insert(&entry(
                                "new_entries",
                                row.get(0)?,
                                row.get(1)?,
                                row.get::<Option<String>>(2)?.as_deref(),
                                row.get::<Option<String>>(3)?.as_deref(),
                                row.get::<Option<String>>(4)?.as_deref(),
                            ))?;
                        }
                        Ok(())
                    },
                    check: |c| {
                        assert_eq!(c.count(&count("entries"))?, c.count(&count("new_entries"))?);
                        Ok(())
                    },
                    carry_key: false,
                }],
            }),
        ],
    }
}

fn entry(
    table: &'static str,
    id: i64,
    owner: Option<i64>,
    label: Option<&str>,
    bucket: Option<&str>,
    name: Option<&str>,
) -> Insert {
    Insert::new(table)
        .value("id", id)
        .value("owner", owner)
        .value("label", label)
        .value("bucket", bucket)
        .value("name", name)
}

fn open_constraint_db(place: &dyn CheckedPlace) -> Arc<dyn Backend> {
    place
        .open(&[Set {
            name: "entries",
            migrations: vec![constraint_steps()],
        }])
        .unwrap()
}

fn expected_constraint(kind: ConstraintKind) -> DbError {
    DbError::Constraint {
        table: "new_entries".into(),
        column: (kind == ConstraintKind::Reference).then(|| "owner".into()),
        kind,
    }
}

async fn checked_constraints(place: Box<dyn CheckedPlace>) {
    let db = open_constraint_db(&*place);
    BackendExt::write(&*db, |c| {
        c.insert(&Insert::new("owners").value("id", 1))?;
        c.insert(&Insert::new("owners").value("id", 2).value("label", "blue"))?;
        for row in [
            entry("entries", 1, Some(1), None, None, Some("same")),
            entry("entries", 2, Some(2), Some("blue"), None, Some("same")),
            entry("entries", 3, None, Some("skipped"), Some("same"), None),
            entry("entries", 4, Some(-1), Some("exempt"), Some("same"), None),
            entry("entries", 5, Some(1), None, Some("one"), Some("two")),
        ] {
            c.insert(&row)?;
        }
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
    let db = place.open_plans(&[constraint_plan()]).unwrap();
    BackendExt::write(&*db, |c| {
        assert_eq!(c.count(&count("new_entries"))?, 5);
        let insert =
            |owner, label, bucket, name| entry("new_entries", 6, owner, label, bucket, name);
        assert_eq!(
            c.insert(&insert(None, None, Some("one"), Some("two"))),
            Err(expected_constraint(ConstraintKind::Unique)),
        );
        for row in [
            insert(Some(1), Some("blue"), None, None),
            insert(Some(2), None, None, None),
        ] {
            assert_eq!(
                c.insert(&row),
                Err(expected_constraint(ConstraintKind::Reference))
            );
        }
        assert_eq!(c.count(&count("new_entries"))?, 5);
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
}

/// What [`matching_changes`] has in its two tables.
async fn matched_rows(db: &dyn Backend) -> Vec<(i64, Option<i64>, String)> {
    BackendExt::read(db, |c| {
        let mut all = Vec::new();
        for table in ["tree", "leaves"] {
            let rows = c.select(
                &Select::columns(table, &["id", "owner", "label"]).order(Sort::asc(col("id"))),
            )?;
            for row in rows {
                all.push((row.get(0)?, row.get(1)?, row.get(2)?));
            }
        }
        Ok::<_, DbError>(all)
    })
    .await
    .unwrap()
}

/// Every way a change can leave a row at odds with the row it refers to is
/// refused: the row's own change, alone or among rows that still agree, a
/// change to the row it refers to, and either in a table that refers to
/// itself.
async fn matching_changes(place: Box<dyn CheckedPlace>) {
    let labelled = |name, references| {
        Table::new(
            name,
            vec![
                Column::int("id"),
                Column::int("owner").nullable().references(references, "id"),
                Column::text("label"),
            ],
            vec!["id"],
        )
    };
    let matching = |table| CheckedStep::AddMatching {
        table,
        reference: "owner",
        columns: vec![("label", "label")],
    };
    let db = place
        .open_plans(&[Plan {
            name: "matched",
            migrations: vec![Migration::Checked(CheckedMigration {
                steps: vec![
                    Step::AddTable(labelled("tree", "tree")),
                    Step::AddTable(labelled("leaves", "tree")),
                ],
                checked: vec![matching("tree"), matching("leaves")],
                pairs: vec![],
            })],
        }])
        .unwrap();
    let row = |table, id: i64, owner: Option<i64>, label: &str| {
        Insert::new(table)
            .value("id", id)
            .value("owner", owner)
            .value("label", label)
    };
    BackendExt::write(&*db, move |c| {
        c.insert(&row("tree", 1, None, "blue"))?;
        c.insert(&row("tree", 2, Some(1), "blue"))?;
        c.insert(&row("tree", 3, None, "green"))?;
        c.insert(&row("leaves", 1, Some(3), "green"))?;
        c.insert(&row("leaves", 2, None, "red"))?;
        c.insert(&row("tree", 4, None, "blue"))?;
        c.insert(&row("leaves", 3, Some(4), "blue"))?;
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();

    let id = |id: i64| Condition::Eq(col("id"), id.into());
    let relabel = |table, rows| Update::new(table, rows).set("label", "red");
    let before = matched_rows(&*db).await;
    for (what, table, change) in [
        ("a row's own label", "leaves", relabel("leaves", id(1))),
        (
            "a later row, where the first still agrees",
            "leaves",
            Update::new("leaves", Condition::True).set("label", "green"),
        ),
        (
            "the row it refers to",
            "leaves",
            Update::new("leaves", id(2)).set("owner", 3),
        ),
        (
            "the label of a row referred to",
            "leaves",
            relabel("tree", id(3)),
        ),
        (
            "a row's own, in its own table",
            "tree",
            relabel("tree", id(2)),
        ),
        (
            "the label of a row its own table refers to",
            "tree",
            relabel("tree", id(1)),
        ),
    ] {
        let refused = BackendExt::write(&*db, move |c| c.update(&change).map(drop)).await;
        assert_eq!(
            refused,
            Err(DbError::Constraint {
                table: table.into(),
                column: Some("owner".into()),
                kind: ConstraintKind::Reference,
            }),
            "{what}"
        );
        assert_eq!(matched_rows(&*db).await, before, "{what}");
    }
    // A change that leaves every row in agreement is allowed.
    BackendExt::write(&*db, move |c| {
        c.update(&relabel("leaves", id(2)))?;
        c.update(&Update::new("leaves", id(1)).set("owner", Value::Null))?;
        c.update(&relabel("tree", id(3)))?;
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
}

async fn constraint_copy_failure(place: Box<dyn CheckedPlace>, kind: ConstraintKind) {
    let db = open_constraint_db(&*place);
    BackendExt::write(&*db, move |c| {
        c.insert(&Insert::new("owners").value("id", 1).value("label", "blue"))?;
        c.insert(&entry(
            "entries",
            1,
            Some(1),
            Some("blue"),
            Some("one"),
            Some("two"),
        ))?;
        let (label, name) = if kind == ConstraintKind::Reference {
            ("green", "three")
        } else {
            ("blue", "two")
        };
        c.insert(&entry(
            "entries",
            2,
            Some(1),
            Some(label),
            Some("one"),
            Some(name),
        ))?;
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
    assert_eq!(
        place.migrate_plans(&[constraint_plan()]),
        Err(expected_constraint(kind))
    );
    assert_eq!(place.version("entries").unwrap(), 1);
    let db = open_constraint_db(&*place);
    BackendExt::read(&*db, |c| {
        assert_eq!(c.count(&count("entries"))?, 2);
        schema_error(c.count(&count("new_entries")));
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
}

async fn check_failure(place: Box<dyn CheckedPlace>) {
    let db = place.open(&[old()]).unwrap();
    insert_then_delete(&*db, 4, &[3]).await;
    let mut migration = migration();
    migration.pairs[0].check = |read| {
        assert_eq!(read.count(&count("new_parent"))?, 1);
        Ok(())
    };
    migration.pairs[1].check = |_| Err(DbError::Backend("the check refused the copy".into()));
    assert_eq!(
        place.migrate_plans(&plans(migration)),
        Err(DbError::Backend("the check refused the copy".into()))
    );
    old_survives(&*place).await;
}

async fn drop_failure(place: Box<dyn CheckedPlace>) {
    let db = place.open(&[old()]).unwrap();
    insert_then_delete(&*db, 4, &[1, 3]).await;
    BackendExt::write(&*db, |c| {
        c.insert(
            &Insert::new("child")
                .value("parent", 3)
                .value("label", "green")
                .value("name", "one"),
        )
    })
    .await
    .unwrap();

    let plans = plans(migration());
    let injected = place.fail_next_drop("parent");
    assert_eq!(place.migrate_plans(&plans), Err(injected));
    assert_eq!(place.version("example").unwrap(), 1);
    let db = place.open(&[old()]).unwrap();
    let rolled_back = DbError::Backend("roll back the counter probe".into());
    let result = BackendExt::write(&*db, |c| {
        assert_eq!(c.count(&count("parent"))?, 2);
        assert_eq!(c.count(&count("child"))?, 1);
        schema_error(c.count(&count("new_parent")));
        schema_error(c.count(&count("new_child")));
        let hits = c.search(&Search {
            select: Select::columns("child", &["name"]),
            terms: vec!["green".into()],
            excerpt: Excerpt {
                open: "[",
                close: "]",
                ellipsis: "...",
                words: 5,
            },
        })?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].row.get::<String>(0)?, "one");
        assert_eq!(
            c.insert(&Insert::new("parent").value("label", "green"))?,
            Some(5)
        );
        assert_eq!(
            c.insert(
                &Insert::new("child")
                    .value("parent", 3)
                    .value("label", "green")
                    .value("name", "two")
            )?,
            Some(2)
        );
        Err::<(), _>(DbError::Backend("roll back the counter probe".into()))
    })
    .await;
    assert_eq!(result, Err(rolled_back));
    assert_eq!(
        place.migrate_plans(&plans).unwrap(),
        [Upgrade {
            set: "example",
            from: 1,
            to: 2
        }]
    );
}

fn with_an_existing_second_plan(place: Box<dyn CheckedPlace>) {
    let other = Plan {
        name: "other",
        migrations: vec![Migration::Ordinary(vec![Step::AddTable(Table::new(
            "other_table",
            vec![Column::key("id")],
            vec!["id"],
        ))])],
    };
    let [example] = plans(migration());
    place
        .open_plans(&[
            Plan {
                name: example.name,
                migrations: vec![example.migrations[0].clone()],
            },
            other.clone(),
        ])
        .unwrap();
    let mut example = example;
    if let Migration::Checked(migration) = &mut example.migrations[1] {
        // This fixture has no rows, so only the schema and drop order matter.
        migration.pairs[0].check = |_| Ok(());
    }
    example
        .migrations
        .push(Migration::Ordinary(vec![Step::AddTable(Table::new(
            "added_later",
            vec![Column::key("id")],
            vec!["id"],
        ))]));
    place.open_plans(&[example, other]).unwrap();
    assert_eq!(place.version("other").unwrap(), 1);
    assert_eq!(place.version("example").unwrap(), 3);
}

#[derive(Debug)]
enum Refusal {
    OutOfRange,
    Duplicate,
    OtherTable,
    WithoutCarry,
    CounterTooHigh,
}

async fn refused_copy(place: Box<dyn CheckedPlace>, case: Refusal) {
    let db = place.open(&[old()]).unwrap();
    insert_then_delete(&*db, 4, &[3]).await;
    let mut migration = migration();
    let pair = &mut migration.pairs[0];
    if matches!(case, Refusal::WithoutCarry) {
        pair.carry_key = false;
    }
    pair.copy = match case {
        Refusal::OutOfRange => |c| {
            c.insert(
                &Insert::new("new_parent")
                    .value("id", c.last_key()? + 1)
                    .value("label", "green"),
            )
            .map(drop)
        },
        Refusal::Duplicate => |c| {
            copy_parent(c)?;
            c.insert(
                &Insert::new("new_parent")
                    .value("id", 3)
                    .value("label", "green"),
            )
            .map(drop)
        },
        Refusal::OtherTable => |c| c.insert(&Insert::new("new_child").value("id", 1)).map(drop),
        Refusal::WithoutCarry => |c| {
            c.insert(
                &Insert::new("new_parent")
                    .value("id", 3)
                    .value("label", "green"),
            )
            .map(drop)
        },
        Refusal::CounterTooHigh => |c| {
            for _ in 0..=c.last_key()? {
                c.insert(&Insert::new("new_parent").value("label", "green"))?;
            }
            Ok(())
        },
    };
    let result = place.migrate_plans(&plans(migration));
    match case {
        Refusal::Duplicate => assert!(
            matches!(
                result,
                Err(DbError::Constraint {
                    kind: ConstraintKind::PrimaryKey,
                    ..
                })
            ),
            "{result:?}"
        ),
        Refusal::CounterTooHigh => {
            assert!(matches!(result, Err(DbError::Backend(_))), "{result:?}")
        }
        _ => schema_error(result),
    }
    old_survives(&*place).await;
}

async fn old_survives(place: &dyn CheckedPlace) {
    assert_eq!(place.version("example").unwrap(), 1);
    let db = place.open(&[old()]).unwrap();
    BackendExt::read(&*db, |c| {
        assert_eq!(c.count(&count("parent"))?, 1);
        assert_eq!(
            c.first(&first_id("parent", 3))?.unwrap().get::<String>(1)?,
            "green"
        );
        assert_eq!(c.count(&count("child"))?, 0);
        schema_error(c.count(&count("new_parent")));
        schema_error(c.count(&count("new_child")));
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
}

fn refused_declarations(place: Box<dyn CheckedPlace>) {
    let before = Schema::latest(&[old()]).unwrap();
    place.open(&[old()]).unwrap();
    let mut kept_child = migration();
    kept_child.pairs.pop();
    let mut search = migration();
    search.checked.push(CheckedStep::AddSearch {
        table: "new_child",
        column: "name",
        partition: "label",
    });
    let mut duplicate = migration();
    duplicate.pairs.push(duplicate.pairs[0].clone());
    let mut existing_replacement = migration();
    existing_replacement.pairs[0].new = "child";
    let mut missing_new_key = migration();
    let Step::AddTable(table) = &mut missing_new_key.steps[0] else {
        unreachable!("fixture starts with a table");
    };
    table.columns[0] = Column::int("id");
    let mut invalid = vec![
        kept_child,
        search,
        duplicate,
        existing_replacement,
        missing_new_key,
    ];
    for step in [
        CheckedStep::AddUnique {
            table: "new_child",
            columns: vec![],
        },
        CheckedStep::AddUnique {
            table: "new_child",
            columns: vec!["name", "name"],
        },
        CheckedStep::AddUnique {
            table: "new_child",
            columns: vec!["missing"],
        },
        CheckedStep::AddUnique {
            table: "child",
            columns: vec!["name"],
        },
        matching("parent", vec![]),
        matching("parent", vec![("label", "label"), ("label", "label")]),
        matching("parent", vec![("missing", "label")]),
        matching("parent", vec![("label", "missing")]),
        matching("name", vec![("label", "label")]),
        matching("parent", vec![("label", "id")]),
    ] {
        let mut migration = migration();
        migration.checked = vec![step];
        invalid.push(migration);
    }
    for invalid in invalid {
        schema_error(Schema::latest_plans(&plans(invalid.clone())));
        schema_error(place.pending_plans(&plans(invalid.clone())));
        schema_error(place.apply_checked("example", 2, &before, &before, &invalid));
    }
    // The supplied final schema cannot drop anything else or leave an old
    // table behind, even when the call goes straight to the backend.
    schema_error(place.apply_checked("example", 2, &before, &Schema::default(), &migration()));
    assert_eq!(place.version("example").unwrap(), 1);

    let mut missing_old_key = plans(migration());
    let Migration::Ordinary(steps) = &mut missing_old_key[0].migrations[0] else {
        unreachable!("fixture starts with an ordinary migration");
    };
    let Step::AddTable(table) = &mut steps[0] else {
        unreachable!("fixture starts with a table");
    };
    table.columns[0] = Column::int("id");
    schema_error(Schema::latest_plans(&missing_old_key));
    schema_error(place.pending_plans(&missing_old_key));
}

fn matching(reference: &'static str, columns: Vec<(&'static str, &'static str)>) -> CheckedStep {
    CheckedStep::AddMatching {
        table: "new_child",
        reference,
        columns,
    }
}
