//! Who may use the copy: the same people as may use the original, and
//! nobody else.
//!
//! The mode alone does not say who may read a file. With an access list
//! (ACL), the mode's group bits are the most that list may give, not what
//! the owning group may do, so a file given only the mode could be read by
//! people the list kept out. A new file may also inherit a list from its
//! folder.
//!
//! Everything here works on open files and never on a path: closing a
//! second descriptor for the original would end SQLite's locks on it.

use super::AttributeNotKept;
use std::fs::File;
use std::io;
use std::path::Path;

/// Why the copy does not have the original's access.
#[derive(Debug, thiserror::Error)]
pub enum AccessError {
    #[error("could not set its owner and permissions: {0}")]
    Mode(#[source] io::Error),
    #[error("could not read an access list (ACL): {0}")]
    ReadList(#[source] io::Error),
    #[error("could not set its access list (ACL): {0}")]
    SetList(#[source] io::Error),
    /// Each call succeeded, and yet it differs.
    #[error("the disk did not keep them as they were set")]
    Differs,
}

/// A file's access list, as the system gives it.
type List = Vec<u8>;

/// The system's access lists.
trait Lists {
    /// `None` where there is none, or the disk keeps none.
    fn read(&self, file: &File) -> io::Result<Option<List>>;
    /// Gives `to` the list of `from`.
    fn copy(&self, from: &File, to: &File) -> io::Result<()>;
    fn remove(&self, file: &File) -> io::Result<()>;
}

/// Takes away a list that a file or folder just made, with nothing in it
/// yet, has inherited. A mode of 0600 or 0700 then lets only its owner in.
pub(super) fn only_the_owner(file: &File) -> Result<(), AccessError> {
    let lists = system::Lists;
    if lists.read(file).map_err(AccessError::ReadList)?.is_some() {
        lists.remove(file).map_err(AccessError::SetList)?;
    }
    match lists.read(file).map_err(AccessError::ReadList)? {
        None => Ok(()),
        Some(_) => Err(AccessError::Differs),
    }
}

/// Whether `file` has an access list.
pub(super) fn has_list(file: &File) -> Result<bool, AccessError> {
    Ok(system::Lists
        .read(file)
        .map_err(AccessError::ReadList)?
        .is_some())
}

/// Gives `to`, a file this process made, the access list of `from`.
pub(super) fn give_list(from: &File, to: &File) -> Result<(), AccessError> {
    system::Lists.copy(from, to).map_err(AccessError::SetList)
}

/// Gives `path`, a file or folder this process made, an access list that
/// lets its owner delete it and says nothing else, in place of any it had.
/// On macOS an entry on the file itself decides before any of its folder's,
/// so neither a list kkt copied onto the file nor one on the folder can then
/// keep it there, and an owner may always change a file's list. Elsewhere a
/// list does not decide who may delete a file. It is not opened. Missing is
/// fine.
pub(super) fn let_owner_remove(path: &Path) -> io::Result<()> {
    system::let_owner_remove(path)
}

/// Takes away any access list of `path`, a file this process made, so
/// that its folder alone decides who may delete it. Missing is fine.
pub(super) fn clear_list(path: &Path) -> io::Result<()> {
    system::clear_list(path)
}

/// The entries of the access list of `path` that deny something, each as
/// `chmod +a` and `chmod -a` take it, such as `everyone deny delete`. Empty
/// if it has none, or they cannot be read.
pub(super) fn denials(path: &Path) -> Vec<String> {
    system::denials(path)
}

/// Whether `path` is marked so that nobody may replace or remove it, or
/// change what a folder holds: immutable or append-only. It is opened on
/// Linux, so nothing in this process may hold SQLite's locks on it.
pub(super) fn fixed(path: &Path) -> io::Result<bool> {
    system::fixed(path)
}

/// Gives `to` the owner, mode and access list of `from`, checks that it has
/// them, and gives it the other extended attributes too. Returns those it
/// could not.
pub(super) fn keep(from: &File, to: &File) -> Result<Vec<AttributeNotKept>, AccessError> {
    keep_with(&system::Lists, from, to)
}

fn keep_with(
    lists: &impl Lists,
    from: &File,
    to: &File,
) -> Result<Vec<AttributeNotKept>, AccessError> {
    let as_was = from.metadata().map_err(AccessError::Mode)?;
    let list = lists.read(from).map_err(AccessError::ReadList)?;

    // A change of owner may drop attributes, and the mode may stop this
    // process from writing them. The mode also changes a list, so the list
    // is last.
    own(to, &as_was).map_err(AccessError::Mode)?;
    let not_kept = copy_attributes(from, to);
    to.set_permissions(as_was.permissions())
        .map_err(AccessError::Mode)?;
    if lists.read(to).map_err(AccessError::ReadList)? != list {
        match list {
            Some(_) => lists.copy(from, to),
            None => lists.remove(to),
        }
        .map_err(AccessError::SetList)?;
    }

    let now = to.metadata().map_err(AccessError::Mode)?;
    let same = same_owner_and_mode(&now, &as_was)
        && lists.read(to).map_err(AccessError::ReadList)? == list;
    if same {
        Ok(not_kept)
    } else {
        Err(AccessError::Differs)
    }
}

#[cfg(unix)]
fn own(file: &File, as_was: &std::fs::Metadata) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, fchown};
    let now = file.metadata()?;
    if (now.uid(), now.gid()) == (as_was.uid(), as_was.gid()) {
        return Ok(());
    }
    fchown(file, Some(as_was.uid()), Some(as_was.gid()))
}

#[cfg(unix)]
fn same_owner_and_mode(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (a.uid(), a.gid(), a.mode()) == (b.uid(), b.gid(), b.mode())
}

#[cfg(not(unix))]
fn own(_: &File, _: &std::fs::Metadata) -> io::Result<()> {
    Ok(())
}

#[cfg(not(unix))]
fn same_owner_and_mode(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    a.permissions() == b.permissions()
}

/// Gives `to` the extended attributes of `from` that decide nothing about
/// who may use it, and returns those it could not.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn copy_attributes(from: &File, to: &File) -> Vec<AttributeNotKept> {
    copy_attributes_with(&system::Attributes, from, to)
}

