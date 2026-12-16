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
    let not_kept = system::copy_attributes(from, to);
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

/// Linux keeps an access list in an extended attribute.
#[cfg(target_os = "linux")]
mod system {
    use super::{AttributeNotKept, List};
    use std::ffi::{CStr, CString};
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;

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

    pub(super) fn copy_attributes(from: &File, to: &File) -> Vec<AttributeNotKept> {
        let names = match names(from) {
            Ok(names) => names,
            Err(e) => return vec![AttributeNotKept::Unlisted(e)],
        };
        names
            .into_iter()
            .filter(|name| {
                let name = name.as_c_str();
                !LISTS.contains(&name) && !SIGNATURES.contains(&name)
            })
            .filter_map(|name| {
                copy_attribute(from, to, &name)
                    .err()
                    .map(|source| AttributeNotKept::One {
                        name: name.to_string_lossy().into_owned(),
                        source,
                    })
            })
            .collect()
    }

    fn copy_attribute(from: &File, to: &File, name: &CStr) -> io::Result<()> {
        match get(from, name)? {
            Some(value) if get(to, name)?.as_ref() != Some(&value) => set(to, name, &value),
            _ => Ok(()),
        }
    }

    fn get(file: &File, name: &CStr) -> io::Result<Option<Vec<u8>>> {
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

    fn names(file: &File) -> io::Result<Vec<CString>> {
        let read = sized(|buffer, size| {
            // SAFETY: as in `get`, with no name.
            unsafe { libc::flistxattr(file.as_raw_fd(), buffer.cast(), size) }
        });
        match read {
            Ok(names) => Ok(names
                .split_inclusive(|b| *b == 0)
                .filter_map(|name| CStr::from_bytes_with_nul(name).ok())
                .map(CStr::to_owned)
                .collect()),
            Err(e) if unsupported(&e) => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    /// What `call` writes: asked for its size first, and again if it has
    /// grown in between.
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

    fn length(returned: isize) -> io::Result<usize> {
        usize::try_from(returned).map_err(|_| io::Error::last_os_error())
    }

    fn set(file: &File, name: &CStr, value: &[u8]) -> io::Result<()> {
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
    use super::{AttributeNotKept, List};
    use std::ffi::{CStr, c_char, c_int, c_void};
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::ptr::NonNull;

    /// From `<sys/acl.h>`.
    const ACL_TYPE_EXTENDED: c_int = 0x100;

    // SAFETY: these are `<sys/acl.h>`'s declarations, in the system library
    // every program on macOS is linked to.
    unsafe extern "C" {
        fn acl_init(count: c_int) -> *mut c_void;
        fn acl_free(object: *mut c_void) -> c_int;
        fn acl_get_fd_np(fd: c_int, kind: c_int) -> *mut c_void;
        fn acl_set_fd_np(fd: c_int, acl: *mut c_void, kind: c_int) -> c_int;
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
            let Some(acl) = get(file)? else {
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
            match get(from)? {
                Some(acl) => set(to, &acl),
                None => self.remove(to),
            }
        }

        fn remove(&self, file: &File) -> io::Result<()> {
            // SAFETY: it takes a number and allocates a list with no entry.
            set(file, &Allocated::new(unsafe { acl_init(1) })?)
        }
    }

    fn get(file: &File) -> io::Result<Option<Allocated>> {
        // SAFETY: the descriptor is open while `file` is borrowed.
        match Allocated::new(unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) }) {
            Ok(acl) => Ok(Some(acl)),
            // No list, or a disk that keeps none.
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTSUP)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn set(file: &File, acl: &Allocated) -> io::Result<()> {
        // SAFETY: as in `get`, and `acl` is a list.
        let done = unsafe { acl_set_fd_np(file.as_raw_fd(), acl.0.as_ptr(), ACL_TYPE_EXTENDED) };
        if done == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// None of the others decides who may use a file.
    pub(super) fn copy_attributes(_: &File, _: &File) -> Vec<AttributeNotKept> {
        Vec::new()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod system {
    use super::{AttributeNotKept, List};
    use std::fs::File;
    use std::io;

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

    pub(super) fn copy_attributes(_: &File, _: &File) -> Vec<AttributeNotKept> {
        Vec::new()
    }
}

#[cfg(all(test, unix))]
mod tests;
