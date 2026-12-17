//! A test VFS that records which pages of a database file SQLite reads.
//!
//! It wraps the platform's default VFS (`unix` on Linux and macOS), passing
//! every call through, and notes the offset of each read of a main database
//! file while the calling thread is recording. Memory mapping is not
//! offered (the file methods are version 2), so every page SQLite uses
//! comes through `xRead`. A connection opened fresh has an empty page
//! cache, so the reads of its first statement are every page it needs.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::ffi::{c_int, c_void};
use std::sync::OnceLock;

use rusqlite::ffi;

/// The name to open a connection with to have its reads recorded.
pub const VFS_NAME: &str = "kkt_spike_trace";

thread_local! {
    /// The byte offsets of main-file reads made on this thread while
    /// recording, or `None` when not recording.
    static READS: RefCell<Option<Vec<i64>>> = const { RefCell::new(None) };
}

/// Registers the VFS once per process.
pub fn register() {
    static DONE: OnceLock<()> = OnceLock::new();
    DONE.get_or_init(|| {
        // SAFETY: `sqlite3_vfs_find(null)` initialises SQLite and returns the
        // default VFS, which lives for the whole process. The copy we make
        // is leaked, so it outlives every connection that uses it.
        unsafe {
            let real = ffi::sqlite3_vfs_find(std::ptr::null());
            assert!(!real.is_null(), "SQLite has a default VFS");
            let mut vfs: ffi::sqlite3_vfs = *real;
            vfs.szOsFile = c_int::try_from(std::mem::size_of::<TraceFile>()).expect("small struct")
                + (*real).szOsFile;
            vfs.pNext = std::ptr::null_mut();
            vfs.zName = c"kkt_spike_trace".as_ptr();
            vfs.pAppData = real.cast::<c_void>();
            vfs.xOpen = Some(x_open);
            let rc = ffi::sqlite3_vfs_register(Box::into_raw(Box::new(vfs)), 0);
            assert_eq!(rc, ffi::SQLITE_OK, "register the tracing VFS");
        }
    });
}

/// Runs `f`, returning its result and the pages (numbered from 1, as
/// SQLite numbers them) of main database files it read on this thread.
pub fn pages_read<T>(page_size: i64, f: impl FnOnce() -> T) -> (T, BTreeSet<u32>) {
    READS.with(|r| *r.borrow_mut() = Some(Vec::new()));
    let out = f();
    let offsets = READS.with(|r| r.borrow_mut().take()).unwrap_or_default();
    let pages = offsets
        .into_iter()
        .map(|o| u32::try_from(o / page_size + 1).expect("page number fits"))
        .collect();
    (out, pages)
}

/// Our file: SQLite's base record, then the real file, which SQLite
/// allocates in the same block, right after this struct.
#[repr(C)]
struct TraceFile {
    base: ffi::sqlite3_file,
    real: *mut ffi::sqlite3_file,
    main_db: bool,
}

fn real(file: *mut ffi::sqlite3_file) -> *mut ffi::sqlite3_file {
    // SAFETY: SQLite hands our methods only files opened by `x_open`.
    unsafe { (*file.cast::<TraceFile>()).real }
}

fn methods(file: *mut ffi::sqlite3_file) -> &'static ffi::sqlite3_io_methods {
    // SAFETY: the real file was opened successfully, so its methods are set
    // and are the default VFS's static table.
    unsafe { &*(*real(file)).pMethods }
}

unsafe extern "C" fn x_open(
    vfs: *mut ffi::sqlite3_vfs,
    name: ffi::sqlite3_filename,
    file: *mut ffi::sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    // SAFETY: `file` points to `szOsFile` bytes, which leave room for the
    // real file after our struct; `pAppData` is the default VFS.
    unsafe {
        let real_vfs = (*vfs).pAppData.cast::<ffi::sqlite3_vfs>();
        let ours = file.cast::<TraceFile>();
        let inner = file
            .cast::<u8>()
            .add(std::mem::size_of::<TraceFile>())
            .cast::<ffi::sqlite3_file>();
        (*ours).base.pMethods = std::ptr::null();
        (*ours).real = inner;
        (*ours).main_db = flags & ffi::SQLITE_OPEN_MAIN_DB != 0;
        let open = (*real_vfs).xOpen.expect("default VFS opens files");
        let rc = open(real_vfs, name, inner, flags, out_flags);
        if rc == ffi::SQLITE_OK && !(*inner).pMethods.is_null() {
            (*ours).base.pMethods = &METHODS;
        }
        rc
    }
}

