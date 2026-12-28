//! Version 3 on a database at version 2 that holds rows of every sort, on
//! both of kkt-db's databases in memory: what each row becomes, what the
//! new tables refuse, and that a copy that goes wrong is caught and leaves
//! the database as it was.

use super::super::schema::{plan, schema};
use super::*;
use kkt_api_agent::{OrgId, UserId};
use kkt_db::search::{Excerpt, Search};
use kkt_db::testing::{CheckedPlace, FastPlace, MemoryPlace};
use kkt_db::{
    Backend, BackendExt, ConstraintKind, Delete, Migration, Plan, Schema, Update, Upgrade,
};

const T: &str = "2026-10-23T14:00:00Z";

/// A fresh place on each database.
fn places() -> Vec<Box<dyn CheckedPlace>> {
    vec![
        Box::new(FastPlace::new().expect("a fast database")),
        Box::new(MemoryPlace::new()),
    ]
}

macro_rules! row {
    ($table:expr, $($column:ident = $value:expr),* $(,)?) => {
        Insert::new($table)$(.value(stringify!($column), $value))*
    };
}

async fn write(db: &dyn Backend, rows: Vec<Insert>) -> Result<(), DbError> {
    BackendExt::write(db, move |c| {
        for row in &rows {
            c.insert(row)?;
        }
        Ok(())
    })
    .await
}

/// Every row of `tables`, with every column, by primary key.
async fn rows(db: &dyn Backend, schema: &Schema, table: &'static str) -> Vec<Row> {
    let table = schema.table(table).expect("the table").clone();
    BackendExt::read(db, move |c| {
        let columns: Vec<_> = table.columns.iter().map(|c| c.name).collect();
        let mut select = Select::columns(table.name, &columns);
        for name in &table.primary_key {
            select = select.order(Sort::asc(col(name)));
        }
        c.select(&select)
    })
    .await
    .expect("rows")
}

/// These columns of every row of `table`, ordered by the first.
async fn read(
    db: &dyn Backend,
    table: &'static str,
    columns: &'static [&'static str],
) -> Vec<Vec<Value>> {
    BackendExt::read(db, move |c| {
        c.select(&Select::columns(table, columns).order(Sort::asc(col(columns[0]))))
    })
    .await
    .expect("rows")
    .into_iter()
    .map(Row::into_values)
    .collect()
}

macro_rules! values {
    ($([$($value:expr),* $(,)?]),* $(,)?) => {
        vec![$(vec![$(Value::from($value)),*]),*]
    };
}

const NONE: Option<i64> = None;

