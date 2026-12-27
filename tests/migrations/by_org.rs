//! The core's version 3 ([`kkt_rules::plan`]) on databases older versions
//! left: the 1.1.0 and 0.10.0 files themselves, and the 1.1.0 one on
//! kkt-db's databases in memory, where it is written again row by row and
//! key by key.

use super::{temp_dir, v0_10_0, v1_1_0};
use kkt_db::testing::{CheckedPlace, FastPlace, MemoryPlace};
use kkt_db::{
    Backend, BackendExt, CheckedMigration, Column, ColumnType, Condition, Connection,
    ConstraintKind, DbError, Delete, Field, Insert, Migration, Operand, Pair, Plan, Related,
    Schema, Select, Sort, Step, Table, Upgrade, Value, col, through,
};
use kkt_db_sqlite::{Options, SqlitePlace};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Every value of every row of `table`, by primary key.
async fn rows(db: &dyn Backend, table: Table) -> Vec<Vec<Value>> {
    let columns: Vec<_> = table.columns.iter().map(|c| c.name).collect();
    let order = table
        .key()
        .map_or(table.primary_key.clone(), |k| vec![k.name]);
    let fields: Vec<_> = columns.into_iter().map(col).collect();
    let order: Vec<_> = order.into_iter().map(col).collect();
    read(db, table.name, fields, order).await
}

async fn read(
    db: &dyn Backend,
    table: &'static str,
    fields: Vec<Operand>,
    order: Vec<Operand>,
) -> Vec<Vec<Value>> {
    BackendExt::read(db, move |c| {
        let mut select = Select::new(table, fields.into_iter().map(Field::Value).collect());
        for operand in order {
            select = select.order(Sort::asc(operand));
        }
        c.select(&select)
    })
    .await
    .expect("a read")
    .into_iter()
    .map(|row| row.into_values())
    .collect()
}

/// Writes `rows` into `table` with the keys they have. Each key that no row
/// has, up to `counter`, is used up by a row that is then deleted.
fn write(
    c: &Connection,
    table: &Table,
    rows: &[Vec<Value>],
    counter: Option<i64>,
) -> Result<(), DbError> {
    let insert = |row: &[Value]| {
        let columns = table.columns.iter().zip(row);
        let mut insert = Insert::new(table.name);
        for (column, value) in columns.filter(|(column, _)| column.ty != ColumnType::Key) {
            insert = insert.value(column.name, value.clone());
        }
        insert
    };
    let Some(key) = table.key().map(|key| key.name) else {
        for row in rows {
            // The main swarm is there already.
            c.insert_unless_present(&insert(row))?;
        }
        return Ok(());
    };
    let place = |name| table.columns.iter().position(|c| c.name == name);
    let use_up = |expected: i64| {
        // In the channel with no messages, which the first row's avatar
        // is not in, so this repeats no row.
        let mut gone = rows[0].clone();
        gone[place("channel_id").expect("only rows in channels were deleted")] =
            v1_1_0::CH_EMPTY.into();
        assert_eq!(c.insert(&insert(&gone))?, Some(expected));
        let filter = Condition::Eq(col(key), expected.into());
        assert_eq!(c.delete(&Delete::new(table.name, filter))?, 1);
        Ok::<_, DbError>(())
    };
    let mut next = 1;
    for row in rows {
        let Value::Int(wanted) = row[place(key).expect("the key")] else {
            panic!("{}: a key is an integer", table.name);
        };
        while next < wanted {
            use_up(next)?;
            next += 1;
        }
        assert_eq!(c.insert(&insert(row))?, Some(wanted));
        next += 1;
    }
    for deleted in next..=counter.unwrap_or(0) {
        use_up(deleted)?;
    }
    Ok(())
}