static METHODS: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
    iVersion: 2,
    xClose: Some(x_close),
    xRead: Some(x_read),
    xWrite: Some(x_write),
    xTruncate: Some(x_truncate),
    xSync: Some(x_sync),
    xFileSize: Some(x_file_size),
    xLock: Some(x_lock),
    xUnlock: Some(x_unlock),
    xCheckReservedLock: Some(x_check_reserved_lock),
    xFileControl: Some(x_file_control),
    xSectorSize: Some(x_sector_size),
    xDeviceCharacteristics: Some(x_device_characteristics),
    xShmMap: Some(x_shm_map),
    xShmLock: Some(x_shm_lock),
    xShmBarrier: Some(x_shm_barrier),
    xShmUnmap: Some(x_shm_unmap),
    xFetch: None,
    xUnfetch: None,
};

// Each method below passes the call to the real file's method of the same
// name. SAFETY, for all of them: SQLite calls them only on a file `x_open`
// opened successfully, with the arguments its own method expects.

unsafe extern "C" fn x_close(f: *mut ffi::sqlite3_file) -> c_int {
    unsafe { methods(f).xClose.expect("xClose")(real(f)) }
}

unsafe extern "C" fn x_read(
    f: *mut ffi::sqlite3_file,
    buf: *mut c_void,
    n: c_int,
    off: i64,
) -> c_int {
    unsafe {
        if (*f.cast::<TraceFile>()).main_db {
            READS.with(|r| {
                if let Some(reads) = r.borrow_mut().as_mut() {
                    reads.push(off);
                }
            });
        }
        methods(f).xRead.expect("xRead")(real(f), buf, n, off)
    }
}

unsafe extern "C" fn x_write(
    f: *mut ffi::sqlite3_file,
    buf: *const c_void,
    n: c_int,
    off: i64,
) -> c_int {
    unsafe { methods(f).xWrite.expect("xWrite")(real(f), buf, n, off) }
}

unsafe extern "C" fn x_truncate(f: *mut ffi::sqlite3_file, size: i64) -> c_int {
    unsafe { methods(f).xTruncate.expect("xTruncate")(real(f), size) }
}

unsafe extern "C" fn x_sync(f: *mut ffi::sqlite3_file, flags: c_int) -> c_int {
    unsafe { methods(f).xSync.expect("xSync")(real(f), flags) }
}

unsafe extern "C" fn x_file_size(f: *mut ffi::sqlite3_file, size: *mut i64) -> c_int {
    unsafe { methods(f).xFileSize.expect("xFileSize")(real(f), size) }
}

unsafe extern "C" fn x_lock(f: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    unsafe { methods(f).xLock.expect("xLock")(real(f), level) }
}

unsafe extern "C" fn x_unlock(f: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    unsafe { methods(f).xUnlock.expect("xUnlock")(real(f), level) }
}

unsafe extern "C" fn x_check_reserved_lock(f: *mut ffi::sqlite3_file, out: *mut c_int) -> c_int {
    unsafe { methods(f).xCheckReservedLock.expect("xCheckReservedLock")(real(f), out) }
}

unsafe extern "C" fn x_file_control(
    f: *mut ffi::sqlite3_file,
    op: c_int,
    arg: *mut c_void,
) -> c_int {
    unsafe { methods(f).xFileControl.expect("xFileControl")(real(f), op, arg) }
}

unsafe extern "C" fn x_sector_size(f: *mut ffi::sqlite3_file) -> c_int {
    unsafe { methods(f).xSectorSize.expect("xSectorSize")(real(f)) }
}

unsafe extern "C" fn x_device_characteristics(f: *mut ffi::sqlite3_file) -> c_int {
    unsafe {
        methods(f)
            .xDeviceCharacteristics
            .expect("xDeviceCharacteristics")(real(f))
    }
}

unsafe extern "C" fn x_shm_map(
    f: *mut ffi::sqlite3_file,
    page: c_int,
    size: c_int,
    extend: c_int,
    out: *mut *mut c_void,
) -> c_int {
    unsafe {
        match methods(f).xShmMap {
            Some(map) => map(real(f), page, size, extend, out),
            None => ffi::SQLITE_IOERR,
        }
    }
}

unsafe extern "C" fn x_shm_lock(
    f: *mut ffi::sqlite3_file,
    off: c_int,
    n: c_int,
    flags: c_int,
) -> c_int {
    unsafe {
        match methods(f).xShmLock {
            Some(lock) => lock(real(f), off, n, flags),
            None => ffi::SQLITE_IOERR,
        }
    }
}

unsafe extern "C" fn x_shm_barrier(f: *mut ffi::sqlite3_file) {
    unsafe {
        if let Some(barrier) = methods(f).xShmBarrier {
            barrier(real(f));
        }
    }
}

unsafe extern "C" fn x_shm_unmap(f: *mut ffi::sqlite3_file, delete: c_int) -> c_int {
    unsafe {
        match methods(f).xShmUnmap {
            Some(unmap) => unmap(real(f), delete),
            None => ffi::SQLITE_OK,
        }
    }
}
