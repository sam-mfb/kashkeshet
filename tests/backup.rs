//! `kkt backup`, and the backup `kkt serve` makes before upgrading a
//! database: run with the real binary on databases in their own home
//! directories.

#[path = "common/home.rs"]
mod home;
use common::serving;
use home::OwnHome;
use kkt_scratch as scratch;
use serving::start;

mod common;

use rmcp::model::CallToolRequestParams;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;

const KKT: &str = env!("CARGO_BIN_EXE_kkt");
const TIMEOUT: Duration = Duration::from_secs(20);
const V1: &str = include_str!("migrations/sql/0001_init.sql");

/// An empty home, removed when dropped; a test declares it before the `kkt`
/// processes that use it.
fn temp_home(name: &str) -> scratch::Dir {
    scratch::Dir::new(&format!("kashkeshet-backup-{name}"))
}

/// `kkt` with `args`, with `home` as its only home directory.
fn kkt(home: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(KKT);
    command.args(args).own_home(home).kill_on_drop(true);
    command
}

/// Runs `command` to the end: whether it succeeded, and what it printed.
#[expect(
    clippy::disallowed_methods,
    reason = "kkt runs as a real process; this bounds the real wait so a hang fails the test"
)]
async fn finish(mut command: Command) -> (bool, String) {
    let out = tokio::time::timeout(TIMEOUT, command.output())
        .await
        .expect("kkt did not finish in time")
        .expect("run kkt");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

async fn ok(client: &common::Client, tool: &str, args: Value) -> String {
    let mut params = CallToolRequestParams::new(tool.to_string());
    if let Value::Object(map) = args {
        params = params.with_arguments(map);
    }
    let result = client.call_tool(params).await.expect("call_tool");
    let text = result
        .content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(result.is_error != Some(true), "{tool} failed: {text}");
    text
}

/// The value after `key: ` in a text response.
fn field(text: &str, key: &str) -> String {
    text.lines()
        .find_map(|l| l.strip_prefix(&format!("{key}: ")))
        .unwrap_or_else(|| panic!("no {key} in {text}"))
        .to_string()
}

/// The backup folders in `folder`, oldest first.
fn backups_in(folder: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(folder)
        .expect("list backups")
        .map(|e| e.expect("entry").path())
        .filter(|p| p.is_dir())
        .collect();
    found.sort();
    found
}

/// How many messages `db` holds and the highest ID, from the table it has:
/// a backup made before an upgrade has the old one.
fn messages_in(db: &Path) -> (i64, i64) {
    let conn = Connection::open(db).expect("open copy");
    let upgraded: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'messages_v2')",
            [],
            |r| r.get(0),
        )
        .expect("the tables");
    conn.query_row(
        if upgraded {
            "SELECT count(*), coalesce(max(number), 0) FROM messages_v2"
        } else {
            "SELECT count(*), coalesce(max(id), 0) FROM messages"
        },
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .expect("count messages")
}

fn schema_version(db: &Path) -> i64 {
    Connection::open(db)
        .expect("open")
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .expect("user_version")
}

