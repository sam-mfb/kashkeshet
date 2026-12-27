# Backups

## Making a backup

```
kkt backup ~/kkt-backups
```

This writes a new folder inside `~/kkt-backups` (created if missing), named
for the time and the kkt version that wrote it, such as
`kkt-20261028T131500.123Z-v0.8.0`. Names sort by time. The folder holds:

- `kashkeshet.db`: a copy of the database
- `config.toml`: a copy of the config file, if there is one
- `access-key`: a copy of the agents' access key, if the server uses one
- `web-key`: a copy of the operator web key, if it has been created
- `admin-key`: a copy of the admin agent's key, if the server has one
- `admin-key.name`: a copy of the admin key's name file, if it has one
- `about.txt`: when the backup was made, by which version, where each
  file came from, and the highest message ID in the copied database

It is safe while the server runs. The database is copied with SQLite's
online backup, which gives the database as it was at one moment even while
agents write, and the copy is checked before the command finishes. Never back
up the database by copying its file: a copy made during a write can be
broken.

kkt reads the highest message ID from the finished copy, including older
schemas with a readable message ID column. A database with zero messages
has no ID to record. If the read or the append to `about.txt` fails, kkt
reports why and the completed backup remains usable.

New backup directories are mode 0700 on Unix. kkt creates every file
inside at mode 0600, including the database, configuration and metadata.
On macOS, a backup inherits access control lists from its destination
folder.

After `kkt setup`, `kkt backup` follows the saved mode: it backs up the
service's database or asks the managed Docker server to back up and copies
the result to the host folder you named. With Docker, `kkt backup` without
a folder keeps the result in the managed `docker/backups` folder only;
with a service or no setup record, the destination folder is required. On a client machine,
give a destination folder and use `--db` or `--config` to select a local
server. With `--db` alone and no `--config`, kkt backs up only the database
and skips default config and key files, printing a note that it did so; with
`--config`, it copies that config file and only the keys it names. With
neither flag, run the backup on the server machine.

Without a setup record, `kkt backup` uses the database, config file and keys
that `kkt serve` would use. Give `--db` or `--config` if the server uses
others.

## Before an upgrade

Stop any other server or command using the database before starting an
upgrade. Keep them stopped until the new server is ready. The server refuses
to upgrade a database it finds in use, and keeps a program that uses
SQLite's locks out until the upgraded database is in the file. A program
that waits through the upgrade, such as an SQLite client with a busy
timeout, then reads the upgraded database. The upgrade writes into the
database file itself, so a hard link to it names the upgraded database
too. An upgrade needs a filesystem that
supports `flock`. If the server reports that locks are unsupported, move
the database to a local disk. Leave the database's `.guard` file in place.

On startup, the server backs up the old database to `upgrade-backups`
beside the database file. It then migrates a separate copy in
`<database>.staging`, checks it and writes it back into the original
database file in one SQLite transaction. If the server stops part way
through, the file and the log SQLite keeps beside it (`<database>-wal`)
hold the old database or the upgraded one, never part of each. Any SQLite
program that opens the database by its own path reads it whole; one that
opens it read-only may need to create `<database>-shm` beside it, so its
directory must be writable. The next start of kkt writes the log into the
file and finishes the upgrade. Start kkt once, or open the database by its
own path, before you use a hard link to it: SQLite finds the log by the
path it was given, so a hard link would read the file without it.
The server begins answering requests after the upgrade finishes. The server
log shows the backup path and when the migration starts and finishes.

The upgraded database is in the same file, which keeps its owner, group,
permissions, access control list (ACL) and other extended attributes. One
exception: Linux clears a set-user-ID or set-group-ID bit on a file that is
written to. kkt sets the bits back when the upgrade finishes, but not if the
upgrade is interrupted while it writes into the file.

