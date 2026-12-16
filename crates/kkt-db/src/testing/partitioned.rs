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
