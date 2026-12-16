//! Conformance for a backend's isolated search and index verification.

use super::{CheckedPlace, FaultyBackend, IndexCorruption};
use crate::search::{Excerpt, Search};
use crate::{
    Backend, BackendExt, CheckedMigration, CheckedStep, Column, Condition, Connection, Constraint,
    ConstraintKind, Count, DbError, Delete, Insert, Migration, Pair, Plan, Schema, Select, Set,
    Sort, Step, Table, Update, col,
};

/// Runs partitioned search and integrity checks on fresh databases.
pub async fn conformance_partitioned(make: impl Fn() -> Box<dyn CheckedPlace>) {
    partition_search(make()).await;
    row_id_update_refused(make()).await;
    write_failure(make()).await;
    for corruption in [IndexCorruption::MissingRow, IndexCorruption::WrongPartition] {
        index_failure(make(), corruption).await;
    }
    declaration_errors(make());
}

fn table(name: &'static str, partition: Column) -> Table {
    Table::new(
        name,
        vec![
            Column::int("id"),
            partition,
            Column::text("body").nullable(),
        ],
        vec!["id"],
    )
    .constraint(Constraint::Fixed("partition"))
}

fn old_steps() -> Vec<Step> {
    vec![
        Step::AddTable(table("notes", Column::text("partition"))),
        Step::AddSearch {
            table: "notes",
            column: "body",
        },
    ]
}

fn old() -> Set {
    Set {
        name: "notes",
        migrations: vec![old_steps()],
    }
}

fn add_index(table: &'static str) -> CheckedStep {
    CheckedStep::AddSearch {
        table,
        column: "body",
        partition: "partition",
    }
}

fn plan() -> Plan {
    Plan {
        name: "notes",
        migrations: vec![
            Migration::Ordinary(old_steps()),
            Migration::Checked(CheckedMigration {
                steps: vec![
                    Step::AddTable(table("new_notes", Column::text("partition"))),
                    Step::AddTable(table("preloaded", Column::text("partition"))),
                    Step::Fill {
                        name: "fill before index backfill",
                        run: |c| {
                            c.insert(&note("preloaded", 1, "East", "early bird"))
                                .map(drop)
                        },
                    },
                ],
                checked: vec![add_index("new_notes"), add_index("preloaded")],
                pairs: vec![Pair {
                    old: "notes",
                    new: "new_notes",
                    copy,
                    check: |read| {
                        assert_eq!(
                            read.count(&count("notes"))?,
                            read.count(&count("new_notes"))?
                        );
                        Ok(())
                    },
                    carry_key: false,
                }],
            }),
        ],
    }
}

fn note(table: &'static str, id: i64, partition: &str, body: &str) -> Insert {
    Insert::new(table)
        .value("id", id)
        .value("partition", partition)
        .value("body", body)
}

fn count(table: &'static str) -> Count {
    Count {
        table,
        filter: Condition::True,
    }
}

fn search(table: &'static str, term: &str) -> Search {
    Search {
        select: Select::columns(table, &["id"]).order(Sort::asc(col("id"))),
        terms: vec![term.into()],
        excerpt: Excerpt {
            open: "[",
            close: "]",
            ellipsis: "...",
            words: 5,
        },
    }
}

fn found(
    c: &Connection,
    table: &'static str,
    term: &str,
    partition: &str,
) -> Result<Vec<i64>, DbError> {
    c.search_in(&search(table, term), &partition.into())?
        .iter()
        .map(|hit| hit.row.get(0))
        .collect()
}

fn copy(c: &Connection) -> Result<(), DbError> {
    for row in c.select(&Select::columns("notes", &["id", "partition", "body"]))? {
        c.insert(
            &Insert::new("new_notes")
                .value("id", row.get::<i64>(0)?)
                .value("partition", row.get::<String>(1)?)
                .value("body", row.get::<Option<String>>(2)?),
        )?;
    }
    Ok(())
}

