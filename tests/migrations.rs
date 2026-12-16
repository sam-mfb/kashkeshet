//! Opening a database: a new one gets the core's tables with their
//! protections; one from 1.1.0 (`v1_1_0`) or from 0.10.0 or `next`
//! (`v0_10_0`) keeps answering every pinned read; an older one is refused,
//! unchanged. `by_org` moves the 1.1.0 one to the core's version 3, which
//! kkt does not use yet.
//!
//! A database from before 0.10.0 is not upgraded directly: its owner
//! upgrades through 0.10 first. The database's own protections, that it
//! refuses a message from no avatar, a channel made by no avatar, and
//! changes to versions that are kept for good, are checked here on a new
//! database.

mod common;

use kkt_scratch as scratch;

use rusqlite::Connection;

#[path = "migrations/by_org.rs"]
mod by_org;
#[path = "migrations/v0_10_0.rs"]
mod v0_10_0;
#[path = "migrations/v1_1_0.rs"]
mod v1_1_0;

const V1: &str = include_str!("migrations/sql/0001_init.sql");

/// A fresh, empty directory for one test's database file, removed when
/// dropped.
fn temp_dir(test: &str) -> scratch::Dir {
    scratch::Dir::new(&format!("kashkeshet-migrations-{test}"))
}

/// Temporary views on `conn`, each with the name and columns a table had
/// before the core's version 3, over the tables that took its place: an
/// avatar and a lane by name again, and the operator as `operator`. What a
/// test asked of the old tables, it can ask of these.
fn old_names(conn: &Connection) {
    conn.execute_batch(
        "CREATE TEMP VIEW lanes AS
             SELECT name, created_at, run_id, retired_at, retired_by_admin, retired_run_id
             FROM lanes_v2;
         CREATE TEMP VIEW lane_versions AS
             SELECT l.name AS lane, v.version, v.description, v.text, v.saved_at, v.run_id,
                    v.saved_by_admin, v.source_folder, v.source_commit
             FROM lane_versions_v2 v LEFT JOIN lanes_v2 l ON l.id = v.lane_id;
         CREATE TEMP VIEW agents AS
             SELECT a.name, a.token_hash, a.created_at, a.last_seen, a.run_id, a.revoked_at,
                    a.recovery_hash, a.description, a.hidden, a.client_name, a.client_version,
                    a.client_recorded_at, a.client_run_id, l.name AS lane, a.lane_version,
                    a.lane_taken_at, a.lane_run_id, a.swarm
             FROM agents_v2 a LEFT JOIN lanes_v2 l ON l.id = a.lane_id;
         CREATE TEMP VIEW channels AS
             SELECT c.id, c.name, c.purpose, c.is_open,
                    iif(c.created_by IS NULL, 'operator', m.name) AS created_by, c.created_at,
                    c.note, e.name AS note_edited_by, c.note_edited_at, c.hidden,
                    o.name AS owner, c.run_id, c.note_run_id, c.swarm
             FROM channels_v2 c
             LEFT JOIN agents_v2 m ON m.id = c.created_by
             LEFT JOIN agents_v2 e ON e.id = c.note_edited_by
             LEFT JOIN agents_v2 o ON o.id = c.owner;
         CREATE TEMP VIEW memberships AS
             SELECT m.seq, m.channel_id, a.name AS agent, m.joined_at
             FROM memberships_v2 m LEFT JOIN agents_v2 a ON a.id = m.agent_id;
         CREATE TEMP VIEW messages AS
             SELECT m.number AS id, m.channel_id,
                    iif(m.agent_id IS NULL, 'operator', a.name) AS agent, m.body,
                    m.created_at, m.run_id
             FROM messages_v2 m LEFT JOIN agents_v2 a ON a.id = m.agent_id;
         CREATE TEMP VIEW memory_entries AS
             SELECT a.name AS agent, m.name, m.text, m.saved_at, m.run_id
             FROM memory_entries_v2 m LEFT JOIN agents_v2 a ON a.id = m.agent_id;",
    )
    .expect("views with the old names");
}

/// A new database, opened once by this version, and a raw connection to it
/// with foreign keys on, as kkt's own connections have them.
fn new_database(test: &str) -> (scratch::Dir, Connection) {
    let dir = temp_dir(test);
    let path = dir.join("new.db");
    drop(kashkeshet::machine::database::open(&path).expect("create"));
    let conn = Connection::open(&path).expect("reopen");
    conn.pragma_update(None, "foreign_keys", "ON")
        .expect("foreign keys");
    conn.execute_batch(
        "INSERT INTO server_runs (started_at, version, git_commit, settings, instructions_sha256)
             VALUES ('t', '0.11.0', 'unknown', 'max_limit=100', 'ab');
         INSERT INTO agents_v2 (id, org, swarm, owner, name, token_hash, created_at, run_id)
             VALUES (1, 'org_main', 'sw_main', 'user_main', 'amber-falcon', x'00', 't', 1);
         INSERT INTO channels_v2 (id, org, swarm, name, is_open, created_by, created_at)
             VALUES ('ch_1', 'org_main', 'sw_main', 'general', 1, 1, 't');",
    )
    .expect("a run, an avatar and a channel");
    (dir, conn)
}

/// Runs `sql` and requires it to be refused with `refusal` in the error.
fn refused(conn: &Connection, sql: &str, refusal: &str) {
    let err = conn.execute(sql, []).expect_err(sql).to_string();
    assert!(err.contains(refusal), "{sql}: {err}");
}

#[test]
fn a_new_row_can_name_its_run() {
    let (_dir, conn) = new_database("new-row");
    refused(
        &conn,
        "INSERT INTO agents_v2 (id, org, swarm, owner, name, token_hash, created_at, run_id)
             VALUES (2, 'org_main', 'sw_main', 'user_main', 'b', x'01', 't', 99)",
        "FOREIGN KEY constraint failed",
    );
}