#[tokio::test]
async fn backups_taken_while_agents_write_restore_to_a_working_server() {
    const MESSAGES: usize = 600;
    let home = temp_home("live");
    let config_dir = home.join(".config/kkt");
    std::fs::create_dir_all(&config_dir).expect("config dir");
    std::fs::write(
        config_dir.join("config.toml"),
        "no_access_key = true\nsends_per_minute = 100000\n",
    )
    .expect("config file");
    let mut server = start(kkt(&home, &["serve"])).await;

    let client = common::connect_new_at(&server.base()).await;
    let token = field(&ok(&client, "register", json!({})).await, "token");
    let created = ok(
        &client,
        "create_channel",
        json!({"token": token, "name": "busy", "open": true, "format": "json"}),
    )
    .await;
    let channel: Value = serde_json::from_str(&created).expect("json");
    let channel_id = channel["id"].as_str().expect("channel id").to_string();
    let sender = tokio::spawn({
        let (token, channel_id) = (token.clone(), channel_id.clone());
        async move {
            for i in 0..MESSAGES {
                ok(
                    &client,
                    "send",
                    json!({"token": token, "channel_id": channel_id, "body": format!("m{i}")}),
                )
                .await;
            }
        }
    });
    let folder = home.join("backups");
    let folder_arg = folder.display().to_string();
    let mut taken = 0;
    while !sender.is_finished() || taken == 0 {
        let (success, text) = finish(kkt(&home, &["backup", &folder_arg])).await;
        assert!(success, "{text}");
        assert!(text.contains("config file"), "{text}");
        assert!(text.contains("no access key"), "{text}");
        taken += 1;
    }
    sender.await.expect("sender");
    server.child.kill().await.expect("stop kkt");

    let backups = backups_in(&folder);
    assert_eq!(backups.len(), taken);
    let counts: Vec<i64> = backups
        .iter()
        .map(|backup| {
            assert!(backup.join("config.toml").exists());
            assert!(!backup.join("access-key").exists());
            let (count, highest) = messages_in(&backup.join("kashkeshet.db"));
            // Each message is its own transaction: a consistent copy holds
            // the first n and nothing else.
            assert_eq!(count, highest);
            count
        })
        .collect();
    assert!(
        counts.iter().any(|&n| n > 0 && n < MESSAGES as i64),
        "no backup was taken while messages were being sent: {counts:?}"
    );

    // Restore the backup taken mid-stream: copy its database into place and
    // start a server on it.
    let partial = backups
        .iter()
        .find(|b| {
            let (n, _) = messages_in(&b.join("kashkeshet.db"));
            n > 0 && n < MESSAGES as i64
        })
        .expect("a mid-stream backup");
    let restored_home = temp_home("restored");
    let restored = restored_home.join("kashkeshet.db");
    std::fs::copy(partial.join("kashkeshet.db"), &restored).expect("restore");
    let restored_arg = restored.display().to_string();
    let mut server = start(kkt(
        &restored_home,
        &["serve", "--db", &restored_arg, "--no-access-key"],
    ))
    .await;
    let client = common::connect_new_at(&server.base()).await;
    let token = field(&ok(&client, "register", json!({})).await, "token");
    ok(
        &client,
        "join_channel",
        json!({"token": token, "channel_id": channel_id}),
    )
    .await;
    ok(
        &client,
        "send",
        json!({"token": token, "channel_id": channel_id, "body": "after the restore"}),
    )
    .await;
    let read = ok(
        &client,
        "read",
        json!({"token": token, "channel_id": channel_id, "after_id": 0, "limit": 100}),
    )
    .await;
    assert!(read.contains("m0"), "{read}");
    server.child.kill().await.expect("stop kkt");
}

/// A home whose server has three messages, then stopped: its database
/// path, with the messages in it. The config names the database beside
/// it, so the path is the same on every platform.
async fn messaged_home(name: &str) -> (scratch::Dir, PathBuf) {
    let home = temp_home(name);
    let config_dir = home.join(".config/kkt");
    std::fs::create_dir_all(&config_dir).expect("config dir");
    std::fs::write(
        config_dir.join("config.toml"),
        "db = \"test.db\"\nno_access_key = true\n",
    )
    .expect("config file");
    let mut server = start(kkt(&home, &["serve"])).await;
    let client = common::connect_new_at(&server.base()).await;
    let token = field(&ok(&client, "register", json!({})).await, "token");
    let created = ok(
        &client,
        "create_channel",
        json!({"token": token, "name": "counted", "open": true, "format": "json"}),
    )
    .await;
    let channel: Value = serde_json::from_str(&created).expect("json");
    let channel_id = channel["id"].as_str().expect("channel id").to_string();
    for i in 0..3 {
        ok(
            &client,
            "send",
            json!({"token": token, "channel_id": channel_id, "body": format!("m{i}")}),
        )
        .await;
    }
    server.child.kill().await.expect("stop kkt");
    let db = home.join(".config/kkt/test.db");
    (home, db)
}

#[tokio::test]
async fn a_backups_about_file_records_the_highest_message_id() {
    let (home, db) = messaged_home("highest").await;
    let folder = home.join("backups");
    let (success, text) = finish(kkt(
        &home,
        &[
            "backup",
            &folder.display().to_string(),
            "--db",
            &db.display().to_string(),
        ],
    ))
    .await;
    assert!(success, "{text}");
    let backup = backups_in(&folder).pop().expect("one backup");
    let (count, highest) = messages_in(&backup.join("kashkeshet.db"));
    assert_eq!((count, highest), (3, 3));
    let about = std::fs::read_to_string(backup.join("about.txt")).expect("about");
    assert!(
        about.contains(&format!("highest message ID: {highest}\n")),
        "{about}"
    );
}