/// A database at version 2 with rows of every sort. `zoe` is older than
/// `amy`, so the order of IDs is not that of names. The newest message (6)
/// and the newest membership (4) have been deleted.
async fn populated(place: &dyn CheckedPlace) -> std::sync::Arc<dyn Backend> {
    let db = place.open(&[schema()]).expect("version 2");
    let run = || {
        row!(
            "server_runs",
            started_at = T,
            version = "1.1.0",
            git_commit = "abc",
            settings = "",
            instructions_sha256 = "00",
        )
    };
    let version = |lane: &str, version: i64, text: &str| {
        row!(
            "lane_versions",
            lane = lane,
            version = version,
            description = "d",
            text = text,
            saved_at = T,
            run_id = 1,
            source_folder = "lanes",
        )
    };
    let member = |channel: &str, agent: &str| {
        row!(
            "memberships",
            channel_id = channel,
            agent = agent,
            joined_at = T
        )
    };
    let message = |channel: &str, agent: &str, body: &str| {
        row!(
            "messages",
            channel_id = channel,
            agent = agent,
            body = body,
            created_at = T,
            run_id = 2,
        )
    };
    let entry = |agent: &str, name: &str, run: Option<i64>| {
        row!(
            "memory_entries",
            agent = agent,
            name = name,
            text = "kept",
            saved_at = T,
            run_id = run,
        )
    };
    write(
        &*db,
        vec![
            run(),
            run(),
            row!("lanes", name = "review", created_at = T, run_id = 1),
            row!(
                "lanes",
                name = "build",
                created_at = T,
                run_id = 1,
                retired_at = T,
                retired_by_admin = "admin-sentinel",
                retired_run_id = 2,
            ),
            version("review", 1, "first"),
            version("review", 2, "second"),
            version("build", 1, "only"),
            row!(
                "agents",
                name = "zoe",
                token_hash = vec![1u8],
                created_at = "2026-01-01T00:00:00Z",
                lane = "review",
                lane_version = 1,
                lane_taken_at = T,
                lane_run_id = 1,
            ),
            row!(
                "agents",
                name = "amy",
                token_hash = vec![2u8],
                recovery_hash = vec![3u8],
                created_at = T,
                last_seen = T,
                run_id = 1,
                revoked_at = T,
                description = "reviews",
                hidden = true,
                client_name = "a client",
                client_version = "1",
                client_recorded_at = T,
                client_run_id = 2,
            ),
            // Gone, and still on a lane that was retired since.
            row!(
                "agents",
                name = "kim",
                token_hash = vec![4u8],
                created_at = "2026-12-01T00:00:00Z",
                revoked_at = T,
                hidden = true,
                lane = "build",
                lane_version = 1,
                lane_taken_at = T,
                lane_run_id = 1,
            ),
            row!(
                "channels",
                id = "ch_a",
                name = "room",
                purpose = "work",
                is_open = true,
                created_by = "zoe",
                created_at = T,
                note = "read me",
                note_edited_by = "amy",
                note_edited_at = T,
                note_run_id = 2,
                owner = "zoe",
                run_id = 1,
            ),
            row!(
                "channels",
                id = "ch_b",
                name = "room",
                is_open = false,
                created_by = OPERATOR,
                created_at = T,
                hidden = true,
            ),
            member("ch_b", "amy"),
            member("ch_a", "zoe"),
            member("ch_a", "amy"),
            member("ch_b", "zoe"),
            message("ch_a", "zoe", "green lamp"),
            message("ch_b", "amy", "blue lamp"),
            message("ch_a", OPERATOR, "from the operator"),
            message("ch_a", "amy", "deleted"),
            message("ch_a", "amy", "red lamp"),
            message("ch_b", "zoe", "deleted"),
            entry("zoe", "handoff", Some(2)),
            entry("amy", "handoff", None),
            entry("amy", "ideas", Some(1)),
        ],
    )
    .await
    .expect("seed");
    BackendExt::write(&*db, |c| {
        let gone = vec![4.into(), 6.into()];
        c.delete(&Delete::new("messages", Condition::OneOf(col("id"), gone)))?;
        let last = Condition::Eq(col("seq"), 4.into());
        c.delete(&Delete::new("memberships", last)).map(drop)
    })
    .await
    .map_err(|e: DbError| e)
    .expect("deletes");
    db
}

fn to_version_3(from: u32) -> Vec<Upgrade> {
    vec![Upgrade {
        set: "core",
        from,
        to: 3,
    }]
}

#[test]
fn the_migrations_ids_are_the_shared_crates() {
    assert_eq!(MAIN_ORG, OrgId::main().as_str());
    assert_eq!(MAIN_USER, UserId::main().as_str());
}