/// The fixture's database, at the core's version 2, in `place`. `test` names
/// the folder it is read from, so tests that run at once do not share one.
async fn fixture_in(place: &dyn CheckedPlace, test: &str) -> Arc<dyn Backend> {
    let dir = temp_dir(test);
    let path = v1_1_0::copy_fixture(dir.path(), "v1_1_0.sqlite");
    let file = SqlitePlace::new(&path, Options::DEFAULT)
        .open(&[kkt_rules::schema()])
        .expect("the fixture");
    let db = place.open(&[kkt_rules::schema()]).expect("version 2");
    let schema = Schema::latest(&[kkt_rules::schema()]).expect("the tables");
    for table in schema.tables().to_vec() {
        let was = rows(&*file, table.clone()).await;
        assert!(!was.is_empty(), "the fixture has no {}", table.name);
        let counter = match table.name {
            "messages" => Some(v1_1_0::MESSAGES_COUNTER),
            "memberships" => Some(v1_1_0::MEMBERSHIPS_COUNTER),
            _ => None,
        };
        let (written, wanted) = (table.clone(), was.clone());
        BackendExt::write(&*db, move |c| write(c, &written, &wanted, counter))
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", table.name));
        assert_eq!(rows(&*db, table.clone()).await, was, "{}", table.name);
    }
    db
}

/// An old table, its replacement, and what to read from each.
type Same = (&'static str, &'static str, Vec<(Operand, Operand)>);