/// A guard file an earlier kkt made with a wider mode is narrowed before a
/// backup copies the database, since the copy holds the guard, and the
/// backup says so.
#[cfg(unix)]
#[tokio::test]
async fn a_backup_narrows_a_wider_guard_file() {
    use std::os::unix::fs::PermissionsExt;
    let (home, db) = messaged_home("guard-mode").await;
    let guard = db.with_file_name(format!(
        "{}.guard",
        db.file_name().expect("a name").to_string_lossy()
    ));
    std::fs::write(&guard, "").expect("a guard file");
    std::fs::set_permissions(&guard, std::fs::Permissions::from_mode(0o644)).expect("set mode");
    let folder = home.join("backups");

    let (success, text) = finish(kkt(
        &home,
        &[
            "backup",
            &folder.display().to_string(),
            "--db",
            &db.display().to_string(),
        ],
    ))
    .await;

    assert!(success, "{text}");
    let mode = std::fs::metadata(&guard)
        .expect("the guard")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    let real = guard.canonicalize().expect("the guard");
    let line = format!("changed the mode of {} from 644 to 600", real.display());
    assert_eq!(text.matches(&line).count(), 1, "{text}");
}

/// The highest ID `kkt backup` records for `db`, from a home of its own.
async fn recorded_highest(home: &scratch::Dir, db: &Path, folder: &str) -> String {
    let folder = home.join(folder);
    let (success, text) = finish(kkt(
        home,
        &[
            "backup",
            &folder.display().to_string(),
            "--db",
            &db.display().to_string(),
        ],
    ))
    .await;
    assert!(success, "{text}");
    let backup = backups_in(&folder).pop().expect("one backup");
    let about = std::fs::read_to_string(backup.join("about.txt")).expect("about");
    about
        .lines()
        .find_map(|line| line.strip_prefix("highest message ID: "))
        .unwrap_or_else(|| panic!("no highest message ID: {about}"))
        .to_string()
}

/// Before the core's version 3 and at it, the ID recorded is that of the
/// newest message there is, as kkt 1.1.0 records it: once that message is
/// deleted, the one before it, and never the counter's.
#[tokio::test]
async fn a_backup_records_the_newest_message_there_is_before_and_after_the_upgrade() {
    let (home, upgraded) = messaged_home("newest").await;
    let old = home.join("v1_1_0.db");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/migrations/v1_1_0.sqlite"),
        &old,
    )
    .expect("the 1.1.0 database");
    for (db, table) in [(&old, "messages"), (&upgraded, "messages_v2")] {
        let newest = || -> i64 {
            Connection::open(db)
                .expect("open")
                .query_row(&format!("SELECT max(id) FROM {table}"), [], |r| r.get(0))
                .expect("the newest message")
        };
        let before = newest();
        let recorded = recorded_highest(&home, db, &format!("{table}-all")).await;
        assert_eq!(recorded, before.to_string(), "{table}");

        Connection::open(db)
            .expect("open")
            .execute(&format!("DELETE FROM {table} WHERE id = ?1"), [before])
            .expect("delete the newest message");
        assert!(newest() < before, "{table}");
        let recorded = recorded_highest(&home, db, &format!("{table}-deleted")).await;
        assert_eq!(recorded, newest().to_string(), "{table}");
    }
}

/// A database too old for this version to upgrade is still backed up, with
/// its highest message ID, as kkt 1.1.0 does: 0.9.0's, and one with the
/// first migration alone.
#[tokio::test]
async fn a_backup_of_a_database_too_old_to_upgrade_records_its_highest_id() {
    let home = temp_home("too-old");
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/migrations/sql");
    let mut migrations: Vec<PathBuf> = std::fs::read_dir(&folder)
        .expect("the old migrations")
        .map(|file| file.expect("a migration").path())
        .collect();
    migrations.sort();
    for version in [1, 19] {
        let db = home.join(format!("v{version}.db"));
        let conn = Connection::open(&db).expect("open");
        conn.pragma_update(None, "foreign_keys", "OFF")
            .expect("foreign keys");
        for migration in &migrations[..version] {
            let sql = std::fs::read_to_string(migration).expect("SQL");
            conn.execute_batch(&sql).expect("a migration");
        }
        conn.pragma_update(None, "user_version", version as i64)
            .expect("version");
        conn.execute_batch(
            "INSERT INTO agents (name, token_hash, created_at) VALUES ('a', x'00', 't');
             INSERT INTO channels (id, name, is_open, created_by, created_at)
                 VALUES ('ch_1', 'general', 1, 'a', 't');
             INSERT INTO messages (id, channel_id, agent, body, created_at)
                 VALUES (4, 'ch_1', 'a', 'old', 't');",
        )
        .expect("a message");
        drop(conn);
        let pending = kashkeshet::machine::database::pending_upgrade(&db);
        assert!(pending.is_err(), "version {version} can be upgraded");
        let recorded = recorded_highest(&home, &db, &format!("old-{version}")).await;
        assert_eq!(recorded, "4", "version {version}");
    }
}