kkt refuses an upgrade it could not finish before it makes a backup or a
copy. It opens the database file for writing. Then, using only the name of
its staging folder (`<database>.staging`), it makes a file beside the
database and removes it, and makes the staging folder and removes it, as
the upgrade will. It refuses where the database file's permissions or ACL
deny writing to it (`everyone deny write`, say, on macOS), where its
directory's ACL denies adding or deleting files (`everyone deny add_file`
or `delete_child`), or where the file or its directory is marked immutable
or append-only (`chflags` on macOS, `chattr` on Linux). The error says
what to change. Change it, let kkt upgrade, then change it back.

kkt can always remove the files an upgrade makes in its staging folder,
whatever ACL they were given or their directory has. Beside the database
it touches only the staging folder's name, and SQLite makes and removes
the write-back's log (`<database>-wal`) as it does for any database in WAL
mode; the database's directory must let it, as it must for kkt to serve. If something there cannot be removed even
so, every start stops, and its error names it, the ACL entry that denies
it where there is one, and how to remove it. A start killed between
making its check file at `<database>.staging` and writing kkt's mark in it
leaves an empty file there, which kkt cannot tell from one of yours: it
keeps the file and asks you to move it.

The first thing kkt puts in a staging folder it makes is a file holding its
mark. It removes a folder at `<database>.staging` only if that mark is
there, and then only the files it makes there, and the folder once they are
gone. A folder with no mark, empty or not, or one that holds anything else,
kkt leaves as it is: every start stops, names it, and asks you to move it.
That includes a folder left by an interrupted upgrade of 2.0.0-rc.1, which
made no mark, and the empty folder left by a start killed between making
the folder and writing its mark.

Allow free space for the backup, the staged copy, and the log the copy is
written back through, which SQLite keeps beside the database until the
upgrade finishes. For a million messages these took 3.8 times the size of
the database at their peak. The server warns if available space on the
database disk is below about 4 times the combined size of the database file
and its WAL. The upgraded database file
can be about twice its old size, because SQLite keeps the space the old
tables used and fills it as the database grows. If `upgrade-backups` is on a
separate disk, check the available space there as well. A backup or upgrade
failure stops startup. If the backup fails, the old schema stays in place.
If the migration fails, check the log before deciding whether to restore.