/// Each old table's rows, as these operands, and the operands that must say
/// the same in the new one: an avatar or a lane by its name, reached
/// through its ID. The operator, who is no avatar, has no name there.
fn the_same() -> Vec<Same> {
    let kept = |names: &[&'static str]| names.iter().map(|&n| (col(n), col(n))).collect::<Vec<_>>();
    let and = |mut kept: Vec<_>, more: Vec<_>| {
        kept.extend(more);
        kept
    };
    let agent = || (through("agent", "name"), through("agent_id", "name"));
    vec![
        (
            "lanes",
            "lanes_v2",
            kept(&[
                "name",
                "created_at",
                "run_id",
                "retired_at",
                "retired_by_admin",
            ]),
        ),
        (
            "lane_versions",
            "lane_versions_v2",
            and(
                vec![(col("lane"), through("lane_id", "name"))],
                kept(&[
                    "version",
                    "description",
                    "text",
                    "saved_by_admin",
                    "source_commit",
                ]),
            ),
        ),
        (
            "agents",
            "agents_v2",
            and(
                kept(&[
                    "name",
                    "swarm",
                    "token_hash",
                    "recovery_hash",
                    "revoked_at",
                    "hidden",
                ]),
                vec![
                    (col("lane"), through("lane_id", "name")),
                    (col("lane_version"), col("lane_version")),
                ],
            ),
        ),
        (
            "channels",
            "channels_v2",
            and(
                kept(&[
                    "id", "swarm", "name", "purpose", "is_open", "hidden", "note",
                ]),
                vec![
                    (through("created_by", "name"), through("created_by", "name")),
                    (
                        through("note_edited_by", "name"),
                        through("note_edited_by", "name"),
                    ),
                    (through("owner", "name"), through("owner", "name")),
                ],
            ),
        ),
        (
            "memberships",
            "memberships_v2",
            and(kept(&["seq", "channel_id", "joined_at"]), vec![agent()]),
        ),
        (
            "messages",
            "messages_v2",
            and(
                kept(&["id", "channel_id", "body", "created_at", "run_id"]),
                vec![
                    agent(),
                    (col("id"), col("number")),
                    (through("channel_id", "swarm"), col("swarm")),
                ],
            ),
        ),
        (
            "memory_entries",
            "memory_entries_v2",
            and(
                vec![(col("agent"), through("agent_id", "name"))],
                kept(&["name", "text", "saved_at", "run_id"]),
            ),
        ),
    ]
}

/// What every old table says, for [`holds`] to find in the new ones.
async fn said(db: &dyn Backend) -> Vec<Vec<Vec<Value>>> {
    let mut was = Vec::new();
    for (old, _, pairs) in the_same() {
        let fields: Vec<_> = pairs.into_iter().map(|(old, _)| old).collect();
        let order = fields[..2].to_vec();
        was.push(read(db, old, fields, order).await);
    }
    was
}

/// The highest message ID and membership key ever given.
#[derive(Clone, Copy)]
struct Counters {
    messages: i64,
    memberships: i64,
}

const V1_1_0: Counters = Counters {
    messages: v1_1_0::MESSAGES_COUNTER,
    memberships: v1_1_0::MEMBERSHIPS_COUNTER,
};

/// Requires `db`, at version 3, to say what `was` said, all of it in the
/// main org and the main user's, and to go on counting from `counters`.
async fn holds(db: &dyn Backend, was: Vec<Vec<Vec<Value>>>, counters: Counters) {
    for ((_, new, pairs), was) in the_same().into_iter().zip(was) {
        let fields: Vec<_> = pairs.into_iter().map(|(_, new)| new).collect();
        let order = fields[..2].to_vec();
        assert!(!was.is_empty(), "nothing to find in {new}");
        assert_eq!(read(db, new, fields, order).await, was, "{new}");
    }
    for (table, fields, expected) in [
        ("agents_v2", ["org", "owner"], ["org_main", "user_main"]),
        ("channels_v2", ["org", "swarm"], ["org_main", "sw_main"]),
        ("messages_v2", ["org", "swarm"], ["org_main", "sw_main"]),
    ] {
        for row in read(db, table, fields.map(col).to_vec(), vec![]).await {
            assert_eq!(row, expected.map(Value::from), "{table}");
        }
    }

    // The next message and membership go on past the deleted ones. The
    // member joins a channel it is not in.
    let next = counters.messages + 1;
    let fields = vec![col("swarm"), col("next")];
    let numbers = read(db, "message_numbers", fields, vec![]).await;
    assert_eq!(numbers, [["sw_main".into(), Value::Int(next)]]);
    let given = BackendExt::write(db, move |c| {
        let elsewhere = Condition::not(Condition::exists(
            Related::new("memberships_v2", "channel_id", "id")
                .filter(Condition::Eq(col("agent_id"), 1.into())),
        ));
        let channel = c.first(&Select::columns("channels_v2", &["id"]).filter(elsewhere))?;
        let channel: String = channel.expect("a channel").get(0)?;
        let message = Insert::new("messages_v2")
            .value("org", "org_main")
            .value("swarm", "sw_main")
            .value("number", next)
            .value("channel_id", &channel)
            .value("agent_id", 1)
            .value("body", "next")
            .value("created_at", "t");
        let member = Insert::new("memberships_v2")
            .value("channel_id", &channel)
            .value("agent_id", 1)
            .value("joined_at", "t");
        Ok::<_, DbError>((c.insert(&message)?, c.insert(&member)?))
    });
    let expected = (Some(next), Some(counters.memberships + 1));
    assert_eq!(given.await.expect("the next of each"), expected);
}

#[tokio::test]
async fn a_v1_1_0_database_moves_to_the_main_org_with_every_row() {
    let places: [Box<dyn CheckedPlace>; 2] = [
        Box::new(FastPlace::new().expect("a fast database")),
        Box::new(MemoryPlace::new()),
    ];
    for place in places {
        let was = said(&*fixture_in(&*place, "v1_1_0-by-org").await).await;
        let applied = place.migrate_plans(&[kkt_rules::plan()]);
        let applied = applied.expect("version 3");
        assert_eq!((applied[0].from, applied[0].to), (2, 3));
        let db = place.open_plans(&[kkt_rules::plan()]).expect("version 3");
        holds(&*db, was, V1_1_0).await;
    }
}

/// The database file at `path`, as kkt opens it.
/// The steps SQLite takes to check the copied memory entries, measured
/// against the same migration with only that check omitted.
async fn memory_check_steps(entries_per_avatar: usize, check_memory: bool) -> u64 {
    let place = kkt_db_sqlite::MemoryPlace::new().expect("SQLite");
    let db = place.open(&[kkt_rules::schema()]).expect("version 2");
    BackendExt::write(&*db, move |c| {
        // The numeric IDs will be assigned by age, in the reverse order
        // of handles. Each avatar has its own entries with the same names.
        for (name, date, token) in [("zoe", "2026-01-01", 1u8), ("amy", "2026-01-02", 2u8)] {
            c.insert(
                &Insert::new("agents")
                    .value("name", name)
                    .value("token_hash", vec![token])
                    .value("created_at", date),
            )?;
            for number in 0..entries_per_avatar {
                c.insert(
                    &Insert::new("memory_entries")
                        .value("agent", name)
                        .value("name", format!("entry-{number:05}"))
                        .value("text", name)
                        .value("saved_at", date),
                )?;
            }
        }
        Ok::<_, DbError>(())
    })
    .await
    .expect("avatars and memory entries");
    drop(db);

    let mut plan = kkt_rules::plan();
    if !check_memory {
        let Migration::Checked(migration) = &mut plan.migrations[2] else {
            panic!("version 3 is a checked migration");
        };
        migration
            .pairs
            .iter_mut()
            .find(|pair| pair.old == "memory_entries")
            .expect("the memory replacement")
            .check = |_| Ok(());
    }
    let steps = place.count_steps().expect("a step counter");
    place.open_plans(&[plan]).expect("upgrade to version 3");
    steps.load(Ordering::Relaxed)
}

#[tokio::test]
async fn the_memory_migration_check_cost_grows_with_the_number_of_entries() {
    let small = memory_check_steps(2_000, true).await - memory_check_steps(2_000, false).await;
    let large = memory_check_steps(8_000, true).await - memory_check_steps(8_000, false).await;
    eprintln!("memory check took {small} steps for 4,000 entries and {large} for 16,000 entries");
    assert!(
        small > 0 && large <= small * 5,
        "memory check took {small} steps for 4,000 entries and {large} for 16,000 entries"
    );
}

fn file(path: &Path) -> SqlitePlace {
    SqlitePlace::new(path, Options::DEFAULT).adopting(kkt_rules::legacy("too old".into()))
}

#[tokio::test]
async fn a_v1_1_0_file_moves_to_the_main_org_with_every_row() {
    let dir = temp_dir("v1_1_0-file");
    let before = v1_1_0::copy_fixture(dir.path(), "before.sqlite");
    let was = said(
        &*file(&before)
            .open(&[kkt_rules::schema()])
            .expect("version 2"),
    )
    .await;

    let path = v1_1_0::copy_fixture(dir.path(), "v1_1_0.sqlite");
    let applied = file(&path).migrate_plans(&[kkt_rules::plan()]);
    let applied = applied.expect("version 3");
    assert_eq!((applied[0].from, applied[0].to), (2, 3));
    let db = file(&path)
        .open_plans(&[kkt_rules::plan()])
        .expect("version 3");
    holds(&*db, was, V1_1_0).await;
}

/// Adopted and taken to version 3 in one step.
#[tokio::test]
async fn a_v0_10_0_file_moves_to_the_main_org_with_every_row() {
    let dir = temp_dir("v0_10_0-file");
    let before = dir.join("before.db");
    v0_10_0::make(&before);
    let was = said(
        &*file(&before)
            .open(&[kkt_rules::schema()])
            .expect("version 2"),
    )
    .await;
    let counter = |table: &str| {
        let conn = rusqlite::Connection::open(&before).expect("open");
        let sql = "SELECT seq FROM sqlite_sequence WHERE name = ?";
        conn.query_row(sql, [table], |row| row.get(0))
            .expect("the counter")
    };
    let counters = Counters {
        messages: counter("messages"),
        memberships: counter("memberships"),
    };

    let path = dir.join("v0_10_0.db");
    v0_10_0::make(&path);
    file(&path)
        .migrate_plans(&[kkt_rules::plan()])
        .expect("version 3");
    let db = file(&path)
        .open_plans(&[kkt_rules::plan()])
        .expect("version 3");
    holds(&*db, was, counters).await;
}

/// A copy that loses one message is refused by the check, and the file is
/// byte for byte what it was.
#[test]
fn a_file_whose_copy_goes_wrong_is_left_as_it_was() {
    fn checked(plan: &mut Plan) -> &mut CheckedMigration {
        match plan.migrations.last_mut() {
            Some(Migration::Checked(migration)) => migration,
            _ => panic!("version 3 is a checked migration"),
        }
    }
    fn messages(migration: &mut CheckedMigration) -> &mut Pair {
        let mut pairs = migration.pairs.iter_mut();
        pairs
            .find(|pair| pair.old == "messages")
            .expect("the messages")
    }
    let dir = temp_dir("v1_1_0-broken");
    let path = v1_1_0::copy_fixture(dir.path(), "v1_1_0.sqlite");
    let before = std::fs::read(&path).expect("read the file");
    let mut broken = kkt_rules::plan();
    messages(checked(&mut broken)).copy = |c| {
        (messages(checked(&mut kkt_rules::plan())).copy)(c)?;
        let one = Condition::Eq(col("id"), 1.into());
        assert_eq!(c.delete(&Delete::new("messages_v2", one))?, 1);
        Ok(())
    };
    let refused = file(&path)
        .migrate_plans(&[broken])
        .expect_err("a lost row");
    assert!(
        refused
            .to_string()
            .contains("messages_v2: rows are missing"),
        "{refused}"
    );
    assert!(
        std::fs::read(&path).expect("read the file") == before,
        "the file changed"
    );
}

/// The core as a later release may declare it: version 3, and then a
/// version 4 that adds a column to a table version 3 made.
fn a_later_core() -> Plan {
    let mut plan = kkt_rules::plan();
    plan.migrations
        .push(Migration::Ordinary(vec![Step::AddColumn {
            table: "agents_v2",
            column: Column::text("later").default("not set"),
        }]));
    plan
}

/// A product's own tables, beside the core's and referring to one of them.
fn a_products_own() -> Plan {
    let stars = Table::new(
        "stars",
        vec![
            Column::int("message_id").references("messages_v2", "id"),
            Column::text("why"),
        ],
        vec!["message_id"],
    );
    Plan {
        name: "product",
        migrations: vec![Migration::Ordinary(vec![Step::AddTable(stars)])],
    }
}

/// Upgrades a 1.1.0 database, which says `was`, with `migrate` to the later
/// core and the product's tables, and checks both. It stops at version 3
/// on the way if `stop` says so, as an install that ran 2.0 did.
async fn a_later_upgrade_applies(
    migrate: impl Fn(&[Plan]) -> Result<Vec<Upgrade>, DbError>,
    open: impl Fn(&[Plan]) -> Result<Arc<dyn Backend>, DbError>,
    was: Vec<Vec<Vec<Value>>>,
    stop: bool,
) {
    let mut from = 2;
    if stop {
        migrate(&[kkt_rules::plan()]).expect("version 3");
        from = 3;
    }
    let plans = [a_later_core(), a_products_own()];
    let applied = migrate(&plans).expect("version 4");
    let applied: Vec<_> = applied.iter().map(|u| (u.set, u.from, u.to)).collect();
    assert_eq!(applied, [(plans[0].name, from, 4), ("product", 0, 1)]);
    assert_eq!(migrate(&plans).expect("again"), []);

    let db = open(&plans).expect("nothing is pending");
    holds(&*db, was, V1_1_0).await;
    for row in read(&*db, "agents_v2", vec![col("later")], vec![]).await {
        assert_eq!(row, ["not set".into()]);
    }
    let star = |message: i64| {
        let star = Insert::new("stars")
            .value("message_id", message)
            .value("why", "good");
        BackendExt::write(&*db, move |c| c.insert(&star).map(drop))
    };
    let first = read(&*db, "messages_v2", vec![col("id")], vec![col("id")]).await;
    let Value::Int(first) = first[0][0] else {
        panic!("a message's key is an integer");
    };
    star(first).await.expect("a star on a message");
    let none = star(1_000_000).await.expect_err("a star on no message");
    assert!(
        matches!(
            none,
            DbError::Constraint {
                kind: ConstraintKind::Reference,
                ..
            }
        ),
        "{none}"
    );
}

#[tokio::test]
async fn a_later_version_and_a_products_tables_apply_after_version_3() {
    for stop in [true, false] {
        let places: [Box<dyn CheckedPlace>; 2] = [
            Box::new(FastPlace::new().expect("a fast database")),
            Box::new(MemoryPlace::new()),
        ];
        for place in places {
            let was = said(&*fixture_in(&*place, "v1_1_0-later-in-memory").await).await;
            a_later_upgrade_applies(
                |p| place.migrate_plans(p),
                |p| place.open_plans(p),
                was,
                stop,
            )
            .await;
        }

        let dir = temp_dir("v1_1_0-later");
        let place = file(&v1_1_0::copy_fixture(dir.path(), "later.sqlite"));
        let was = said(&*place.open(&[kkt_rules::schema()]).expect("version 2")).await;
        a_later_upgrade_applies(
            |p| place.migrate_plans(p),
            |p| place.open_plans(p),
            was,
            stop,
        )
        .await;
    }
}