/// A backup destination whose name is not valid UTF-8 still records
/// the ID: the copied database's path is percent-encoded from its own
/// bytes, not through UTF-8. Linux only: macOS requires file names in
/// UTF-8, so a folder ending in byte 0xff cannot be created there and
/// this case cannot arise on macOS.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_backup_to_a_non_utf8_folder_records_the_highest_id() {
    use std::os::unix::ffi::OsStringExt;
    let (home, db) = messaged_home("non-utf8").await;
    let folder = home.join(std::ffi::OsString::from_vec(b"backups-\xff".to_vec()));
    let mut command = kkt(&home, &["backup"]);
    command.arg(&folder).arg("--db").arg(&db);
    let (success, text) = finish(command).await;
    assert!(success, "{text}");
    let backup = backups_in(&folder).pop().expect("one backup");
    let about = std::fs::read_to_string(backup.join("about.txt")).expect("about");
    assert!(about.contains("highest message ID: 3\n"), "{about}");
}

/// Metadata comes from the finished copy, including for locked, read-only
/// and legacy sources. A missing message table leaves a usable backup.
#[tokio::test]
async fn a_backup_that_cannot_read_the_highest_id_still_copies_its_source() {
    async fn run_backup(home: &Path, db: &Path) -> (PathBuf, (bool, String)) {
        let folder = home.join("backups");
        let out = finish(kkt(
            home,
            &[
                "backup",
                &folder.display().to_string(),
                "--db",
                &db.display().to_string(),
            ],
        ))
        .await;
        (folder, out)
    }
    let files_in = |dir: &Path| {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("list")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    let beside = |db: &Path| {
        let mut names: Vec<String> = std::fs::read_dir(db.parent().expect("parent"))
            .expect("list")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };

    // A writer holding BEGIN IMMEDIATE on a rollback-journal database.
    {
        let (home, db) = messaged_home("locked").await;
        let conn = Connection::open(&db).expect("writer");
        conn.pragma_update(None, "journal_mode", "DELETE")
            .expect("rollback journal");
        conn.execute_batch("BEGIN IMMEDIATE")
            .expect("hold the writer");
        let before = std::fs::read(&db).expect("bytes before");
        let (folder, (success, text)) = run_backup(&home, &db).await;
        assert!(success, "{text}");
        assert_eq!(std::fs::read(&db).expect("bytes after"), before);
        let backup = backups_in(&folder).pop().expect("one backup");
        assert_eq!(
            files_in(&backup),
            ["about.txt", "config.toml", "kashkeshet.db"]
        );
        let about = std::fs::read_to_string(backup.join("about.txt")).expect("about");
        assert!(about.contains("highest message ID: 3\n"), "{about}");
        conn.execute_batch("ROLLBACK").expect("release");
    }

    // A read-only database file.
    {
        use std::os::unix::fs::PermissionsExt;
        let (home, db) = messaged_home("readonly").await;
        let before = std::fs::read(&db).expect("bytes before");
        let beside_before = beside(&db);
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o444)).expect("read-only");
        let (folder, (success, text)) = run_backup(&home, &db).await;
        assert!(success, "{text}");
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o644)).expect("restore");
        assert_eq!(std::fs::read(&db).expect("bytes after"), before);
        assert_eq!(beside(&db), beside_before);
        let backup = backups_in(&folder).pop().expect("one backup");
        assert_eq!(
            files_in(&backup),
            ["about.txt", "config.toml", "kashkeshet.db"]
        );
        let about = std::fs::read_to_string(backup.join("about.txt")).expect("about");
        assert!(about.contains("highest message ID: 3\n"), "{about}");
    }

    // A zero-byte file: still zero bytes afterwards, nothing beside it.
    {
        let home = temp_home("empty");
        let data = home.join("data");
        std::fs::create_dir_all(&data).expect("data dir");
        let db = data.join("empty.db");
        std::fs::write(&db, "").expect("empty");
        let (folder, (success, text)) = run_backup(&home, &db).await;
        assert!(success, "{text}");
        assert!(
            text.contains("Highest message ID not recorded in about.txt"),
            "{text}"
        );
        assert_eq!(std::fs::read(&db).expect("still empty").len(), 0);
        assert_eq!(beside(&db), ["empty.db"]);
        let backup = backups_in(&folder).pop().expect("one backup");
        assert_eq!(files_in(&backup), ["about.txt", "kashkeshet.db"]);
        let about = std::fs::read_to_string(backup.join("about.txt")).expect("about");
        assert!(!about.contains("highest message ID"), "{about}");
    }

    // A database at 0.10.0's schema, before this storage.
    {
        let home = temp_home("old-schema");
        let data = home.join("data");
        std::fs::create_dir_all(&data).expect("data dir");
        let db = data.join("old.db");
        make_v0_10_0(&db);
        let before = std::fs::read(&db).expect("bytes before");
        let beside_before = beside(&db);
        let (folder, (success, text)) = run_backup(&home, &db).await;
        assert!(success, "{text}");
        assert!(
            !text.contains("Highest message ID not recorded in about.txt"),
            "{text}"
        );
        assert_eq!(std::fs::read(&db).expect("bytes after"), before);
        assert_eq!(beside(&db), beside_before);
        let backup = backups_in(&folder).pop().expect("one backup");
        assert_eq!(files_in(&backup), ["about.txt", "kashkeshet.db"]);
        let about = std::fs::read_to_string(backup.join("about.txt")).expect("about");
        assert!(about.contains("highest message ID: 1\n"), "{about}");
    }
}