These measurements are for the migration on a copy of a generated 1.1.0
database, using a release build with SQLite in rollback journal mode. Total
startup also includes making the backup, copying the database and writing
the upgraded copy back into the original. For a million messages, the server can take a minute or more
to start. See [the migration benchmark](https://github.com/sam-mfb/kashkeshet/pull/734).

| Messages | Time to migrate the copy |
|---:|---:|
| 100,000 | 3.70 seconds |
| 300,000 | 11.51 seconds |
| 1,000,000 | 39.33 seconds |

After a successful upgrade, the server keeps the backup it just made and
the newest eligible older backups, five in total by default. The new backup
counts toward this limit and is kept even if other backups have later
timestamps. To set a different limit, use `upgrade_backups_kept` or
`--upgrade-backups-kept`. Backups you make with `kkt backup` are kept
separately.

The file `upgrade-unfinished` marks a backup whose upgrade is unfinished
or whose backup cleanup is still in progress. Pruning skips marked backups
from earlier starts and leaves them outside the retention count. A retry
may replace an earlier marked backup with its own complete copy if the
database files match byte for byte. It keeps earlier marked backups that
differ and clears the marks for its database after a successful upgrade
and pruning.

After an interrupted upgrade, the next start clears the staging area and
retries if the database still needs an upgrade. A start with no upgrade
pending also clears its database's marks if it can take the upgrade lock.
If another server has the database open or the lock is otherwise
unavailable, a later start can clear the marks.

A service upgrade makes a full backup before restarting the service. The
running server may accept more messages after that copy. The new server
therefore also takes the database-only copy immediately before migrating.
`kkt upgrade` reports the path of a new migration backup only once the
upgrade has finished and the backup is kept. If the service is still
upgrading when the command checks, or if the upgrade failed, it names the
directory and points to `kkt service logs`. The log shows how the upgrade
ended and the backup's path if a copy was kept. Recording the optional
highest ID on the migration copy runs independently of the migration.

A managed Docker upgrade runs the backup command inside the old image.
Images older than rc.3 omit the ID. Their private backup directory
belongs to the container user, and the host leaves the copy as written.

Such a backup is named for the new version, which made it, but holds the
database as the older version left it.

kkt upgrades databases from 0.10.0 and later. A database from an earlier
version is refused, unchanged, with directions: open it with kkt 0.10
first, which upgrades it, then with this version.

### Local commands on a 1.1.0 database

`kkt agent list`, `kkt agent revoke`, `kkt lanes export`, `kkt lanes import`,
and the local lane import in `kkt setup --lanes` refuse to upgrade a
database while a 1.1.0 server has it open. Restart the server on the new
version or stop it, then run the command again. To revoke an avatar
immediately, hide it on the running server's web page.

With the server stopped, these commands use the same database-only
backup and staged upgrade as `kkt serve`. The backup goes in
`upgrade-backups` beside the database. The commands print the backup
path, upgrade progress, and attribute warnings on standard error.
They stop before migrating if the serve config file is unreadable or
the backup fails. They use `upgrade_backups_kept` from the selected
config file. When there is no config file or retention setting, they
keep five backups.

If the database is already current, the local commands run as usual
and leave any marks from an interrupted upgrade for `kkt serve`.
`kkt backup` and `kkt watch` never upgrade the database.

## Restoring

1. Stop the server and any other command using the database.
2. Remove the database's `-wal`, `-shm` and `-journal` files, if present.
   For `kashkeshet.db`, remove `kashkeshet.db-wal`, `kashkeshet.db-shm` and
   `kashkeshet.db-journal` beside it. For a custom database name, add the
   same suffixes to that name. If a `.staging` directory is beside it
   (`kashkeshet.db.staging`) and holds no `made-by-kkt` file, or holds
   files you do not recognize, move it elsewhere rather than removing it:
   it may hold your files. kkt removes its own when the server starts.
3. Copy the backup's `kashkeshet.db` over the database file. If the copy
   fails, keep the server stopped and retry the restore.
4. If the config or keys were lost too, restore the backup's `config.toml`,
   `access-key` and `web-key` to their respective source paths listed in
   `about.txt` before starting the server. The web key lives beside the access
   key. Restore both keys to preserve the agents' access and the operator
   credential; otherwise startup generates a new missing web key. If the
   backup has an `admin-key`, restore it beside them too; without it the
   server has no admin endpoint. Restore its `admin-key.name` with it;
   without the name, the admin key may only read.
5. Start the server.

A restored database gives out message IDs again from the backup's highest
ID, so new messages can have IDs that a watcher has already seen. A
`kkt watch` whose state file holds a higher ID will skip those messages.
Before restarting such a watch, delete its state file, and give
`--after-id` with the backup's highest message ID, which its `about.txt`
records as `highest message ID`. If the line is absent (an older image,
zero messages, an interrupted metadata write, or an unreadable ID), use
`--after-id 0` to replay from the beginning without skipping messages.
Previously seen messages can repeat. Omit `--after-id` to start after the
latest message instead (see [Waiting](waiting.md)).

## Returning to 1.1.0

Stop the server before switching versions. If the upgrade log says the
database was unchanged, reinstall the [1.1.0 binary](releases.md#installing-110)
and start it with the existing database. If the failed attempt made a
migration backup, the server removes it unless it replaced an identical
earlier backup, and the log says so.

An upgraded database requires the newer version of kkt. If 1.1.0 opens
the upgraded file, startup stops with
`the database's core tables are at version 3, newer than this version knows (2)`.
If the log says the database was upgraded, or you cannot tell whether it
changed, keep the server stopped and [restore the database](#restoring)
before starting 1.1.0. Use the database-only backup in `upgrade-backups`
made just before the upgrade, or a full backup taken on 1.1.0. The
database-only backup is named for the version that made the copy and
still holds the 1.1.0 schema. The restored database contains the messages
and other changes recorded up to the backup.

For containers, follow [the Docker restore steps](docker.md#rolling-back-a-kkt-backup-copy)
with `KKT_VERSION=1.1.0`.
