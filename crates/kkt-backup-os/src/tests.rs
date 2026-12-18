use super::{CopyError, OsBackups};
use kkt_backup::{
    BackupError, Backups, Contents, DATABASE_FILE, Tidied, UNFINISHED_FILE, UnfinishedBackups,
    layout, name,
};
use kkt_clock::{Span, Time};
use std::path::{Path, PathBuf};

const CONFIG_FILE: &str = "config.toml";
const ACCESS_KEY_FILE: &str = "access-key";
const WEB_KEY_FILE: &str = "web-key";
const ADMIN_KEY_FILE: &str = "admin-key";
const ADMIN_NAME_FILE: &str = "admin-key.name";
const ABOUT_FILE: &str = "about.txt";
const PARTIAL: &str = ".partial";

// The existing scenarios exercise both the pure layout and the real writer.
fn write(
    folder: &Path,
    at: Time,
    version: &str,
    contents: &Contents<'_>,
    copy_database: impl Fn(&Path, &Path) -> Result<(), CopyError>,
) -> Result<PathBuf, String> {
    OsBackups::new(copy_database)
        .write(folder, &layout(at, version, contents))
        .map_err(|e| e.to_string())
}

/// Pruning, as the program's backups do it: the database copy is not used.
fn prune(folder: &Path, keep: usize) -> Result<Vec<PathBuf>, String> {
    OsBackups::new(|_: &Path, _: &Path| Err("not copied".into()))
        .prune(folder, keep)
        .map_err(|e| e.to_string())
}

fn at(seconds: u32) -> Time {
    Time::from_parts(2026, 10, 28, 13, 15, seconds).expect("time")
}

/// A fresh, empty directory for one test's files, removed when dropped.
fn scratch_dir(test: &str) -> kkt_scratch::Dir {
    kkt_scratch::Dir::new(&format!("kashkeshet-backup-{test}"))
}

/// A database "copy" that writes the source's text, as the store's would
/// write its pages.
fn copy_text(from: &Path, to: &Path) -> Result<(), CopyError> {
    std::fs::copy(from, to).map(|_| ()).map_err(CopyError::from)
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .expect("metadata")
        .permissions()
        .mode()
        & 0o777
}

#[test]
fn a_backup_holds_each_file_and_keeps_the_key_private() {
    let dir = scratch_dir("write");
    let (database, config, key) = (dir.join("live.db"), dir.join("c.toml"), dir.join("key"));
    std::fs::write(&database, "pages").expect("db");
    std::fs::write(&config, "bind = \"127.0.0.1:7420\"").expect("config");
    std::fs::write(&key, "secret").expect("key");
    let contents = Contents {
        database: &database,
        config: Some(&config),
        access_key: Some(&key),
        web_key: Some(&key),
        admin_key: None,
        admin_name: None,
    };

    let folder = dir.join("backups");
    let written = write(&folder, at(0), "0.3.0", &contents, copy_text).expect("backup");

    assert_eq!(written, folder.join("kkt-20261028T131500.000Z-v0.3.0"));
    let read = |file: &str| std::fs::read_to_string(written.join(file)).expect(file);
    assert_eq!(read(DATABASE_FILE), "pages");
    assert_eq!(read(CONFIG_FILE), "bind = \"127.0.0.1:7420\"");
    assert_eq!(read(ACCESS_KEY_FILE), "secret");
    assert_eq!(read(WEB_KEY_FILE), "secret");
    assert_eq!(
        read(ABOUT_FILE),
        format!(
            "kkt 0.3.0 backup made 2026-10-28T13:15:00Z\n\
             kashkeshet.db: copy of {}\n\
             config.toml: copy of {}\n\
             access-key: copy of {}\n\
             web-key: copy of {}\n",
            database.display(),
            config.display(),
            key.display(),
            key.display()
        )
    );
    #[cfg(unix)]
    {
        assert_eq!(mode(&written), 0o700);
        assert_eq!(mode(&written.join(CONFIG_FILE)), 0o600);
        assert_eq!(mode(&written.join(ABOUT_FILE)), 0o600);
        assert_eq!(mode(&written.join(ACCESS_KEY_FILE)), 0o600);
        assert_eq!(mode(&written.join(WEB_KEY_FILE)), 0o600);
    }
    // The same moment again would overwrite it, so it is refused.
    assert!(write(&folder, at(0), "0.3.0", &contents, copy_text).is_err());
}