#[tokio::test]
async fn a_backup_keeps_both_keys_private_and_restores_them() {
    let home = temp_home("key");
    let (success, text) = finish(kkt(&home, &["key", "create"])).await;
    assert!(success, "{text}");
    let (success, text) = finish(kkt(&home, &["key", "create", "--web"])).await;
    assert!(success, "{text}");
    let db = home.join("kashkeshet.db");
    drop(kashkeshet::machine::database::open(&db).expect("make a database"));
    let folder = home.join("backups");
    let (success, text) = finish(kkt(
        &home,
        &[
            "backup",
            &folder.display().to_string(),
            "--db",
            &db.display().to_string(),
        ],
    ))
    .await;
    assert!(success, "{text}");
    assert!(text.contains("access key"), "{text}");
    let backup = backups_in(&folder).pop().expect("one backup");
    #[cfg(unix)]
    for file in std::fs::read_dir(&backup).unwrap() {
        use std::os::unix::fs::PermissionsExt;
        let file = file.unwrap();
        assert_eq!(
            file.metadata().unwrap().permissions().mode() & 0o777,
            0o600,
            "{:?}",
            file.path()
        );
    }
    let name = backup
        .file_name()
        .expect("name")
        .to_string_lossy()
        .to_string();
    assert!(
        name.starts_with("kkt-") && name.ends_with(&format!("-v{}", env!("CARGO_PKG_VERSION"))),
        "{name}"
    );
    // The time in about.txt is the time in the folder's name, to the second.
    let in_name = name
        .strip_prefix("kkt-")
        .and_then(|rest| rest.split_once("-v"))
        .map(|(time, _)| time)
        .expect("a time in the name");
    // Such as `20261028T131500.123Z`: the date, `T`, the time to the
    // millisecond, `Z`.
    let digits = |range: std::ops::Range<usize>| {
        let part = &in_name[range];
        assert!(part.bytes().all(|b| b.is_ascii_digit()), "{name}");
        part
    };
    assert_eq!(in_name.len(), 20, "{name}");
    assert_eq!(&in_name[8..9], "T", "{name}");
    assert_eq!(&in_name[15..16], ".", "{name}");
    assert_eq!(&in_name[19..], "Z", "{name}");
    digits(16..19);
    let in_name = format!(
        "{}-{}-{}T{}:{}:{}Z",
        digits(0..4),
        digits(4..6),
        digits(6..8),
        digits(9..11),
        digits(11..13),
        digits(13..15)
    );
    let about = std::fs::read_to_string(backup.join("about.txt")).expect("about");
    assert_eq!(
        about.lines().next(),
        Some(format!("kkt {} backup made {in_name}", env!("CARGO_PKG_VERSION")).as_str()),
        "{name}\n{about}"
    );
    assert_eq!(
        std::fs::read(backup.join("access-key")).expect("key copy"),
        std::fs::read(home.join(".config/kkt/access-key")).expect("key")
    );
    assert_eq!(
        std::fs::read(backup.join("web-key")).unwrap(),
        std::fs::read(home.join(".config/kkt/web-key")).unwrap()
    );
    let restored = temp_home("keys-restored");
    let config_dir = restored.join(".config/kkt");
    std::fs::create_dir_all(&config_dir).unwrap();
    for file in ["access-key", "web-key"] {
        std::fs::copy(backup.join(file), config_dir.join(file)).unwrap();
    }
    let mut command = kkt(&restored, &["serve", "--db"]);
    command.arg(backup.join("kashkeshet.db"));
    let mut server = start(command).await;
    let bind = server.bind();
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let web = std::fs::read_to_string(config_dir.join("web-key")).unwrap();
    let response = http
        .post(format!("http://{bind}/login"))
        .header("origin", format!("http://{bind}"))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("key={}", web.trim()))
        .send()
        .await
        .unwrap();
    assert!(response.headers().contains_key("set-cookie"));
    let access = std::fs::read_to_string(config_dir.join("access-key")).unwrap();
    let response = http
        .post(format!("http://{bind}/mcp"))
        .bearer_auth(access.trim())
        .send()
        .await
        .unwrap();
    assert_ne!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    server.child.kill().await.unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).expect("meta").permissions().mode() & 0o777;
        assert_eq!(mode(&backup), 0o700);
        assert_eq!(mode(&backup.join("access-key")), 0o600);
        assert_eq!(mode(&backup.join("web-key")), 0o600);
    }
}