async fn seed(db: &dyn Backend) {
    BackendExt::write(db, |c| {
        for (id, partition) in [(1, "East"), (2, "east"), (3, ""), (4, "é"), (5, "East")] {
            c.insert(&note("notes", id, partition, "green bird"))?;
        }
        c.insert(
            &Insert::new("notes")
                .value("id", 6)
                .value("partition", "East"),
        )?;
        assert_eq!(c.search(&search("notes", "green"))?.len(), 5);
        assert!(matches!(
            c.search_in(&search("notes", "green"), &"East".into()),
            Err(DbError::Schema(_))
        ));
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
}

async fn partition_search(place: Box<dyn CheckedPlace>) {
    let db = place.open(&[old()]).unwrap();
    seed(&*db).await;
    let db = place.open_plans(&[plan()]).unwrap();
    BackendExt::write(&*db, |c| {
        assert_eq!(found(c, "preloaded", "early", "East")?, [1]);
        for (partition, ids) in [
            ("East", &[1, 5][..]),
            ("east", &[2][..]),
            ("", &[3][..]),
            ("é", &[4][..]),
            ("missing", &[][..]),
        ] {
            assert_eq!(found(c, "new_notes", "green bird", partition)?, ids);
            assert!(found(c, "new_notes", "!!!", partition)?.is_empty());
        }
        let mut limited = search("new_notes", "green");
        limited.select = limited.select.limit(1).after(vec![1.into()]);
        let hits = c.search_in(&limited, &"East".into())?;
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].row.get::<i64>(0)?, 5);
        assert_eq!(hits[0].excerpt, "[green] bird");
        assert!(matches!(c.search(&limited), Err(DbError::Schema(_))));
        for partition in [crate::Value::Null, 1.into(), true.into()] {
            assert!(matches!(
                c.search_in(&limited, &partition),
                Err(DbError::Schema(_))
            ));
        }
        let across = Condition::Any(vec![
            Condition::Eq(col("partition"), "East".into()),
            Condition::Eq(col("partition"), "east".into()),
        ]);
        assert_eq!(
            c.update(&Update::new("new_notes", across.clone()).set_if_null("body", "green owl"))?,
            4
        );
        assert_eq!(found(c, "new_notes", "green", "East")?, [1, 5, 6]);
        assert_eq!(found(c, "new_notes", "owl", "east")?, []);
        assert_eq!(
            c.update(&Update::new("new_notes", across).set("body", "brown bird"))?,
            4
        );
        assert_eq!(found(c, "new_notes", "brown", "East")?, [1, 5, 6]);
        assert_eq!(found(c, "new_notes", "brown", "east")?, [2]);
        assert_eq!(found(c, "new_notes", "green", "")?, [3]);

        assert!(!c.insert_unless_present(&note("new_notes", 1, "East", "ignored"))?);
        assert!(c.insert_unless_present(&note("new_notes", 7, "east", "brown owl"))?);
        c.save(
            &Insert::new("new_notes")
                .value("id", 7)
                .value("body", "new owl"),
        )?;
        c.save(
            &Insert::new("new_notes")
                .value("id", 8)
                .value("partition", "east"),
        )?;
        assert_eq!(found(c, "new_notes", "owl", "east")?, [7]);
        assert!(matches!(
            c.update(
                &Update::new("new_notes", Condition::Eq(col("id"), 1.into()))
                    .set("partition", "east")
            ),
            Err(DbError::Constraint {
                kind: ConstraintKind::Fixed,
                ..
            })
        ));
        assert_eq!(
            c.delete(&Delete::new(
                "new_notes",
                Condition::Any(vec![
                    Condition::Eq(col("id"), 1.into()),
                    Condition::Eq(col("id"), 2.into()),
                    Condition::Eq(col("id"), 7.into()),
                ])
            ))?,
            3
        );
        for id in 100..140 {
            c.insert(&note("new_notes", id, "other", "brown bird"))?;
        }
        assert_eq!(found(c, "new_notes", "brown", "East")?, [5, 6]);
        assert_eq!(found(c, "new_notes", "brown", "east")?, []);
        assert_eq!(found(c, "new_notes", "green", "é")?, [4]);
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
    let db = FaultyBackend::new(place.open_plans(&[plan()]).unwrap());
    let found = BackendExt::read(&db, |c| found(c, "new_notes", "brown", "East"))
        .await
        .unwrap();
    assert_eq!(found, [5, 6]);
}

async fn row_id_update_refused(place: Box<dyn CheckedPlace>) {
    let extra = Plan {
        name: "rowids",
        migrations: vec![Migration::Checked(CheckedMigration {
            steps: vec![
                Step::AddTable(
                    Table::new(
                        "flags",
                        vec![
                            Column::bool("id"),
                            Column::text("partition"),
                            Column::text("body"),
                        ],
                        vec!["id"],
                    )
                    .constraint(Constraint::Fixed("partition")),
                ),
                Step::AddTable(
                    Table::new(
                        "keyed",
                        vec![
                            Column::key("id"),
                            Column::text("partition"),
                            Column::text("body"),
                        ],
                        vec!["id"],
                    )
                    .constraint(Constraint::Fixed("partition")),
                ),
                Step::AddTable(
                    Table::new(
                        "docs",
                        vec![
                            Column::text("slug"),
                            Column::text("partition"),
                            Column::text("body"),
                        ],
                        vec!["slug"],
                    )
                    .constraint(Constraint::Fixed("partition")),
                ),
            ],
            checked: vec![add_index("flags"), add_index("keyed"), add_index("docs")],
            pairs: Vec::new(),
        })],
    };
    let db = FaultyBackend::new(place.open_plans(&[plan(), extra]).unwrap());
    let expected = Err(DbError::Schema(
        "new_notes.id is the row ID of a partitioned table and cannot be updated".into(),
    ));
    BackendExt::write(&db, move |c| {
        c.insert(&note("new_notes", 1, "East", "alpha bird"))?;
        c.insert(
            &Insert::new("flags")
                .value("id", false)
                .value("partition", "East")
                .value("body", "flag bird"),
        )?;
        c.insert(
            &Insert::new("keyed")
                .value("partition", "East")
                .value("body", "keyed bird"),
        )?;
        c.insert(
            &Insert::new("docs")
                .value("slug", "first")
                .value("partition", "East")
                .value("body", "doc bird"),
        )?;

        for attempted in [
            Update::new("new_notes", Condition::Eq(col("id"), 1.into())).set("id", 99),
            Update::new("new_notes", Condition::Eq(col("id"), 1.into()))
                .set("body", "mutated word")
                .set("id", 99),
            Update::new("new_notes", Condition::Eq(col("id"), 1.into())).set_if_null("id", 99),
            Update::new("new_notes", Condition::Eq(col("id"), 1.into())).set("id", 1),
        ] {
            assert_eq!(c.update(&attempted), expected);
        }
        assert_eq!(
            c.update(&Update::new("flags", Condition::Eq(col("id"), false.into())).set("id", true)),
            Err(DbError::Schema(
                "flags.id is the row ID of a partitioned table and cannot be updated".into()
            )),
        );
        assert_eq!(
            c.update(&Update::new("keyed", Condition::Eq(col("id"), 1.into())).set("id", 2)),
            Err(DbError::Schema(
                "keyed.id is assigned by the database".into()
            )),
        );

        // Text primary keys are not the row ID, so updating them stays allowed.
        assert_eq!(
            c.update(
                &Update::new("docs", Condition::Eq(col("slug"), "first".into()))
                    .set("slug", "renamed")
            )?,
            1
        );

        // Nothing from the refused `new_notes` updates was written, and a
        // subsequent insert at ID 99 sees no stale words from row 1.
        c.insert(&note("new_notes", 99, "East", "fresh owl"))?;
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();

    BackendExt::read(&db, |c| {
        let rows =
            c.select(&Select::columns("new_notes", &["id", "body"]).order(Sort::asc(col("id"))))?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].get::<i64>(0)?, 1);
        assert_eq!(rows[0].get::<Option<String>>(1)?, Some("alpha bird".into()));
        assert_eq!(rows[1].get::<i64>(0)?, 99);
        assert_eq!(rows[1].get::<Option<String>>(1)?, Some("fresh owl".into()));
        assert_eq!(found(c, "new_notes", "alpha", "East")?, [1]);
        assert_eq!(found(c, "new_notes", "fresh", "East")?, [99]);
        assert!(found(c, "new_notes", "mutated", "East")?.is_empty());

        let doc_hits = c.search_in(
            &Search {
                select: Select::columns("docs", &["slug"]),
                terms: vec!["doc".into()],
                excerpt: Excerpt {
                    open: "[",
                    close: "]",
                    ellipsis: "...",
                    words: 5,
                },
            },
            &"East".into(),
        )?;
        assert_eq!(doc_hits.len(), 1);
        assert_eq!(doc_hits[0].row.get::<String>(0)?, "renamed");
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
}

async fn write_failure(place: Box<dyn CheckedPlace>) {
    let db = place.open(&[old()]).unwrap();
    seed(&*db).await;
    let db = place.open_plans(&[plan()]).unwrap();
    let error = DbError::Backend("roll back the partitioned write".into());
    let result = BackendExt::write(&*db, |c| {
        c.insert(&note("new_notes", 9, "East", "new bird"))?;
        c.insert(&note("new_notes", 10, "new partition", "new bird"))?;
        let row = |id| Condition::Eq(col("id"), crate::Value::Int(id));
        c.delete(&Delete::new("new_notes", row(1)))?;
        c.update(&Update::new("new_notes", row(5)).set("body", "new bird"))?;
        assert_eq!(found(c, "new_notes", "new", "East")?, [5, 9]);
        assert_eq!(found(c, "new_notes", "new", "new partition")?, [10]);
        Err::<(), _>(DbError::Backend("roll back the partitioned write".into()))
    })
    .await;
    assert_eq!(result, Err(error));

    BackendExt::write(&*db, |c| {
        assert!(found(c, "new_notes", "new", "East")?.is_empty());
        assert!(found(c, "new_notes", "new", "new partition")?.is_empty());
        assert_eq!(found(c, "new_notes", "green", "East")?, [1, 5]);
        assert!(matches!(
            c.insert(&note(
                "new_notes",
                1,
                "duplicate partition",
                "duplicate bird"
            )),
            Err(DbError::Constraint {
                kind: ConstraintKind::PrimaryKey,
                ..
            })
        ));
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
    BackendExt::read(&*db, |c| {
        assert!(found(c, "new_notes", "duplicate", "duplicate partition")?.is_empty());
        assert_eq!(found(c, "new_notes", "green", "East")?, [1, 5]);
        assert_eq!(c.count(&count("new_notes"))?, 6);
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
}

#[cfg(test)]
pub(super) async fn visits_own_postings<F: std::future::Future<Output = ()>>(
    place: &dyn CheckedPlace,
    postings_visited: impl Fn() -> usize,
    load_other_partition: impl FnOnce(std::sync::Arc<dyn Backend>) -> F,
) {
    let db = place.open_plans(&[plan()]).unwrap();
    BackendExt::write(&*db, |c| {
        c.insert(&note("new_notes", 1, "East", "green bird"))
            .map(drop)
    })
    .await
    .unwrap();
    let own = |c: &Connection| found(c, "new_notes", "green", "East");
    let before = postings_visited();
    assert_eq!(BackendExt::read(&*db, own).await.unwrap(), [1]);
    let quiet_visits = postings_visited() - before;
    assert_eq!(quiet_visits, 1);

    load_other_partition(db.clone()).await;
    let before = postings_visited();
    assert_eq!(BackendExt::read(&*db, own).await.unwrap(), [1]);
    assert_eq!(postings_visited() - before, quiet_visits);

    BackendExt::write(&*db, |c| {
        assert!(
            c.insert(&note("new_notes", 1, "duplicate partition", "green bird"))
                .is_err()
        );
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
    let before = postings_visited();
    BackendExt::read(&*db, |c| {
        assert!(found(c, "new_notes", "green", "duplicate partition")?.is_empty());
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
    assert_eq!(postings_visited() - before, 0);
}

#[cfg(test)]
pub(super) const OTHER_IDS: std::ops::RangeInclusive<i64> = 2..=10_001;
#[cfg(test)]
pub(super) const OTHER_PARTITION: &str = "west";
#[cfg(test)]
pub(super) const OTHER_TEXT: &str = "green bird";

#[cfg(test)]
pub(super) async fn write_other_partition(db: std::sync::Arc<dyn Backend>) {
    BackendExt::write(&*db, |c| {
        for id in OTHER_IDS {
            c.insert(&note("new_notes", id, OTHER_PARTITION, OTHER_TEXT))?;
        }
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
}

async fn index_failure(place: Box<dyn CheckedPlace>, corruption: IndexCorruption) {
    let db = place.open(&[old()]).unwrap();
    seed(&*db).await;
    place.corrupt_next_index("new_notes", corruption);
    assert!(
        matches!(place.migrate_plans(&[plan()]), Err(DbError::Backend(_))),
        "{corruption:?}"
    );
    assert_eq!(place.version("notes").unwrap(), 1);
    let db = place.open(&[old()]).unwrap();
    BackendExt::read(&*db, |c| {
        assert_eq!(c.count(&count("notes"))?, 6);
        assert_eq!(c.search(&search("notes", "green"))?.len(), 5);
        assert!(matches!(
            c.count(&count("new_notes")),
            Err(DbError::Schema(_))
        ));
        assert!(matches!(
            c.count(&count("preloaded")),
            Err(DbError::Schema(_))
        ));
        Ok::<_, DbError>(())
    })
    .await
    .unwrap();
    let db = place.open_plans(&[plan()]).unwrap();
    let hits = BackendExt::read(&*db, |c| found(c, "new_notes", "green", "East"))
        .await
        .unwrap();
    assert_eq!(hits, [1, 5]);
}

fn declaration_errors(place: Box<dyn CheckedPlace>) {
    let mut no_fixed = table("new_notes", Column::text("partition"));
    no_fixed.constraints.clear();
    let mut double_search = plan();
    let Migration::Checked(migration) = &mut double_search.migrations[1] else {
        unreachable!("fixture has a checked migration");
    };
    migration.steps.push(Step::AddSearch {
        table: "new_notes",
        column: "body",
    });
    let mut invalid = vec![double_search];
    for table in [
        no_fixed,
        table("new_notes", Column::int("partition")),
        table("new_notes", Column::text("partition").nullable()),
        table("new_notes", Column::text("partition").default("East")),
    ] {
        let mut plan = plan();
        let Migration::Checked(migration) = &mut plan.migrations[1] else {
            unreachable!("fixture has a checked migration");
        };
        migration.steps[0] = Step::AddTable(table);
        invalid.push(plan);
    }
    for plan in invalid {
        assert!(matches!(
            Schema::latest_plans(std::slice::from_ref(&plan)),
            Err(DbError::Schema(_))
        ));
        assert!(matches!(
            place.pending_plans(&[plan]),
            Err(DbError::Schema(_))
        ));
    }
    for reserved in ["kkt_fts_", "KKT_FtS_future_p", "kkt_fts_future_p00_docsize"] {
        let steps = vec![Step::AddTable(table(reserved, Column::text("partition")))];
        assert!(matches!(
            Schema::latest(&[Set {
                name: "reserved",
                migrations: vec![steps]
            }]),
            Err(DbError::Schema(_))
        ));
    }
}