#[test]
fn the_about_file_says_the_time_to_the_second_and_the_folder_to_the_millisecond() {
    let dir = scratch_dir("about-time");
    let database = dir.join("live.db");
    std::fs::write(&database, "pages").expect("db");
    let contents = Contents {
        database: &database,
        config: None,
        access_key: None,
        web_key: None,
        admin_key: None,
        admin_name: None,
    };
    let at = at(7) + Span::milliseconds(250);

    let written = write(&dir.join("b"), at, "0.3.0", &contents, copy_text).expect("backup");

    assert_eq!(
        written.file_name().and_then(|n| n.to_str()),
        Some("kkt-20261028T131507.250Z-v0.3.0")
    );
    let about = std::fs::read_to_string(written.join(ABOUT_FILE)).expect("about");
    let first = about.lines().next().expect("first line");
    // Exactly the text the program gave `write` before it took only `at`.
    assert_eq!(
        first,
        format!("kkt 0.3.0 backup made {}", kkt_clock::to_text(at))
    );
    assert_eq!(first, "kkt 0.3.0 backup made 2026-10-28T13:15:07Z");
}

#[test]
fn an_admin_key_is_backed_up_privately_and_named_in_about() {
    let dir = scratch_dir("admin");
    let (database, key, admin) = (dir.join("live.db"), dir.join("key"), dir.join("admin"));
    std::fs::write(&database, "pages").expect("db");
    std::fs::write(&key, "secret").expect("key");
    std::fs::write(&admin, "admin-secret").expect("admin key");
    let contents = Contents {
        database: &database,
        config: None,
        access_key: Some(&key),
        web_key: Some(&key),
        admin_key: Some(&admin),
        admin_name: None,
    };
    let written = write(&dir.join("b"), at(0), "0.6.0", &contents, copy_text).expect("backup");
    assert_eq!(
        std::fs::read_to_string(written.join(ADMIN_KEY_FILE)).expect("admin key"),
        "admin-secret"
    );
    let about = std::fs::read_to_string(written.join(ABOUT_FILE)).expect("about");
    assert!(
        about.ends_with(&format!("admin-key: copy of {}\n", admin.display())),
        "{about}"
    );
    assert!(!about.contains("admin-secret"), "{about}");
    assert!(!written.join(ADMIN_NAME_FILE).exists());
    #[cfg(unix)]
    assert_eq!(mode(&written.join(ADMIN_KEY_FILE)), 0o600);
}

#[test]
fn an_admin_keys_name_is_backed_up_beside_it() {
    let dir = scratch_dir("admin-name");
    let (database, admin, name) = (dir.join("live.db"), dir.join("admin"), dir.join("name"));
    std::fs::write(&database, "pages").expect("db");
    std::fs::write(&admin, "admin-secret").expect("admin key");
    std::fs::write(&name, "admin-sentinel\n").expect("admin name");
    let contents = Contents {
        database: &database,
        config: None,
        access_key: None,
        web_key: None,
        admin_key: Some(&admin),
        admin_name: Some(&name),
    };
    let written = write(&dir.join("b"), at(0), "0.6.0", &contents, copy_text).expect("backup");
    assert_eq!(
        std::fs::read_to_string(written.join(ADMIN_NAME_FILE)).expect("admin name"),
        "admin-sentinel\n"
    );
    #[cfg(unix)]
    assert_eq!(mode(&written.join(ADMIN_NAME_FILE)), 0o600);
    let about = std::fs::read_to_string(written.join(ABOUT_FILE)).expect("about");
    assert!(
        about.ends_with(&format!("admin-key.name: copy of {}\n", name.display())),
        "{about}"
    );
}