/// The system's extended attributes.
#[cfg(any(target_os = "linux", target_os = "macos"))]
trait Attributes {
    fn names(&self, file: &File) -> io::Result<Vec<std::ffi::CString>>;
    /// `None` where it has none of that name.
    fn get(&self, file: &File, name: &std::ffi::CStr) -> io::Result<Option<Vec<u8>>>;
    fn set(&self, file: &File, name: &std::ffi::CStr, value: &[u8]) -> io::Result<()>;
    /// Copied with the list, or the system's own for each file.
    fn kept_apart(&self, name: &std::ffi::CStr) -> bool;
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn copy_attributes_with(
    attributes: &impl Attributes,
    from: &File,
    to: &File,
) -> Vec<AttributeNotKept> {
    use std::ffi::CStr;
    let copy = |name: &CStr| match attributes.get(from, name)? {
        Some(value) if attributes.get(to, name)?.as_ref() != Some(&value) => {
            attributes.set(to, name, &value)
        }
        _ => Ok(()),
    };
    let names = match attributes.names(from) {
        Ok(names) => names,
        Err(e) => return vec![AttributeNotKept::Unlisted(e)],
    };
    names
        .into_iter()
        .filter(|name| !attributes.kept_apart(name))
        .filter_map(|name| {
            copy(&name).err().map(|source| AttributeNotKept::One {
                name: name.to_string_lossy().into_owned(),
                source,
            })
        })
        .collect()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn copy_attributes(_: &File, _: &File) -> Vec<AttributeNotKept> {
    Vec::new()
}

/// The names in a list the system gives, each ending in a zero byte.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn names_in(list: &[u8]) -> Vec<std::ffi::CString> {
    list.split_inclusive(|b| *b == 0)
        .filter_map(|name| std::ffi::CStr::from_bytes_with_nul(name).ok())
        .map(std::ffi::CStr::to_owned)
        .collect()
}

/// What `call` writes: asked for its size first, and again if it has grown
/// in between.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn sized(call: impl Fn(*mut u8, usize) -> isize) -> io::Result<Vec<u8>> {
    loop {
        let size = length(call(std::ptr::null_mut(), 0))?;
        let mut buffer = vec![0; size];
        if size == 0 {
            return Ok(buffer);
        }
        match length(call(buffer.as_mut_ptr(), size)) {
            Ok(written) => {
                buffer.truncate(written);
                return Ok(buffer);
            }
            Err(e) if e.raw_os_error() == Some(libc::ERANGE) => {}
            Err(e) => return Err(e),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn length(returned: isize) -> io::Result<usize> {
    usize::try_from(returned).map_err(|_| io::Error::last_os_error())
}

/// Linux keeps an access list in an extended attribute.
#[cfg(target_os = "linux")]
mod system {
    use super::{List, names_in, sized};
    use std::ffi::{CStr, CString};
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::path::Path;

    /// The POSIX list, and the one a file on NFS version 4 has instead.
    const LISTS: [&CStr; 2] = [c"system.posix_acl_access", c"system.nfs4_acl"];
    /// Signatures over a file's contents and attributes, which would be
    /// wrong for another file. The system makes its own.
    const SIGNATURES: [&CStr; 2] = [c"security.ima", c"security.evm"];

    pub(super) struct Lists;

    impl super::Lists for Lists {
        fn read(&self, file: &File) -> io::Result<Option<List>> {
            let mut all = List::new();
            for name in LISTS {
                if let Some(value) = get(file, name)? {
                    all.extend(name.to_bytes_with_nul());
                    all.extend(value);
                }
            }
            Ok((!all.is_empty()).then_some(all))
        }

        fn copy(&self, from: &File, to: &File) -> io::Result<()> {
            for name in LISTS {
                match get(from, name)? {
                    Some(value) => set(to, name, &value)?,
                    None => remove(to, name)?,
                }
            }
            Ok(())
        }

        fn remove(&self, file: &File) -> io::Result<()> {
            LISTS.into_iter().try_for_each(|name| remove(file, name))
        }
    }

    /// Copied with the list, or made by the system for each file.
    pub(super) fn kept_apart(name: &CStr) -> bool {
        LISTS.contains(&name) || SIGNATURES.contains(&name)
    }

    pub(super) fn fixed(path: &Path) -> io::Result<bool> {
        /// From `<linux/fs.h>`.
        const FS_IMMUTABLE_FL: libc::c_int = 0x10;
        const FS_APPEND_FL: libc::c_int = 0x20;
        let file = File::open(path)?;
        let mut flags: libc::c_int = 0;
        // SAFETY: the descriptor is open while `file` is, and the call
        // writes one int, which `flags` is.
        let done = unsafe { libc::ioctl(file.as_raw_fd(), libc::FS_IOC_GETFLAGS, &raw mut flags) };
        match succeeded(done) {
            Ok(()) => Ok(flags & (FS_IMMUTABLE_FL | FS_APPEND_FL) != 0),
            // A file system that keeps no such flags.
            Err(e)
                if matches!(e.raw_os_error(), Some(libc::ENOTTY | libc::EINVAL))
                    || unsupported(&e) =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    /// Only the folder decides who may remove a file. A disk shared by NFS
    /// version 4 may have rules of its own, which this does not change.
    pub(super) fn let_owner_remove(_: &Path) -> io::Result<()> {
        Ok(())
    }

    pub(super) fn clear_list(_: &Path) -> io::Result<()> {
        Ok(())
    }

    /// No entry denies: one only grants less.
    pub(super) fn denials(_: &Path) -> Vec<String> {
        Vec::new()
    }

    pub(super) struct Attributes;

    impl super::Attributes for Attributes {
        fn names(&self, file: &File) -> io::Result<Vec<CString>> {
            names(file)
        }
        fn get(&self, file: &File, name: &CStr) -> io::Result<Option<Vec<u8>>> {
            get(file, name)
        }
        fn set(&self, file: &File, name: &CStr, value: &[u8]) -> io::Result<()> {
            set(file, name, value)
        }
        fn kept_apart(&self, name: &CStr) -> bool {
            kept_apart(name)
        }
    }

    pub(super) fn get(file: &File, name: &CStr) -> io::Result<Option<Vec<u8>>> {
        let read = sized(|buffer, size| {
            // SAFETY: the descriptor is open while `file` is borrowed, the
            // name ends in a zero byte, and at most `size` bytes are
            // written to `buffer`, which has that many.
            unsafe { libc::fgetxattr(file.as_raw_fd(), name.as_ptr(), buffer.cast(), size) }
        });
        match read {
            Ok(value) => Ok(Some(value)),
            Err(e) if e.raw_os_error() == Some(libc::ENODATA) || unsupported(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub(super) fn names(file: &File) -> io::Result<Vec<CString>> {
        let read = sized(|buffer, size| {
            // SAFETY: as in `get`, with no name.
            unsafe { libc::flistxattr(file.as_raw_fd(), buffer.cast(), size) }
        });
        match read {
            Ok(names) => Ok(names_in(&names)),
            Err(e) if unsupported(&e) => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    pub(super) fn set(file: &File, name: &CStr, value: &[u8]) -> io::Result<()> {
        // SAFETY: as in `get`; `value` is only read, for its own length.
        let done = unsafe {
            libc::fsetxattr(
                file.as_raw_fd(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        };
        succeeded(done)
    }

    /// One that is not there is fine.
    fn remove(file: &File, name: &CStr) -> io::Result<()> {
        // SAFETY: as in `get`, with no buffer.
        let done = unsafe { libc::fremovexattr(file.as_raw_fd(), name.as_ptr()) };
        match succeeded(done) {
            Err(e) if e.raw_os_error() == Some(libc::ENODATA) || unsupported(&e) => Ok(()),
            done => done,
        }
    }

    fn succeeded(done: libc::c_int) -> io::Result<()> {
        if done == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// The disk keeps no such attributes.
    fn unsupported(e: &io::Error) -> bool {
        e.raw_os_error() == Some(libc::EOPNOTSUPP)
    }
}

/// macOS has calls of its own for access lists.
#[cfg(target_os = "macos")]
mod system {
    use super::{List, names_in, sized};
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr::NonNull;

    /// From `<sys/acl.h>`.
    const ACL_TYPE_EXTENDED: c_int = 0x100;
    const ACL_EXTENDED_ALLOW: c_int = 1;
    const ACL_DELETE: c_int = 1 << 4;

    // SAFETY: these are `<sys/acl.h>`'s declarations, in the system library
    // every program on macOS is linked to.
    unsafe extern "C" {
        fn acl_init(count: c_int) -> *mut c_void;
        fn acl_free(object: *mut c_void) -> c_int;
        fn acl_get_fd_np(fd: c_int, kind: c_int) -> *mut c_void;
        fn acl_set_fd_np(fd: c_int, acl: *mut c_void, kind: c_int) -> c_int;
        fn acl_set_link_np(path: *const c_char, kind: c_int, acl: *mut c_void) -> c_int;
        fn acl_get_link_np(path: *const c_char, kind: c_int) -> *mut c_void;
        fn acl_create_entry(acl: *mut *mut c_void, entry: *mut *mut c_void) -> c_int;
        fn acl_set_tag_type(entry: *mut c_void, tag: c_int) -> c_int;
        fn acl_set_qualifier(entry: *mut c_void, qualifier: *const c_void) -> c_int;
        fn acl_get_permset(entry: *mut c_void, permset: *mut *mut c_void) -> c_int;
        fn acl_add_perm(permset: *mut c_void, perm: c_int) -> c_int;
        fn acl_set_permset(entry: *mut c_void, permset: *mut c_void) -> c_int;
        /// From `<membership.h>`; returns an error number, not -1.
        fn mbr_uid_to_uuid(uid: libc::uid_t, uuid: *mut u8) -> c_int;
        fn acl_to_text(acl: *mut c_void, length: *mut isize) -> *mut c_char;
    }

    /// Something the calls above allocated.
    struct Allocated(NonNull<c_void>);

    impl Allocated {
        fn new(object: *mut c_void) -> io::Result<Allocated> {
            NonNull::new(object)
                .map(Allocated)
                .ok_or_else(io::Error::last_os_error)
        }
    }

    impl Drop for Allocated {
        fn drop(&mut self) {
            // SAFETY: the calls above allocated it, and it is freed once.
            unsafe { acl_free(self.0.as_ptr()) };
        }
    }

    pub(super) struct Lists;

    impl super::Lists for Lists {
        fn read(&self, file: &File) -> io::Result<Option<List>> {
            let Some(acl) = get_list(file)? else {
                return Ok(None);
            };
            // SAFETY: `acl` is a list, and a null length is allowed.
            let text = unsafe { acl_to_text(acl.0.as_ptr(), std::ptr::null_mut()) };
            let text = Allocated::new(text.cast())?;
            // SAFETY: the text ends in a zero byte and lives until the end
            // of this function.
            let text = unsafe { CStr::from_ptr(text.0.as_ptr().cast()) }.to_bytes();
            // One heading line, then a line for each entry.
            let empty = text.trim_ascii() == b"!#acl 1";
            Ok((!empty).then(|| text.to_vec()))
        }

        fn copy(&self, from: &File, to: &File) -> io::Result<()> {
            match get_list(from)? {
                Some(acl) => set_list(to, &acl),
                None => self.remove(to),
            }
        }

        fn remove(&self, file: &File) -> io::Result<()> {
            // SAFETY: it takes a number and allocates a list with no entry.
            set_list(file, &Allocated::new(unsafe { acl_init(1) })?)
        }
    }

    fn get_list(file: &File) -> io::Result<Option<Allocated>> {
        // SAFETY: the descriptor is open while `file` is borrowed.
        match Allocated::new(unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) }) {
            Ok(acl) => Ok(Some(acl)),
            // No list, or a disk that keeps none.
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTSUP)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn set_list(file: &File, acl: &Allocated) -> io::Result<()> {
        // SAFETY: as in `get_list`, and `acl` is a list.
        let done = unsafe { acl_set_fd_np(file.as_raw_fd(), acl.0.as_ptr(), ACL_TYPE_EXTENDED) };
        succeeded(done)
    }

    /// A list with one entry: this process's user may delete.
    fn owner_may_delete() -> io::Result<Allocated> {
        let mut uuid = [0_u8; 16];
        // SAFETY: it writes 16 bytes, which `uuid` has.
        let found = unsafe { mbr_uid_to_uuid(libc::geteuid(), uuid.as_mut_ptr()) };
        if found != 0 {
            return Err(io::Error::from_raw_os_error(found));
        }
        // SAFETY: it takes a number and allocates a list with no entry.
        let mut list = Allocated::new(unsafe { acl_init(1) })?;
        let mut raw = list.0.as_ptr();
        let mut entry = std::ptr::null_mut();
        // SAFETY: `raw` is a list, which the call may move, and `entry`
        // receives an entry in it.
        let made = unsafe { acl_create_entry(&raw mut raw, &raw mut entry) };
        // The list as it now is, to be freed whatever comes next.
        list.0 = NonNull::new(raw).ok_or_else(io::Error::last_os_error)?;
        succeeded(made)?;
        let mut permissions = std::ptr::null_mut();
        // SAFETY: `entry` is in the list, `uuid` is the 16 bytes the
        // qualifier of a user's entry is, and the set belongs to the entry.
        unsafe {
            succeeded(acl_set_tag_type(entry, ACL_EXTENDED_ALLOW))?;
            succeeded(acl_set_qualifier(entry, uuid.as_ptr().cast()))?;
            succeeded(acl_get_permset(entry, &raw mut permissions))?;
            succeeded(acl_add_perm(permissions, ACL_DELETE))?;
            succeeded(acl_set_permset(entry, permissions))?;
        }
        Ok(list)
    }

    fn c_path(path: &Path) -> io::Result<CString> {
        Ok(CString::new(path.as_os_str().as_bytes())?)
    }

    /// Not a symlink's target: the file this process made.
    pub(super) fn let_owner_remove(path: &Path) -> io::Result<()> {
        set_link_list(path, &owner_may_delete()?)
    }

    pub(super) fn clear_list(path: &Path) -> io::Result<()> {
        // SAFETY: it takes a number and allocates a list with no entry.
        let empty = Allocated::new(unsafe { acl_init(1) })?;
        set_link_list(path, &empty)
    }

    fn set_link_list(path: &Path, list: &Allocated) -> io::Result<()> {
        let path = c_path(path)?;
        // SAFETY: the path ends in a zero byte, and `list` is a list.
        let done = unsafe { acl_set_link_np(path.as_ptr(), ACL_TYPE_EXTENDED, list.0.as_ptr()) };
        match succeeded(done) {
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTSUP)) => Ok(()),
            done => done,
        }
    }

    pub(super) fn denials(path: &Path) -> Vec<String> {
        list_text(path).unwrap_or_default()
    }

    fn list_text(path: &Path) -> Option<Vec<String>> {
        let path = c_path(path).ok()?;
        // SAFETY: the path ends in a zero byte.
        let list =
            Allocated::new(unsafe { acl_get_link_np(path.as_ptr(), ACL_TYPE_EXTENDED) }).ok()?;
        // SAFETY: `list` is a list, and a null length is allowed.
        let text =
            Allocated::new(unsafe { acl_to_text(list.0.as_ptr(), std::ptr::null_mut()) }.cast())
                .ok()?;
        // SAFETY: the text ends in a zero byte and lives while `text` does.
        let text = unsafe { CStr::from_ptr(text.0.as_ptr().cast()) }.to_string_lossy();
        // After the heading line, an entry a line: its kind, the ID and
        // name of whom it is for, a number, whether it allows or denies, and
        // what, such as `group:ABCD…:everyone:12:deny:delete`.
        Some(
            text.lines()
                .skip(1)
                .filter_map(|line| match line.split(':').collect::<Vec<_>>()[..] {
                    [_, _, name, _, "deny", what] => Some(format!("{name} deny {what}")),
                    _ => None,
                })
                .collect(),
        )
    }

    pub(super) struct Attributes;

    impl super::Attributes for Attributes {
        fn names(&self, file: &File) -> io::Result<Vec<CString>> {
            names(file)
        }
        fn get(&self, file: &File, name: &CStr) -> io::Result<Option<Vec<u8>>> {
            get(file, name)
        }
        fn set(&self, file: &File, name: &CStr, value: &[u8]) -> io::Result<()> {
            set(file, name, value)
        }
        fn kept_apart(&self, name: &CStr) -> bool {
            kept_apart(name)
        }
    }

    pub(super) fn fixed(path: &Path) -> io::Result<bool> {
        use std::os::macos::fs::MetadataExt;
        let flags = std::fs::symlink_metadata(path)?.st_flags();
        let fixed = libc::UF_IMMUTABLE | libc::UF_APPEND | libc::SF_IMMUTABLE | libc::SF_APPEND;
        Ok(flags & fixed != 0)
    }

    /// The attributes that hold the access list and others the system
    /// keeps for itself.
    pub(super) fn kept_apart(name: &CStr) -> bool {
        name.to_bytes().starts_with(b"com.apple.system.")
    }

    pub(super) fn get(file: &File, name: &CStr) -> io::Result<Option<Vec<u8>>> {
        let read = sized(|buffer, size| {
            // SAFETY: the descriptor is open while `file` is borrowed, the
            // name ends in a zero byte, and at most `size` bytes are
            // written to `buffer`, which has that many.
            unsafe { libc::fgetxattr(file.as_raw_fd(), name.as_ptr(), buffer.cast(), size, 0, 0) }
        });
        match read {
            Ok(value) => Ok(Some(value)),
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOATTR | libc::ENOTSUP)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub(super) fn names(file: &File) -> io::Result<Vec<CString>> {
        let read = sized(|buffer, size| {
            // SAFETY: as in `get`, with no name.
            unsafe { libc::flistxattr(file.as_raw_fd(), buffer.cast(), size, 0) }
        });
        match read {
            Ok(names) => Ok(names_in(&names)),
            Err(e) if e.raw_os_error() == Some(libc::ENOTSUP) => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    pub(super) fn set(file: &File, name: &CStr, value: &[u8]) -> io::Result<()> {
        // SAFETY: as in `get`; `value` is only read, for its own length.
        let done = unsafe {
            libc::fsetxattr(
                file.as_raw_fd(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                0,
            )
        };
        succeeded(done)
    }

    fn succeeded(done: c_int) -> io::Result<()> {
        if done == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod system {
    use super::List;
    use std::fs::File;
    use std::io;
    use std::path::Path;

    pub(super) struct Lists;

    impl super::Lists for Lists {
        fn read(&self, _: &File) -> io::Result<Option<List>> {
            Ok(None)
        }

        fn copy(&self, _: &File, _: &File) -> io::Result<()> {
            Ok(())
        }

        fn remove(&self, _: &File) -> io::Result<()> {
            Ok(())
        }
    }

    pub(super) fn let_owner_remove(_: &Path) -> io::Result<()> {
        Ok(())
    }

    pub(super) fn clear_list(_: &Path) -> io::Result<()> {
        Ok(())
    }

    pub(super) fn denials(_: &Path) -> Vec<String> {
        Vec::new()
    }

    pub(super) fn fixed(_: &Path) -> io::Result<bool> {
        Ok(false)
    }
}

#[cfg(all(test, unix))]
mod tests;