#[tokio::test]
async fn every_row_moves_to_the_main_org_and_keeps_its_values() {
    for place in places() {
        populated(&*place).await;
        assert_eq!(place.migrate_plans(&[plan()]).unwrap(), to_version_3(2));
        assert_eq!(place.pending_plans(&[plan()]).unwrap(), []);
        let db = place.open_plans(&[plan()]).unwrap();

        assert_eq!(
            read(&*db, "swarms", &["id", "org", "run_id"]).await,
            values![["sw_main", "org_main", 0]]
        );
        assert_eq!(
            read(
                &*db,
                "lanes_v2",
                &[
                    "id",
                    "org",
                    "name",
                    "retired_at",
                    "retired_by_admin",
                    "retired_run_id"
                ]
            )
            .await,
            values![
                [1, "org_main", "build", T, "admin-sentinel", 2],
                [2, "org_main", "review", NONE, NONE, NONE],
            ]
        );
        let versions = read(&*db, "lane_versions_v2", &["text", "lane_id", "version"]).await;
        assert_eq!(
            versions,
            values![["first", 2, 1], ["only", 1, 1], ["second", 2, 2]]
        );
        assert_eq!(
            read(
                &*db,
                "agents_v2",
                &[
                    "id",
                    "org",
                    "swarm",
                    "owner",
                    "name",
                    "token_hash",
                    "recovery_hash",
                    "hidden",
                    "description",
                    "client_run_id",
                    "lane_id",
                    "lane_version",
                ]
            )
            .await,
            values![
                [
                    1,
                    "org_main",
                    "sw_main",
                    "user_main",
                    "zoe",
                    vec![1u8],
                    NONE,
                    false,
                    NONE,
                    NONE,
                    2,
                    1
                ],
                [
                    2,
                    "org_main",
                    "sw_main",
                    "user_main",
                    "amy",
                    vec![2u8],
                    vec![3u8],
                    true,
                    "reviews",
                    2,
                    NONE,
                    NONE
                ],
                [
                    3,
                    "org_main",
                    "sw_main",
                    "user_main",
                    "kim",
                    vec![4u8],
                    NONE,
                    true,
                    NONE,
                    NONE,
                    1,
                    1
                ],
            ]
        );
        assert_eq!(
            read(
                &*db,
                "channels_v2",
                &[
                    "id",
                    "org",
                    "swarm",
                    "is_open",
                    "hidden",
                    "note",
                    "created_by",
                    "note_edited_by",
                    "owner",
                ]
            )
            .await,
            values![
                [
                    "ch_a", "org_main", "sw_main", true, false, "read me", 1, 2, 1
                ],
                [
                    "ch_b", "org_main", "sw_main", false, true, "", NONE, NONE, NONE
                ],
            ]
        );
        assert_eq!(
            read(&*db, "memberships_v2", &["seq", "channel_id", "agent_id"]).await,
            values![[1, "ch_b", 2], [2, "ch_a", 1], [3, "ch_a", 2]]
        );
        assert_eq!(
            read(
                &*db,
                "messages_v2",
                &[
                    "id",
                    "number",
                    "org",
                    "swarm",
                    "channel_id",
                    "agent_id",
                    "body"
                ]
            )
            .await,
            values![
                [1, 1, "org_main", "sw_main", "ch_a", 1, "green lamp"],
                [2, 2, "org_main", "sw_main", "ch_b", 2, "blue lamp"],
                [
                    3,
                    3,
                    "org_main",
                    "sw_main",
                    "ch_a",
                    NONE,
                    "from the operator"
                ],
                [5, 5, "org_main", "sw_main", "ch_a", 2, "red lamp"],
            ]
        );
        let memory = read(&*db, "memory_entries_v2", &["agent_id", "name", "run_id"]).await;
        assert_eq!(memory.len(), 3);
        for entry in values![[1, "handoff", 2], [2, "handoff", NONE], [2, "ideas", 1]] {
            assert!(memory.contains(&entry), "{entry:?}");
        }
        assert_eq!(
            read(&*db, "id_counters", &["name", "next"]).await,
            values![["agent", 4], ["lane", 3]]
        );
    }
}

/// The next message's key and number are the same, one past the highest
/// ever given, though the newest message and membership were deleted.
#[tokio::test]
async fn counters_go_on_past_deleted_rows() {
    for place in places() {
        populated(&*place).await;
        place.migrate_plans(&[plan()]).unwrap();
        let db = place.open_plans(&[plan()]).unwrap();
        assert_eq!(
            read(&*db, "message_numbers", &["swarm", "next"]).await,
            values![["sw_main", 7]]
        );
        let (message, membership) = BackendExt::write(&*db, |c| {
            let message = c.insert(&message("sw_main", "org_main", 7))?;
            let rejoins = row!(
                "memberships_v2",
                channel_id = "ch_b",
                agent_id = 1,
                joined_at = T
            );
            Ok::<_, DbError>((message, c.insert(&rejoins)?))
        })
        .await
        .unwrap();
        assert_eq!((message, membership), (Some(7), Some(5)));
    }
}

#[tokio::test]
async fn a_new_or_empty_database_starts_every_count_at_one() {
    for (place, at_version_2) in places().into_iter().zip([true, false]) {
        let from = if at_version_2 {
            place.open(&[schema()]).unwrap();
            2
        } else {
            0
        };
        assert_eq!(place.migrate_plans(&[plan()]).unwrap(), to_version_3(from));
        let db = place.open_plans(&[plan()]).unwrap();
        assert_eq!(
            read(&*db, "id_counters", &["name", "next"]).await,
            values![["agent", 1], ["lane", 1]]
        );
        assert_eq!(
            read(&*db, "message_numbers", &["swarm", "next"]).await,
            values![["sw_main", 1]]
        );
    }
}