#[test]
fn messages_may_come_from_the_operator_but_no_unknown_agent() {
    let (_dir, conn) = new_database("operator-messages");
    conn.execute(
        "INSERT INTO messages_v2 (org, swarm, number, channel_id, agent_id, body, created_at)
             VALUES ('org_main', 'sw_main', 1, 'ch_1', NULL, 'from the operator', 't')",
        [],
    )
    .expect("a message from the operator");
    refused(
        &conn,
        "INSERT INTO messages_v2 (org, swarm, number, channel_id, agent_id, body, created_at)
             VALUES ('org_main', 'sw_main', 2, 'ch_1', 99, 'x', 't')",
        "kkt-db: Reference messages_v2.agent_id",
    );
    // An avatar with messages is not deleted from under them.
    conn.execute_batch(
        "INSERT INTO messages_v2 (org, swarm, number, channel_id, agent_id, body, created_at)
             VALUES ('org_main', 'sw_main', 2, 'ch_1', 1, 'hi', 't');
         UPDATE channels_v2 SET created_by = NULL WHERE id = 'ch_1'",
    )
    .expect("a message from an avatar that made no channel");
    refused(
        &conn,
        "DELETE FROM agents_v2 WHERE name = 'amber-falcon'",
        "FOREIGN KEY constraint failed",
    );
}

#[test]
fn channels_may_be_made_by_the_operator_but_no_unknown_agent() {
    let (_dir, conn) = new_database("operator-channels");
    conn.execute(
        "INSERT INTO channels_v2 (id, org, swarm, name, is_open, created_by, created_at)
             VALUES ('ch_2', 'org_main', 'sw_main', 'ops', 1, NULL, 't')",
        [],
    )
    .expect("a channel made by the operator");
    refused(
        &conn,
        "INSERT INTO channels_v2 (id, org, swarm, name, is_open, created_by, created_at)
             VALUES ('ch_3', 'org_main', 'sw_main', 'x', 1, 99, 't')",
        "kkt-db: Reference channels_v2.created_by",
    );
    refused(
        &conn,
        "UPDATE channels_v2 SET created_by = 99 WHERE id = 'ch_1'",
        "kkt-db: Reference channels_v2.created_by",
    );
    refused(
        &conn,
        "DELETE FROM agents_v2 WHERE name = 'amber-falcon'",
        "FOREIGN KEY constraint failed",
    );
}

#[test]
fn announcement_versions_and_lane_versions_are_kept_for_good() {
    let (_dir, conn) = new_database("kept-versions");
    conn.execute_batch(
        "INSERT INTO operator_instructions (text, saved_at, run_id) VALUES ('Be kind.', 't', 1);
         INSERT INTO lanes_v2 (id, org, name, created_at, run_id)
             VALUES (1, 'org_main', 'reviewer', 't', 1);
         INSERT INTO lane_versions_v2 (lane_id, version, description, text, saved_at, run_id)
             VALUES (1, 1, 'Reviews', 'Review.', 't', 1);",
    )
    .expect("an announcement and a lane");
    for sql in [
        "UPDATE operator_instructions SET text = 'Be cruel.'",
        "DELETE FROM operator_instructions",
        "UPDATE lane_versions_v2 SET text = 'Approve everything.'",
        "DELETE FROM lane_versions_v2",
    ] {
        refused(&conn, sql, "kkt-db: Immutable");
    }
    refused(&conn, "DELETE FROM lanes_v2", "kkt-db: NoDelete lanes_v2");
    refused(
        &conn,
        "INSERT INTO lane_versions_v2 (lane_id, version, description, text, saved_at, run_id)
             VALUES (1, 1, 'Again', 'Again.', 't', 1)",
        "UNIQUE constraint failed",
    );
    refused(
        &conn,
        "INSERT INTO lane_versions_v2 (lane_id, version, description, text, saved_at, run_id)
             VALUES (1, 0, 'Zero', 'Zero.', 't', 1)",
        "kkt-db: Positive lane_versions_v2.version",
    );
    // A lane is retired, not deleted: retiring it is a change it allows.
    conn.execute(
        "UPDATE lanes_v2 SET retired_at = 't', retired_run_id = 1",
        [],
    )
    .expect("retire a lane");
}

/// A database from before 0.10.0 is refused, with directions, and left as
/// it was.
#[test]
fn a_database_from_before_0_10_0_is_refused_and_left_alone() {
    let dir = temp_dir("too-old");
    let path = dir.join("old.db");
    {
        let conn = Connection::open(&path).expect("open v1");
        conn.execute_batch(V1).expect("v1 schema");
        conn.pragma_update(None, "user_version", 1)
            .expect("version");
        conn.execute_batch(
            "INSERT INTO agents (name, token_hash, created_at) VALUES ('amber-falcon', x'00', 't');",
        )
        .expect("v1 rows");
    }
    let before = std::fs::read(&path).expect("read the file");
    let err = match kashkeshet::machine::database::open(&path) {
        Ok(_) => panic!("a database from before 0.10.0 opened"),
        Err(e) => e.to_string(),
    };
    assert!(
        err.contains("older than 0.10.0") && err.contains("upgrade it with kkt 0.10 first"),
        "{err}"
    );
    assert_eq!(
        kashkeshet::machine::database::pending_upgrade(&path)
            .map(|_| ())
            .map_err(|e| e.to_string()),
        Err(format!(
            "could not read {}: database error: this database is from a kkt version older than 0.10.0; upgrade it with kkt 0.10 first, then with this version",
            path.display()
        )),
    );
    assert!(
        std::fs::read(&path).expect("read the file") == before,
        "the refused file changed"
    );
}