#[test]
fn without_config_or_key_only_the_database_is_backed_up() {
    let dir = scratch_dir("db-only");
    let database = dir.join("live.db");
    std::fs::write(&database, "pages").expect("db");
    let contents = Contents {
        database: &database,
        config: None,
        access_key: None,
        web_key: None,
        admin_key: None,
        admin_name: None,
    };
    let written = write(&dir.join("b"), at(0), "0.3.0", &contents, copy_text).expect("backup");
    let mut files: Vec<_> = std::fs::read_dir(&written)
        .expect("list")
        .map(|e| e.expect("entry").file_name().into_string().expect("name"))
        .collect();
    files.sort();
    assert_eq!(files, [ABOUT_FILE, DATABASE_FILE]);
    let about = std::fs::read_to_string(written.join(ABOUT_FILE)).expect("about");
    let lines: Vec<&str> = about.lines().skip(1).collect();
    assert_eq!(
        lines,
        [
            format!("kashkeshet.db: copy of {}", database.display()).as_str(),
            "config.toml: none",
            "access-key: none",
            "web-key: none",
        ]
    );
}

#[test]
fn a_failed_backup_leaves_nothing_behind() {
    let dir = scratch_dir("fail");
    let database = dir.join("live.db");
    std::fs::write(&database, "pages").expect("db");
    let contents = Contents {
        database: &database,
        config: None,
        // Missing, so copying it fails after the database is copied.
        access_key: Some(&dir.join("no-such-key")),
        web_key: None,
        admin_key: None,
        admin_name: None,
    };
    let folder = dir.join("backups");
    let error = write(&folder, at(0), "0.3.0", &contents, copy_text).expect_err("fails");
    assert!(error.contains("no-such-key"), "{error}");
    assert_eq!(std::fs::read_dir(&folder).expect("list").count(), 0);

    let failing = |_: &Path, _: &Path| Err("disk full".into());
    let error = write(&folder, at(1), "0.3.0", &contents, failing).expect_err("fails");
    assert!(error.contains("disk full"), "{error}");
    assert_eq!(std::fs::read_dir(&folder).expect("list").count(), 0);
}

#[test]
fn pruning_keeps_the_newest_backups_and_nothing_else_is_touched() {
    let dir = scratch_dir("prune");
    let backups: Vec<String> = (0..5).map(|s| name(at(s), "0.3.0")).collect();
    for backup in &backups {
        std::fs::create_dir(dir.join(backup)).expect("backup");
    }
    std::fs::write(dir.join("notes.txt"), "mine").expect("other file");
    let partial = format!("{}{PARTIAL}", name(at(9), "0.3.0"));
    std::fs::create_dir(dir.join(&partial)).expect("partial");

    let removed = prune(&dir, 2).expect("prune");

    assert_eq!(
        removed,
        [
            dir.join(&backups[0]),
            dir.join(&backups[1]),
            dir.join(&backups[2])
        ]
    );
    let mut left: Vec<_> = std::fs::read_dir(&dir)
        .expect("list")
        .map(|e| e.expect("entry").file_name().into_string().expect("name"))
        .collect();
    left.sort();
    assert_eq!(
        left,
        [
            backups[3].clone(),
            backups[4].clone(),
            partial,
            "notes.txt".into()
        ]
    );
    assert!(
        prune(&dir.join("missing"), 2)
            .expect("missing folder")
            .is_empty()
    );
}