/// The numbers of `org`'s messages that hold `word`, in order.
async fn found(db: &dyn Backend, org: &'static str, word: &'static str) -> Vec<i64> {
    BackendExt::read(db, move |c| {
        let search = Search {
            select: Select::columns("messages_v2", &["number"]).order(Sort::asc(col("number"))),
            terms: vec![word.into()],
            excerpt: Excerpt {
                open: "",
                close: "",
                ellipsis: "",
                words: 8,
            },
        };
        assert!(c.search(&search).is_err(), "a search of every org");
        let hits = c.search_in(&search, &org.into())?;
        hits.iter().map(|hit| hit.row.get(0)).collect()
    })
    .await
    .expect("a search")
}

#[tokio::test]
async fn a_search_finds_the_moved_messages_of_its_own_org_only() {
    for place in places() {
        populated(&*place).await;
        place.migrate_plans(&[plan()]).unwrap();
        let db = place.open_plans(&[plan()]).unwrap();
        assert_eq!(found(&*db, MAIN_ORG, "lamp").await, [1, 2, 5]);
        assert_eq!(found(&*db, MAIN_ORG, "deleted").await, [0i64; 0]);

        let made = |table| row!(table, created_at = T, run_id = 1);
        write(
            &*db,
            vec![
                made("orgs").value("id", "org_other"),
                made("swarms")
                    .value("id", "sw_other")
                    .value("org", "org_other"),
                row!(
                    "channels_v2",
                    id = "ch_other",
                    org = "org_other",
                    swarm = "sw_other",
                    name = "room",
                    is_open = true,
                    created_at = T,
                ),
                // Its swarm's first message, so number 1 there too.
                row!(
                    "messages_v2",
                    channel_id = "ch_other",
                    org = "org_other",
                    swarm = "sw_other",
                    number = 1,
                    body = "a lamp elsewhere",
                    created_at = T,
                ),
            ],
        )
        .await
        .expect("another org's message");
        assert_eq!(found(&*db, MAIN_ORG, "lamp").await, [1, 2, 5]);
        assert_eq!(found(&*db, MAIN_ORG, "elsewhere").await, [0i64; 0]);
        assert_eq!(found(&*db, "org_other", "lamp").await, [1]);
    }
}

/// More rows than a copy or a check holds at a time.
#[tokio::test]
async fn rows_past_the_first_page_move_too() {
    for place in places() {
        let db = populated(&*place).await;
        let more = (0..2 * PAGE).map(|i| {
            row!(
                "messages",
                channel_id = "ch_a",
                agent = "zoe",
                body = format!("more {i}"),
                created_at = T,
            )
        });
        write(&*db, more.collect()).await.unwrap();
        place.migrate_plans(&[plan()]).unwrap();
        let db = place.open_plans(&[plan()]).unwrap();
        let moved = read(&*db, "messages_v2", &["id", "number", "body"]).await;
        assert_eq!(moved.len(), 4 + 2 * PAGE);
        let last = 6 + 2 * PAGE as i64;
        let body = format!("more {}", 2 * PAGE - 1);
        assert_eq!(moved.last(), values![[last, last, body]].first());
    }
}

fn message(swarm: &str, org: &str, number: i64) -> Insert {
    row!(
        "messages_v2",
        channel_id = "ch_a",
        swarm = swarm,
        org = org,
        number = number,
        body = "new",
        created_at = T,
    )
}

