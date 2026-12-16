//! SQLite's own locks on a database file, taken to find the programs that
//! have the database open without the guard, and to keep them out.
//!
//! SQLite's default unix locking uses POSIX (`fcntl`) locks. A connection
//! to a WAL database holds read locks on the main file and on a byte of the
//! `-shm` file for as long as it is open. In a rollback journal mode it
//! holds one on the main file during a transaction only. A write lock on
//! those bytes is refused while another process holds such a lock, and
//! refuses them to others while it is held.
//!
//! A connection that takes no lock is neither seen nor kept out: one opened
//! `immutable=1` or with locking off, an idle one to a file in a rollback
//! journal mode, or one that has not used the database yet.
//!
//! POSIX locks belong to the process and to the file, not to a descriptor
//! or a name. They follow a renamed file. They end when the process closes
//! *any* descriptor for the file, so nothing else in the process may open
//! and close a file while it is locked here. They never conflict within one
//! process.

use std::fs::File;
use std::io;

/// A range of bytes: where it starts and how many.
struct Bytes {
    start: i64,
    len: i64,
}

/// SQLite's lock bytes in the main file: the pending byte, the reserved
/// byte and the 510 shared bytes, from 1 GiB.
const MAIN: Bytes = Bytes {
    start: 0x4000_0000,
    len: 2 + 510,
};

/// SQLite's lock bytes in the `-shm` file: eight for WAL, then the one each
/// open connection holds.
const SHM: Bytes = Bytes { start: 120, len: 9 };

/// Takes write locks on every SQLite lock byte of a main database file;
/// false if another process holds one. Held until `file` is closed.
pub(crate) fn lock_main(file: &File) -> io::Result<bool> {
    write_lock(file, MAIN)
}

/// As [`lock_main`], for a `-shm` file.
pub(crate) fn lock_shm(file: &File) -> io::Result<bool> {
    write_lock(file, SHM)
}

#[cfg(unix)]
fn write_lock(file: &File, bytes: Bytes) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    // SAFETY: `flock` is plain data for which all zeroes is a valid value.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as _;
    lock.l_whence = libc::SEEK_SET as _;
    lock.l_start = bytes.start as _;
    lock.l_len = bytes.len as _;
    // SAFETY: the descriptor is open for as long as `file` is borrowed, and
    // F_SETLK only reads the `flock` it is given during the call.
    let done = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) };
    if done != -1 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EAGAIN | libc::EACCES) => Ok(false),
        _ => Err(error),
    }
}

#[cfg(not(unix))]
fn write_lock(_: &File, _: Bytes) -> io::Result<bool> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "a staged upgrade needs SQLite's unix locks",
    ))
}