/// Every message a person can be shown, pinned exactly: kkt's words around
/// the operating system's own cause, which each case gets by doing the same
/// thing itself.
#[test]
fn every_backup_message_says_what_it_always_said() {
    let dir = scratch_dir("messages");
    let database = dir.join("live.db");
    std::fs::write(&database, "pages").expect("db");
    let bare = Contents {
        database: &database,
        config: None,
        access_key: None,
        web_key: None,
        admin_key: None,
        admin_name: None,
    };
    let backup = name(at(0), "0.3.0");

    // The folder cannot be made: a file stands where its parent should be.
    let file = dir.join("a-file");
    std::fs::write(&file, "").expect("file");
    let under_file = file.join("backups");
    let cause = std::fs::create_dir_all(&under_file).expect_err("not a folder");
    assert_eq!(
        write(&under_file, at(0), "0.3.0", &bare, copy_text).expect_err("fails"),
        format!("could not create {}: {cause}", under_file.display())
    );

    // A backup of that name is already there.
    let folder = dir.join("taken");
    std::fs::create_dir_all(folder.join(&backup)).expect("taken");
    assert_eq!(
        write(&folder, at(0), "0.3.0", &bare, copy_text).expect_err("fails"),
        format!("{} already exists", folder.join(&backup).display())
    );

    // The partial folder cannot be made: a file has its name.
    let folder = dir.join("partial");
    std::fs::create_dir_all(&folder).expect("folder");
    let partial = folder.join(format!("{backup}{PARTIAL}"));
    std::fs::write(&partial, "").expect("in the way");
    let cause = std::fs::create_dir(&partial).expect_err("in the way");
    assert_eq!(
        write(&folder, at(0), "0.3.0", &bare, copy_text).expect_err("fails"),
        format!("could not create {}: {cause}", partial.display())
    );

    // The database copy fails, in the program's words.
    let folder = dir.join("database");
    let failing = |_: &Path, _: &Path| Err("disk full".into());
    assert_eq!(
        write(&folder, at(0), "0.3.0", &bare, failing).expect_err("fails"),
        format!(
            "could not copy the database {}: disk full",
            database.display()
        )
    );

    // A config file cannot be read.
    let missing = dir.join("no-such-config");
    let cause = std::fs::copy(&missing, dir.join("copied")).expect_err("missing");
    let contents = Contents {
        config: Some(&missing),
        ..bare
    };
    assert_eq!(
        write(&dir.join("config"), at(0), "0.3.0", &contents, copy_text).expect_err("fails"),
        format!("could not read {}: {cause}", missing.display())
    );

    // A private file cannot be read.
    let missing = dir.join("no-such-key");
    let cause = std::fs::read(&missing).expect_err("missing");
    let contents = Contents {
        access_key: Some(&missing),
        ..bare
    };
    assert_eq!(
        write(&dir.join("key"), at(0), "0.3.0", &contents, copy_text).expect_err("fails"),
        format!("could not read {}: {cause}", missing.display())
    );

    // The backups' folder cannot be listed: it is a file.
    let cause = std::fs::read_dir(&file).expect_err("not a folder");
    assert_eq!(
        prune(&file, 1).expect_err("fails"),
        format!("could not list {}: {cause}", file.display())
    );
}

/// Backups of one database in one folder, marked as an upgrade's are.
struct Upgrades {
    dir: kkt_scratch::Dir,
    folder: PathBuf,
    database: PathBuf,
}

impl Upgrades {
    fn new(test: &str) -> Upgrades {
        let dir = scratch_dir(test);
        let (folder, database) = (dir.join("upgrade-backups"), dir.join("kkt.db"));
        std::fs::write(&database, "pages").expect("database");
        Upgrades {
            dir,
            folder,
            database,
        }
    }

    fn back_up(&self, seconds: u32, of: &Path) -> PathBuf {
        let contents = Contents {
            database: &self.database,
            config: None,
            access_key: None,
            web_key: None,
            admin_key: None,
            admin_name: None,
        };
        let layout = layout(at(seconds), "2.0.0", &contents).before_upgrade_of(of.to_path_buf());
        BACKUPS.write(&self.folder, &layout).expect("a backup")
    }

    /// A partial backup as a kill leaves it, with `mark` if there is one.
    fn partial(&self, seconds: u32, mark: Option<&Path>) -> PathBuf {
        let partial = self
            .folder
            .join(format!("{}{PARTIAL}", name(at(seconds), "2.0.0")));
        std::fs::create_dir_all(&partial).expect("a partial folder");
        std::fs::write(partial.join(DATABASE_FILE), "pag").expect("part of it");
        if let Some(database) = mark {
            let path = database.to_str().expect("text");
            std::fs::write(partial.join(UNFINISHED_FILE), path).expect("a mark");
        }
        partial
    }
}

type Copy = fn(&Path, &Path) -> Result<(), CopyError>;
const BACKUPS: OsBackups<Copy> = OsBackups::new(copy_text);

/// What was done, checked to have had no failure.
fn done(tidied: Result<Tidied, BackupError>) -> Vec<PathBuf> {
    let tidied = tidied.expect("the folder is read");
    assert!(tidied.failed.is_empty(), "{:?}", tidied.failed);
    tidied.done
}