#[tokio::test]
async fn the_new_tables_refuse_rows_that_mix_orgs() {
    for place in places() {
        populated(&*place).await;
        place.migrate_plans(&[plan()]).unwrap();
        let db = place.open_plans(&[plan()]).unwrap();
        let agent = |name: &str, id: i64, org: &str, owner: &str| {
            row!(
                "agents_v2",
                id = id,
                org = org,
                swarm = "sw_other",
                owner = owner,
                name = name,
                token_hash = vec![id as u8 + 9],
                created_at = T,
            )
        };
        let user =
            |id: &str, org: &str| row!("users", id = id, org = org, created_at = T, run_id = 1);
        write(
            &*db,
            vec![
                row!("orgs", id = "org_other", created_at = T, run_id = 1),
                user("user_other", "org_other"),
                row!(
                    "swarms",
                    id = "sw_other",
                    org = "org_other",
                    created_at = T,
                    run_id = 1,
                ),
                // Each org has its own handles and lane names.
                agent("zoe", 4, "org_other", "user_other"),
                row!(
                    "lanes_v2",
                    id = 3,
                    org = "org_other",
                    name = "review",
                    created_at = T,
                    run_id = 1,
                ),
            ],
        )
        .await
        .expect("another org");

        let change = |user: &str| {
            row!(
                "change_log",
                at = T,
                run_id = 1,
                user = user,
                surface = "page",
                kind = "made",
                subject = "room",
            )
        };
        let channel = |org: &str| {
            row!(
                "channels_v2",
                id = "ch_c",
                org = org,
                swarm = "sw_other",
                name = "room",
                is_open = true,
                created_at = T,
            )
        };
        for (what, row, kind) in [
            (
                "an avatar outside its swarm's org",
                agent("new", 5, "org_main", "user_main"),
                ConstraintKind::Reference,
            ),
            (
                "an owner in another org",
                agent("new", 5, "org_other", "user_main"),
                ConstraintKind::Reference,
            ),
            (
                "a lane of another org",
                agent("new", 5, "org_other", "user_other").value("lane_id", 2),
                ConstraintKind::Reference,
            ),
            (
                "a channel outside its swarm's org",
                channel("org_main"),
                ConstraintKind::Reference,
            ),
            (
                "a channel made by another org's avatar",
                channel("org_other").value("created_by", 1),
                ConstraintKind::Reference,
            ),
            (
                "a note edited by another org's avatar",
                channel("org_other").value("note_edited_by", 1),
                ConstraintKind::Reference,
            ),
            (
                "a channel owned by another org's avatar",
                channel("org_other").value("owner", 1),
                ConstraintKind::Reference,
            ),
            (
                "a message from another org's avatar",
                message("sw_main", "org_main", 7).value("agent_id", 4),
                ConstraintKind::Reference,
            ),
            (
                "a message outside its channel's swarm",
                message("sw_other", "org_main", 7),
                ConstraintKind::Reference,
            ),
            (
                "a message outside its channel's org",
                message("sw_main", "org_other", 7),
                ConstraintKind::Reference,
            ),
            (
                "a change in another org's swarm",
                change("user_other")
                    .value("org", "org_main")
                    .value("swarm", "sw_other"),
                ConstraintKind::Reference,
            ),
            (
                "a change in a swarm, with no org",
                change("user_other").value("swarm", "sw_other"),
                ConstraintKind::Reference,
            ),
            (
                "a number given twice in a swarm",
                message("sw_main", "org_main", 5),
                ConstraintKind::Unique,
            ),
        ] {
            let table = row.table;
            let before = read(&*db, table, &["id"]).await;
            match write(&*db, vec![row]).await {
                Err(DbError::Constraint { kind: found, .. }) if found == kind => {}
                other => panic!("{what}: {other:?}"),
            }
            assert_eq!(read(&*db, table, &["id"]).await, before, "{what}");
        }
        // Rows like these are taken when what they name is in their own org.
        let channel = channel("org_other").value("created_by", 4);
        let agent = agent("new", 5, "org_other", "user_other").value("lane_id", 3);
        let message = message("sw_main", "org_main", 7).value("agent_id", 1);
        write(
            &*db,
            vec![
                channel.value("note_edited_by", 4).value("owner", 4),
                agent,
                message,
                // Who acted may be of another org than what they acted on.
                change("user_main")
                    .value("org", "org_other")
                    .value("swarm", "sw_other"),
                change("user_main").value("org", "org_other"),
                change("user_main"),
            ],
        )
        .await
        .expect("rows that agree on their org");
    }
}

type Copy = fn(&Connection) -> Result<(), DbError>;

fn set(
    c: &Connection,
    table: &'static str,
    column: &'static str,
    value: impl Into<Value>,
) -> Result<(), DbError> {
    let changed = c.update(&Update::new(table, Condition::True).set(column, value))?;
    assert!(changed > 0, "the test's own change to {table}");
    Ok(())
}

fn lose(
    c: &Connection,
    table: &'static str,
    column: &'static str,
    value: impl Into<Value>,
) -> Result<(), DbError> {
    let lost = c.delete(&Delete::new(
        table,
        Condition::Eq(col(column), value.into()),
    ))?;
    assert_eq!(lost, 1, "the test's own loss from {table}");
    Ok(())
}

