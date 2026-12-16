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

When a new version of kkt starts and finds a database made by an older one,
it upgrades the database's tables. Before you start it, stop every other
program that uses the database, and keep them stopped until the upgrade
ends. The server refuses to upgrade a database it can see is in use.

First it backs up the database (only the database, since nothing else
changes) into `upgrade-backups` beside the database file. Then it upgrades a
copy of the database, checks it, and puts it in the original's place. The
server does not answer until this is done. It can take a minute or more for
a million messages, and the log has a line when it starts and one when it
ends. Together, the backup and the copy need free space of about 2.4 times
the database's size; the log has a warning if the disk looks too small.

The new file has the old one's owner, permissions and access list (ACL), so
the same people can use it. If the list cannot be copied, the upgrade
refuses, changes nothing and names the file: look at its list with `getfacl`
(`ls -le` on macOS), remove what cannot be copied, then upgrade again. The
backup does not get the list: it is made for the user who runs kkt alone.
On macOS, though, a backup takes on any access list its folder passes on.

Once the upgrade has succeeded, the server keeps 5 of these backups, the one
it has just made and the newest others, and removes the rest; set `upgrade_backups_kept` (or
`--upgrade-backups-kept`) to keep a different number. Backups you make with
`kkt backup` are never removed.

If the upgrade fails, the server does not start. The log says what failed
and whether the database was changed. If it was not, the version of kkt you
had before still opens it, and the server removes the backup it had just
made, so a server that is restarted again and again does not fill the disk.
If an earlier start was stopped part way and left a backup, one such backup
stays.

Stopping the server during an upgrade is safe: the next start finds the old
database or the upgraded one, never a mixture. The backup of an upgrade that
did not finish has a file named `upgrade-unfinished` in it, and is not
counted or removed as an older backup while the file is there. The next start
removes that backup only if its own new one holds exactly the same. Otherwise
it keeps it, and removes the file once its own upgrade has succeeded. From
the next upgrade on, it counts as any other. A start with nothing to upgrade
also removes the file, unless another server has the database open; then a
later start does.

The upgrade needs a disk that supports file locks (`flock`). On one that
does not, as some network disks do not, the server says so and changes
nothing; move the database to a local disk first. The locks use a small
file beside the database, named like it with `.guard` added. Leave it there.

`kkt agent revoke` and `kkt lanes import`, run on an older database before
the server has upgraded it, upgrade it on a copy too, without a backup. They
refuse while a server has that database open: restart the server on this
version, or stop it, then run the command again. To end an avatar's access
at once, hide it on the running server's web page, which revokes it too.

A service upgrade makes a full backup before restarting the service. The
running server may accept more messages after that copy. The new server
therefore also takes the database-only copy immediately before migrating.
`kkt upgrade` prints that copy's path if the database upgrade has succeeded by
then. If it is still running, or failed, `kkt upgrade` names the folder, and
`kkt service logs` shows the path and how the upgrade ended. Recording the optional highest ID
on the migration copy runs independently of the migration.

A managed Docker upgrade runs the backup command inside the old image.
Images older than rc.3 omit the ID. Their private backup directory
belongs to the container user, and the host leaves the copy as written.

Such a backup is named for the new version, which made it, but holds the
database as the older version left it.

If that backup fails, for example because the disk is full, the server does
not start, says why, and leaves the database unchanged.

kkt upgrades databases from 0.10.0 and later. A database from an earlier
version is refused, unchanged, with directions: open it with kkt 0.10
first, which upgrades it, then with this version.

## Restoring

1. Stop the server.
2. Delete the database file's own `-wal`, `-shm` and `-journal` files
   beside it, if they exist: for `kashkeshet.db` those are
   `kashkeshet.db-wal`, `kashkeshet.db-shm` and `kashkeshet.db-journal`, and
   for any other database name they follow that name (for `my.db`,
   `my.db-wal`, `my.db-shm` and `my.db-journal`). They belong to the
   database being replaced.
3. Copy the backup's `kashkeshet.db` over the database file.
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

To go back to an older version of kkt, restore a backup made by that version
or before, then start that version. A backup made before an upgrade has the
database as the older version left it. Do not run an older version on a
database a newer one has upgraded: it does not know the newer tables.

For Docker, see [Docker](docker.md#backups).