/// Every marked backup, checked to have been read.
fn all(marked: Result<Vec<Result<PathBuf, BackupError>>, BackupError>) -> Vec<PathBuf> {
    let marked = marked.expect("the folder is read");
    marked.into_iter().map(|m| m.expect("its mark")).collect()
}

/// Marked backups are in use, or may be the only copy of what they hold.
#[test]
fn pruning_neither_counts_nor_removes_a_marked_backup_of_any_database() {
    let up = Upgrades::new("prune-marked");
    let other = up.dir.join("other.db");
    let (mine, others) = (up.back_up(0, &up.database), up.back_up(1, &other));
    let ordinary: Vec<_> = (2..5)
        .map(|seconds| {
            let backup = up.back_up(seconds, &up.database);
            BACKUPS.unmark(&backup).expect("unmark");
            backup
        })
        .collect();
    let newest = up.back_up(5, &other);

    let removed = BACKUPS.prune(&up.folder, 2).expect("prune");

    assert_eq!(removed, ordinary[..1]);
    let left = [
        mine,
        others,
        ordinary[1].clone(),
        ordinary[2].clone(),
        newest,
    ];
    assert_eq!(BACKUPS.finished(&up.folder).expect("list"), left);
}

/// Root may write anywhere, so there the folder goes too.
#[cfg(unix)]
#[test]
fn one_backup_that_cannot_be_removed_does_not_keep_the_others() {
    use std::os::unix::fs::PermissionsExt;
    let set = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("mode")
    };
    let up = Upgrades::new("read-only");
    let stuck = up.partial(0, Some(&up.database));
    let later = up.partial(1, Some(&up.database));
    set(&stuck, 0o500);
    let tidied = BACKUPS.remove_partial(&up.folder, &up.database);
    let is_root = !stuck.exists();
    if !is_root {
        set(&stuck, 0o700);
    }
    let tidied = tidied.expect("the folder is read");
    assert!(!later.exists());
    if !is_root {
        assert_eq!(tidied.done, [later]);
        assert_eq!(tidied.failed.len(), 1);
    }
}

#[test]
fn a_marked_backup_names_its_database_and_is_otherwise_like_any_other() {
    let up = Upgrades::new("mark");
    let backup = up.back_up(0, &up.database);

    let mark = std::fs::read(backup.join(UNFINISHED_FILE)).expect("the mark");
    assert_eq!(mark, up.database.as_os_str().as_encoded_bytes());
    assert_eq!(
        BACKUPS.finished(&up.folder).expect("list"),
        std::slice::from_ref(&backup)
    );

    let unmarked = done(BACKUPS.unmark_all(&up.folder, &up.database));
    assert_eq!(unmarked, std::slice::from_ref(&backup));
    assert!(!backup.join(UNFINISHED_FILE).exists());
    assert!(backup.join(DATABASE_FILE).exists() && backup.join(ABOUT_FILE).exists());
}

/// The mark is there before the copy starts, so a start killed during the
/// copy leaves a partial folder that the next one knows.
#[test]
fn the_mark_is_written_before_the_database_is_copied() {
    let up = Upgrades::new("mark-first");
    let contents = Contents {
        database: &up.database,
        config: None,
        access_key: None,
        web_key: None,
        admin_key: None,
        admin_name: None,
    };
    let layout = layout(at(0), "2.0.0", &contents).before_upgrade_of(up.database.clone());
    let seen = std::cell::Cell::new(false);
    OsBackups::new(|from: &Path, to: &Path| {
        let marked = BACKUPS.marked_partial(&up.folder, &up.database);
        seen.set(all(marked) == [to.parent().expect("folder")]);
        copy_text(from, to)
    })
    .write(&up.folder, &layout)
    .expect("a backup");
    assert!(seen.get());
}