/// Version 3 with the main org and user made by `run`.
fn made_by(run: Copy) -> Plan {
    let mut plan = plan();
    let Some(Migration::Checked(migration)) = plan.migrations.last_mut() else {
        panic!("version 3 is a checked migration");
    };
    for step in &mut migration.steps {
        if let Step::Fill { run: fill, .. } = step {
            *fill = run;
        }
    }
    plan
}

/// The main org and user, made at `times` and in `runs`.
fn make(c: &Connection, times: [&str; 2], runs: [i64; 2]) -> Result<(), DbError> {
    let made = |table, id, i: usize| row!(table, id = id, created_at = times[i], run_id = runs[i]);
    c.insert(&made("orgs", MAIN_ORG, 0))?;
    c.insert(&made("users", MAIN_USER, 1).value("org", MAIN_ORG))?;
    Ok(())
}

#[tokio::test]
async fn the_main_org_and_user_must_be_made_exactly_as_stated() {
    let cases: [(Copy, &str); 4] = [
        (|c| make(c, [T, MADE.0], [0, 0]), "orgs: not the main org"),
        (|c| make(c, [MADE.0; 2], [1, 0]), "orgs: not the main org"),
        (|c| make(c, [MADE.0, T], [0, 0]), "users: not the main user"),
        (|c| make(c, [MADE.0; 2], [0, 1]), "users: not the main user"),
    ];
    for (i, (run, expected)) in cases.into_iter().enumerate() {
        for place in places() {
            populated(&*place).await;
            let refused = place.migrate_plans(&[made_by(run)]).expect_err(expected);
            assert!(refused.to_string().contains(expected), "{i}: {refused}");
            assert_eq!(place.pending_plans(&[plan()]).unwrap(), to_version_3(2));
        }
    }
    for place in places() {
        populated(&*place).await;
        let as_stated = made_by(|c| make(c, [MADE.0; 2], [MADE.1; 2]));
        assert_eq!(place.migrate_plans(&[as_stated]), Ok(to_version_3(2)));
    }
}

/// The copy and the check both ask this. A counter at the highest integer
/// is refused, where adding one would panic or wrap round.
#[test]
fn a_database_with_no_message_number_left_is_refused() {
    assert_eq!(number_after(0), Ok(1));
    assert_eq!(number_after(i64::MAX - 1), Ok(i64::MAX));
    let refused = number_after(i64::MAX).expect_err("no number is left");
    assert!(
        refused.to_string().contains("no number is left"),
        "{refused}"
    );
}

/// Each way a copy can go wrong: the old table whose copy it is, the copy,
/// and what the error must say.
fn broken_copies() -> Vec<(&'static str, Copy, &'static str)> {
    vec![
        (
            "lanes",
            |c| copy_lanes(c).and_then(|()| set(c, "lanes_v2", "retired_at", T)),
            "\"retired_at\"",
        ),
        (
            "lanes",
            |c| copy_lanes(c).and_then(|()| set(c, "id_counters", "next", 2)),
            "id_counters: not one past",
        ),
        (
            "lanes",
            |c| {
                c.insert(&row!("orgs", id = "org_x", created_at = T, run_id = 0,))?;
                copy_lanes(c)
            },
            "orgs: not the main org alone",
        ),
        (
            "lanes",
            |c| {
                c.insert(&row!("id_counters", name = "other", next = 1))?;
                copy_lanes(c)
            },
            "id_counters: not one past",
        ),
        (
            "lane_versions",
            |_| Ok(()),
            "lane_versions_v2: rows are missing",
        ),
        (
            "agents",
            |c| copy_agents(c).and_then(|()| set(c, "agents_v2", "lane_id", 1)),
            "lane_id",
        ),
        (
            "agents",
            |c| copy_agents(c).and_then(|()| set(c, "agents_v2", "hidden", false)),
            "\"hidden\"",
        ),
        (
            "agents",
            |c| copy_agents(c).and_then(|()| set(c, "agents_v2", "token_hash", Value::Null)),
            "\"token_hash\"",
        ),
        (
            // One avatar's alone, the others' as they were.
            "agents",
            |c| {
                copy_agents(c)?;
                let one = Condition::Eq(col("id"), 2.into());
                let blanked = Update::new("agents_v2", one).set("token_hash", Vec::<u8>::new());
                assert_eq!(c.update(&blanked)?, 1);
                Ok(())
            },
            "\"token_hash\"",
        ),
        (
            "channels",
            |c| copy_channels(c).and_then(|()| set(c, "channels_v2", "owner", 1)),
            "owner",
        ),
        (
            "channels",
            |c| copy_channels(c).and_then(|()| set(c, "channels_v2", "created_by", 1)),
            "created_by",
        ),
        (
            "memberships",
            |c| copy_memberships(c).and_then(|()| lose(c, "memberships_v2", "seq", 2)),
            "memberships_v2: rows are missing",
        ),
        (
            "messages",
            |c| copy_messages(c).and_then(|()| lose(c, "messages_v2", "id", 5)),
            "messages_v2: rows are missing",
        ),
        (
            "messages",
            |c| copy_messages(c).and_then(|()| set(c, "messages_v2", "agent_id", 1)),
            "agent_id",
        ),
        (
            "messages",
            |c| copy_messages(c).and_then(|()| set(c, "messages_v2", "body", "other")),
            "\"body\"",
        ),
        (
            // One past the newest message left: a deleted one's number.
            "messages",
            |c| copy_messages(c).and_then(|()| set(c, "message_numbers", "next", 6)),
            "message_numbers: a swarm's next number",
        ),
        (
            "memory_entries",
            |c| copy_memory(c).and_then(|()| lose(c, "memory_entries_v2", "name", "ideas")),
            "memory_entries_v2: rows are missing",
        ),
        (
            "memory_entries",
            |c| copy_memory(c).and_then(|()| set(c, "memory_entries_v2", "text", "other")),
            "\"text\"",
        ),
    ]
}