#[tokio::test]
async fn a_backup_keeps_the_admin_key_private_and_restores_it() {
    let home = temp_home("admin-key");
    for args in [
        &["key", "create"][..],
        &["key", "create", "--web"],
        &["key", "create", "--admin"],
    ] {
        let (success, text) = finish(kkt(&home, args)).await;
        assert!(success, "{text}");
    }
    let db = home.join("kashkeshet.db");
    drop(kashkeshet::machine::database::open(&db).expect("make a database"));
    let folder = home.join("backups");
    let (success, text) = finish(kkt(
        &home,
        &[
            "backup",
            &folder.display().to_string(),
            "--db",
            &db.display().to_string(),
        ],
    ))
    .await;
    assert!(success, "{text}");
    let admin = std::fs::read_to_string(home.join(".config/kkt/admin-key")).unwrap();
    assert!(text.contains("admin key"), "{text}");
    assert!(!text.contains(admin.trim()), "{text}");
    let backup = backups_in(&folder).pop().expect("one backup");
    assert_eq!(
        std::fs::read_to_string(backup.join("admin-key")).unwrap(),
        admin
    );
    let about = std::fs::read_to_string(backup.join("about.txt")).unwrap();
    assert!(about.contains("admin-key: copy of"), "{about}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(backup.join("admin-key"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    // Restored beside the other keys, it opens /mcp-admin.
    let restored = temp_home("admin-key-restored");
    let config_dir = restored.join(".config/kkt");
    std::fs::create_dir_all(&config_dir).unwrap();
    for file in ["access-key", "web-key", "admin-key"] {
        std::fs::copy(backup.join(file), config_dir.join(file)).unwrap();
    }
    let mut command = kkt(&restored, &["serve", "--db"]);
    command.arg(backup.join("kashkeshet.db"));
    let mut server = start(command).await;
    let response = reqwest::Client::new()
        .post(format!("{}/mcp-admin", server.base()))
        .bearer_auth(admin.trim())
        .send()
        .await
        .unwrap();
    assert_ne!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_ne!(response.status(), reqwest::StatusCode::NOT_FOUND);
    server.child.kill().await.unwrap();
}

#[tokio::test]
async fn a_backup_without_an_admin_key_has_none_and_does_not_name_it() {
    let home = temp_home("access-only");
    let (success, text) = finish(kkt(&home, &["key", "create"])).await;
    assert!(success, "{text}");
    let db = home.join("kashkeshet.db");
    drop(kashkeshet::machine::database::open(&db).expect("make a database"));
    let folder = home.join("backups");
    let (success, text) = finish(kkt(
        &home,
        &[
            "backup",
            &folder.display().to_string(),
            "--db",
            &db.display().to_string(),
        ],
    ))
    .await;
    assert!(success, "{text}");
    assert!(!text.contains("admin key"), "{text}");
    let backup = backups_in(&folder).pop().expect("one backup");
    assert!(!backup.join("admin-key").exists());
    let about = std::fs::read_to_string(backup.join("about.txt")).unwrap();
    assert!(!about.contains("admin-key"), "{about}");
}

#[tokio::test]
async fn backing_up_a_missing_database_is_refused() {
    let home = temp_home("missing");
    let folder = home.join("backups");
    let (success, text) = finish(kkt(
        &home,
        &[
            "backup",
            &folder.display().to_string(),
            "--db",
            "/nonexistent/kkt.db",
        ],
    ))
    .await;
    assert!(!success);
    assert!(
        text.contains("no database at /nonexistent/kkt.db"),
        "{text}"
    );
    assert!(!folder.exists());
}

/// 0.10.0's migrations after the first: run over a schema 1 database,
/// they bring it to schema 21, as 0.10.0 did when it opened one.
const AFTER_V1: [&str; 20] = [
    include_str!("migrations/sql/0002_server_runs.sql"),
    include_str!("migrations/sql/0003_revoked_agents.sql"),
    include_str!("migrations/sql/0004_identity_recovery.sql"),
    include_str!("migrations/sql/0005_messages_by_time.sql"),
    include_str!("migrations/sql/0006_agent_descriptions.sql"),
    include_str!("migrations/sql/0007_channel_notes.sql"),
    include_str!("migrations/sql/0008_operator_messages.sql"),
    include_str!("migrations/sql/0009_handoff_notes.sql"),
    include_str!("migrations/sql/0010_hidden_entries.sql"),
    include_str!("migrations/sql/0011_operator_instructions.sql"),
    include_str!("migrations/sql/0012_operator_channels.sql"),
    include_str!("migrations/sql/0013_channel_owners.sql"),
    include_str!("migrations/sql/0014_agent_clients.sql"),
    include_str!("migrations/sql/0015_instruction_authors.sql"),
    include_str!("migrations/sql/0016_lanes.sql"),
    include_str!("migrations/sql/0017_agent_lanes.sql"),
    include_str!("migrations/sql/0018_lane_sources.sql"),
    include_str!("migrations/sql/0019_memory.sql"),
    include_str!("migrations/sql/0020_channel_runs.sql"),
    include_str!("migrations/sql/0021_messages_by_agent.sql"),
];

/// A database at 0.10.0's schema (21) with one message, at `path`: made at
/// schema 1, as the first kkt made it, and brought up by 0.10.0.
fn make_v0_10_0(path: &Path) {
    let conn = Connection::open(path).expect("open v1");
    conn.execute_batch(V1).expect("v1 schema");
    conn.execute_batch(
        "INSERT INTO agents (name, token_hash, created_at) VALUES ('amber-falcon', x'00', 't');
         INSERT INTO channels (id, name, is_open, created_by, created_at)
             VALUES ('ch_1', 'general', 1, 'amber-falcon', 't');
         INSERT INTO messages (channel_id, agent, body, created_at)
             VALUES ('ch_1', 'amber-falcon', 'hello from v1', 't');",
    )
    .expect("v1 rows");
    conn.pragma_update(None, "foreign_keys", "OFF")
        .expect("foreign keys off, as the old runner had them");
    for migration in AFTER_V1 {
        conn.execute_batch(migration).expect("0.10.0's migrations");
    }
    conn.pragma_update(None, "user_version", 21)
        .expect("version");
}

/// `kkt serve` on `db` with no access key; `start` adds the address.
fn serve_args(db: &Path) -> Vec<String> {
    [
        "serve",
        "--db",
        &db.display().to_string(),
        "--no-access-key",
    ]
    .map(String::from)
    .to_vec()
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "bound the wait for the real server's optional metadata task"
)]
async fn an_upgrade_backs_up_the_database_first_and_keeps_the_newest_backups() {
    let home = temp_home("upgrade");
    let data = home.join("data");
    std::fs::create_dir_all(&data).expect("data dir");
    let db = data.join("kkt.db");
    make_v0_10_0(&db);
    let folder = data.join("upgrade-backups");
    std::fs::create_dir_all(&folder).expect("backups dir");
    for day in 1..=4 {
        std::fs::create_dir(folder.join(format!("kkt-202001{day:02}T000000.000Z-v0.1.0")))
            .expect("old backup");
    }
    std::fs::write(folder.join("notes.txt"), "mine").expect("other file");

    // With the default access key, which the upgrade backup must not copy.
    let mut args = serve_args(&db);
    args.retain(|a| a != "--no-access-key");
    args.extend(["--upgrade-backups-kept".into(), "2".into()]);
    let mut server = start(kkt(
        &home,
        &args.iter().map(String::as_str).collect::<Vec<_>>(),
    ))
    .await;
    let log = server.log;

    assert!(log.contains("backed up the database to"), "{log}");
    assert!(log.contains("from schema 21 to core 3"), "{log}");
    let backups = backups_in(&folder);
    let names: Vec<String> = backups
        .iter()
        .map(|b| b.file_name().expect("name").to_string_lossy().to_string())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
    assert_eq!(names[0], "kkt-20200104T000000.000Z-v0.1.0");
    assert!(
        names[1].ends_with(&format!("-v{}", env!("CARGO_PKG_VERSION"))),
        "{names:?}"
    );
    assert!(folder.join("notes.txt").exists());
    assert!(home.join(".config/kkt/access-key").exists());
    let mut files: Vec<String> = std::fs::read_dir(&backups[1])
        .expect("list backup")
        .map(|e| e.expect("entry").file_name().to_string_lossy().to_string())
        .collect();
    files.sort();
    assert_eq!(files, ["about.txt", "kashkeshet.db"]);
    tokio::time::timeout(TIMEOUT, async {
        loop {
            let about = std::fs::read_to_string(backups[1].join("about.txt")).unwrap();
            if about.contains("highest message ID: 1\n") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("server records the highest ID in the migration backup");
    server.child.kill().await.expect("stop kkt");
    // The backup is the database as it was before the upgrade.
    let copy = backups[1].join("kashkeshet.db");
    assert_eq!(schema_version(&copy), 21);
    assert_eq!(messages_in(&copy), (1, 1));
    assert_eq!(schema_version(&db), kkt_db_sqlite::MANAGED);

    // Up to date now, so another start makes no backup.
    let mut server = start(kkt(
        &home,
        &serve_args(&db)
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    ))
    .await;
    server.child.kill().await.expect("stop kkt");
    assert!(!server.log.contains("backed up"), "{}", server.log);
    assert_eq!(backups_in(&folder).len(), 2);
}

#[tokio::test]
async fn a_failed_backup_before_an_upgrade_stops_the_server_and_changes_nothing() {
    let home = temp_home("upgrade-fails");
    let db = home.join("kkt.db");
    make_v0_10_0(&db);
    // A file where the backup folder should be, so the backup cannot be made.
    std::fs::write(home.join("upgrade-backups"), "in the way").expect("blocker");

    let mut args = serve_args(&db);
    // Port 0, so a server that wrongly starts takes no port another needs.
    args.extend(["--bind".into(), "127.0.0.1:0".into()]);
    let (success, text) = finish(kkt(
        &home,
        &args.iter().map(String::as_str).collect::<Vec<_>>(),
    ))
    .await;

    assert!(!success, "{text}");
    assert!(text.contains("the backup failed"), "{text}");
    assert!(text.contains("did not start"), "{text}");
    assert!(text.contains("upgrade-backups"), "{text}");
    assert_eq!(schema_version(&db), 21);
    assert_eq!(messages_in(&db), (1, 1));
}

#[tokio::test]
async fn a_new_database_needs_no_backup() {
    let home = temp_home("fresh");
    let db = home.join("kkt.db");
    let mut server = start(kkt(
        &home,
        &serve_args(&db)
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    ))
    .await;
    server.child.kill().await.expect("stop kkt");
    assert!(!server.log.contains("backed up"), "{}", server.log);
    assert!(!home.join("upgrade-backups").exists());
}

#[tokio::test]
async fn client_db_only_backup_records_highest_id_when_readable_and_omits_when_not() {
    let (_source_home, db) = messaged_home("client-db-only-highest").await;
    let client_home = temp_home("client-db-only-highest-home");
    let config_dir = client_home.join(".config/kkt");
    std::fs::create_dir_all(&config_dir).expect("config dir");
    std::fs::write(
        config_dir.join("setup.toml"),
        "format = 1\nmode = \"client\"\nwritten_by = \"1.0.0\"\nurl = \"https://example.invalid/mcp\"\n",
    )
    .expect("client record");

    // Readable messages: about.txt records highest message ID.
    let folder_ok = client_home.join("backups-ok");
    let (success, text) = finish(kkt(
        &client_home,
        &[
            "backup",
            &folder_ok.display().to_string(),
            "--db",
            &db.display().to_string(),
        ],
    ))
    .await;
    assert!(success, "{text}");
    assert!(
        text.contains("Backed up only the database: no --config was given on a client machine"),
        "{text}"
    );
    assert!(
        !text.contains("Highest message ID not recorded in about.txt"),
        "{text}"
    );
    let backup = backups_in(&folder_ok).pop().expect("one backup");
    let about = std::fs::read_to_string(backup.join("about.txt")).expect("about");
    assert!(about.contains("highest message ID: 3\n"), "{about}");
    assert!(!backup.join("config.toml").exists());
    assert!(!backup.join("access-key").exists());

    // Unreadable messages table (bare SQLite DB): backup still succeeds,
    // omits the line in about.txt, and prints the plain reason.
    let bare_db = client_home.join("bare.db");
    Connection::open(&bare_db)
        .expect("open bare")
        .execute("CREATE TABLE other (id INTEGER)", [])
        .expect("create table");
    let folder_unreadable = client_home.join("backups-unreadable");
    let (success, text) = finish(kkt(
        &client_home,
        &[
            "backup",
            &folder_unreadable.display().to_string(),
            "--db",
            &bare_db.display().to_string(),
        ],
    ))
    .await;
    assert!(success, "{text}");
    assert!(
        text.contains("Backed up only the database: no --config was given on a client machine"),
        "{text}"
    );
    assert!(
        text.contains("Highest message ID not recorded in about.txt:"),
        "{text}"
    );
    let backup = backups_in(&folder_unreadable).pop().expect("one backup");
    assert!(backup.join("kashkeshet.db").exists());
    let about = std::fs::read_to_string(backup.join("about.txt")).expect("about");
    assert!(!about.contains("highest message ID"), "{about}");
}