#[test]
fn an_earlier_marked_backup_goes_only_if_the_new_one_holds_the_same() {
    let up = Upgrades::new("settle");
    let other = up.dir.join("other.db");
    let before = up.back_up(0, &up.database);
    std::fs::write(&up.database, "pages and more").expect("a change");
    let same = up.back_up(1, &up.database);
    let others = up.back_up(2, &other);
    let ordinary = up.back_up(3, &up.database);
    BACKUPS.unmark(&ordinary).expect("unmark");
    let new = up.back_up(4, &up.database);

    let removed = done(BACKUPS.remove_same(&up.folder, &up.database, &new));

    assert_eq!(removed, [same]);
    let kept = [before.clone(), others.clone(), ordinary, new.clone()];
    assert_eq!(BACKUPS.finished(&up.folder).expect("list"), kept);
    let marked = |database: &Path| all(BACKUPS.marked(&up.folder, database));
    assert_eq!(marked(&up.database), [before.clone(), new]);
    assert_eq!(marked(&other), [others]);
    assert_eq!(
        std::fs::read_to_string(before.join(DATABASE_FILE)).expect("read"),
        "pages"
    );
}

/// Databases of different lengths, longer than one read, are told apart at
/// their ends.
#[test]
fn databases_are_compared_to_their_last_byte() {
    let up = Upgrades::new("compare");
    let long = "p".repeat(100_000);
    let mut backups = Vec::new();
    for (n, text) in [
        long.clone(),
        long.clone(),
        format!("{long}p"),
        format!("{}q", &long[1..]),
    ]
    .iter()
    .enumerate()
    {
        std::fs::write(&up.database, text).expect("database");
        backups.push(up.back_up(n as u32, &up.database));
    }
    let same = |n: usize| {
        BACKUPS
            .same_database(&backups[0], &backups[n])
            .expect("compare")
    };
    assert_eq!([same(1), same(2), same(3)], [true, false, false]);
}

#[cfg(unix)]
#[test]
fn only_partial_folders_marked_for_the_database_are_removed() {
    let up = Upgrades::new("partial");
    let mine = up.partial(0, Some(&up.database));
    let unmarked = up.partial(1, None);
    let others = up.partial(2, Some(&up.dir.join("other.db")));
    // A marked folder by another name, and a symlink to one.
    let elsewhere = up.dir.join("elsewhere");
    let misnamed = up.folder.join("notes.partial");
    std::fs::rename(up.partial(3, Some(&up.database)), &elsewhere).expect("move");
    std::fs::rename(up.partial(3, Some(&up.database)), &misnamed).expect("move");
    let link = up.folder.join(format!("{}{PARTIAL}", name(at(4), "2.0.0")));
    std::os::unix::fs::symlink(&elsewhere, &link).expect("a symlink");
    let finished = up.back_up(5, &up.database);

    let removed = done(BACKUPS.remove_partial(&up.folder, &up.database));

    assert_eq!(removed, std::slice::from_ref(&mine));
    assert!(!mine.exists());
    for kept in [&unmarked, &others, &misnamed, &elsewhere, &finished] {
        assert!(kept.join(DATABASE_FILE).exists(), "{}", kept.display());
    }
    assert!(link.is_symlink());
}

/// A removal cut short leaves a marked partial folder, never a finished
/// backup with files missing.
#[cfg(unix)]
#[test]
fn a_removal_cut_short_is_finished_by_the_next_start() {
    let up = Upgrades::new("removal");
    let backup = up.back_up(0, &up.database);
    // A folder where a file should be stops the removal part way.
    std::fs::create_dir(backup.join("in-the-way")).expect("a folder");

    BACKUPS.remove_marked(&backup).expect_err("cut short");

    assert!(BACKUPS.finished(&up.folder).expect("list").is_empty());
    let partial = all(BACKUPS.marked_partial(&up.folder, &up.database));
    assert_eq!(partial.len(), 1);
    std::fs::remove_dir(partial[0].join("in-the-way")).expect("out of the way");
    done(BACKUPS.remove_partial(&up.folder, &up.database));
    assert_eq!(std::fs::read_dir(&up.folder).expect("list").count(), 0);
}

#[test]
fn a_missing_folder_has_nothing_marked() {
    let up = Upgrades::new("none");
    assert_eq!(
        done(BACKUPS.remove_partial(&up.folder, &up.database)),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        done(BACKUPS.unmark_all(&up.folder, &up.database)),
        Vec::<PathBuf>::new()
    );
}