#[tokio::test]
async fn a_copy_that_goes_wrong_is_caught_and_changes_nothing() {
    let before = Schema::latest(&[schema()]).unwrap();
    for (old, copy, expected) in broken_copies() {
        for place in places() {
            let db = populated(&*place).await;
            let mut was = Vec::new();
            for table in before.tables() {
                was.push(rows(&*db, &before, table.name).await);
            }

            let mut broken = plan();
            let Some(Migration::Checked(migration)) = broken.migrations.last_mut() else {
                panic!("version 3 is a checked migration");
            };
            let pair = migration.pairs.iter_mut().find(|pair| pair.old == old);
            pair.expect("the pair").copy = copy;

            let refused = place.migrate_plans(&[broken]).expect_err(expected);
            assert!(
                refused.to_string().contains(expected),
                "{expected}: {refused}"
            );

            assert_eq!(place.pending_plans(&[plan()]).unwrap(), to_version_3(2));
            let db = place.open(&[schema()]).unwrap();
            for (table, was) in before.tables().iter().zip(was) {
                assert_eq!(rows(&*db, &before, table.name).await, was, "{}", table.name);
            }
        }
    }
}

/// A change made outside any server run is recorded with no run, and one
/// that names a run names one there is.
#[tokio::test]
async fn a_change_is_logged_with_its_run_or_with_none() {
    for place in places() {
        let db = place.open_plans(&[plan()]).expect("version 3");
        let logged = |run: Option<i64>| {
            row!(
                "change_log",
                at = T,
                run_id = run,
                surface = "command-line",
                kind = "revoke",
                subject = "someone"
            )
        };
        write(&*db, vec![logged(None)]).await.expect("no run");
        let refused = write(&*db, vec![logged(Some(7))]).await;
        assert!(
            matches!(
                refused,
                Err(DbError::Constraint {
                    kind: ConstraintKind::Reference,
                    ..
                })
            ),
            "{refused:?}"
        );
    }
}

#[tokio::test]
async fn later_migrations_and_a_products_own_tables_build_on_version_3() {
    for place in places() {
        populated(&*place).await;
        place.migrate_plans(&[plan()]).unwrap();
        let mut core = plan();
        core.migrations
            .push(Migration::Ordinary(vec![Step::AddColumn {
                table: "agents_v2",
                column: Column::text("later").nullable(),
            }]));
        let product = Plan {
            name: "product",
            migrations: vec![Migration::Ordinary(vec![Step::AddTable(Table::new(
                "stars",
                vec![Column::int("message").references("messages_v2", "id")],
                vec!["message"],
            ))])],
        };
        let plans = [core, product];
        assert_eq!(place.migrate_plans(&plans).unwrap().len(), 2);
        let db = place.open_plans(&plans).unwrap();
        write(&*db, vec![row!("stars", message = 5)]).await.unwrap();
        let refused = write(&*db, vec![row!("stars", message = 4)]).await;
        assert!(refused.is_err(), "message 4 was deleted");
    }
}
