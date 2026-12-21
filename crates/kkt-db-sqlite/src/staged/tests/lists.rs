//! Files' access lists (ACLs), set and read by path and by other means than
//! the code under test.

use std::io;
use std::path::Path;

/// Says that a test is skipped, since its disk keeps no `what`. CI sets
/// `KKT_TEST_ACL_REQUIRED`: there, a skipped test fails.
pub fn skip(what: &str, why: &io::Error) {
    assert!(
        std::env::var_os("KKT_TEST_ACL_REQUIRED").is_none(),
        "KKT_TEST_ACL_REQUIRED is set, and this disk keeps no {what}: {why}"
    );
    eprintln!("SKIPPED: this disk keeps no {what}: {why}");
}

#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(target_os = "linux")]
mod linux {
    use super::{Path, io};
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;

    /// A user nobody here is.
    const READER: u32 = 54_321;

    /// The owner does anything, one named user reads, and the owning group
    /// does nothing, in the form the system stores: a version, then
    /// a tag, permissions and an ID for each entry.
    fn list() -> Vec<u8> {
        const NO_ID: u32 = u32::MAX;
        let entries: [(u16, u16, u32); 5] = [
            (0x01, 7, NO_ID),
            (0x02, 4, READER),
            (0x04, 0, NO_ID),
            (0x10, 4, NO_ID),
            (0x20, 0, NO_ID),
        ];
        let mut list = 2_u32.to_le_bytes().to_vec();
        for (tag, may, id) in entries {
            list.extend(tag.to_le_bytes());
            list.extend(may.to_le_bytes());
            list.extend(id.to_le_bytes());
        }
        list
    }

    pub fn give(file: &Path) -> io::Result<()> {
        set_attribute(file, c"system.posix_acl_access", &list())
    }

    pub fn give_new_files_in(folder: &Path) -> io::Result<()> {
        set_attribute(folder, c"system.posix_acl_default", &list())
    }

    pub fn of(path: &Path) -> Option<Vec<u8>> {
        attribute(path, c"system.posix_acl_access")
    }

    /// An attribute that decides nothing about access.
    pub const LABEL: &CStr = c"user.label";

    fn c_path(path: &Path) -> CString {
        CString::new(path.as_os_str().as_bytes()).expect("a path")
    }

    pub fn set_attribute(path: &Path, name: &CStr, value: &[u8]) -> io::Result<()> {
        let path = c_path(path);
        // SAFETY: both texts end in a zero byte, and `value` is only read,
        // for its own length.
        let done = unsafe {
            libc::setxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        };
        if done == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    pub fn attribute(path: &Path, name: &CStr) -> Option<Vec<u8>> {
        let path = c_path(path);
        let mut value = vec![0_u8; 4_096];
        // SAFETY: both texts end in a zero byte, and at most the buffer's
        // length is written to it.
        let length = unsafe {
            libc::getxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        };
        value.truncate(usize::try_from(length).ok()?);
        Some(value)
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{Path, io};
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;
    use std::process::Command;

    fn chmod(entry: &str, path: &Path) -> io::Result<()> {
        change_list("+a", entry, path)
    }

    fn change_list(how: &str, entry: &str, path: &Path) -> io::Result<()> {
        let out = Command::new("/bin/chmod")
            .args([how, entry])
            .arg(path)
            .output()?;
        if out.status.success() {
            return Ok(());
        }
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        let kind = if said.contains("not supported") {
            io::ErrorKind::Unsupported
        } else {
            io::ErrorKind::Other
        };
        Err(io::Error::new(kind, said))
    }

    pub fn give(file: &Path) -> io::Result<()> {
        chmod("everyone allow read", file)
    }

    /// An entry on a file or folder, until this is dropped.
    pub struct Denied(&'static str, PathBuf);

    /// Gives `path` the entry, such as `everyone deny delete`.
    pub fn deny(entry: &'static str, path: &Path) -> io::Result<Denied> {
        chmod(entry, path)?;
        Ok(Denied(entry, path.to_path_buf()))
    }

    pub fn deny_delete(file: &Path) -> io::Result<Denied> {
        deny("everyone deny delete", file)
    }

    impl Drop for Denied {
        fn drop(&mut self) {
            // So that the test's folder can be removed; the file may be
            // gone already, which is fine.
            if let Err(e) = change_list("-a", self.0, &self.1)
                && self.1.exists()
            {
                eprintln!("could not take the entry off {}: {e}", self.1.display());
            }
        }
    }

    fn c_path(path: &Path) -> CString {
        CString::new(path.as_os_str().as_bytes()).expect("a path")
    }

    fn chflags(path: &Path, flags: libc::c_uint) -> io::Result<()> {
        // SAFETY: the path ends in a zero byte.
        if unsafe { libc::chflags(c_path(path).as_ptr(), flags) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// The file is marked immutable, until this is dropped.
    pub struct Fixed(PathBuf);

    pub fn fix(path: &Path) -> io::Result<Fixed> {
        chflags(path, libc::UF_IMMUTABLE)?;
        Ok(Fixed(path.to_path_buf()))
    }

    impl Drop for Fixed {
        fn drop(&mut self) {
            if let Err(e) = chflags(&self.0, 0) {
                eprintln!("could not clear the flag of {}: {e}", self.0.display());
            }
        }
    }

    /// An attribute that decides nothing about access.
    pub const LABEL: &CStr = c"com.example.label";

    pub fn set_attribute(path: &Path, name: &CStr, value: &[u8]) -> io::Result<()> {
        // SAFETY: both texts end in a zero byte, and `value` is only read,
        // for its own length.
        let done = unsafe {
            libc::setxattr(
                c_path(path).as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                0,
            )
        };
        if done == 0 {
            Ok(())
        } else {
            let e = io::Error::last_os_error();
            Err(match e.raw_os_error() {
                Some(libc::ENOTSUP) => io::Error::new(io::ErrorKind::Unsupported, e),
                _ => e,
            })
        }
    }

    pub fn attribute(path: &Path, name: &CStr) -> Option<Vec<u8>> {
        let mut value = vec![0_u8; 4_096];
        // SAFETY: both texts end in a zero byte, and at most the buffer's
        // length is written to it.
        let length = unsafe {
            libc::getxattr(
                c_path(path).as_ptr(),
                name.as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
                0,
                0,
            )
        };
        value.truncate(usize::try_from(length).ok()?);
        Some(value)
    }

    pub fn give_new_files_in(folder: &Path) -> io::Result<()> {
        chmod("everyone allow read,file_inherit,directory_inherit", folder)
    }

    /// The entries `ls` shows under the file's own line.
    pub fn of(path: &Path) -> Option<String> {
        let out = Command::new("/bin/ls")
            .arg("-lde")
            .arg(path)
            .output()
            .expect("run ls");
        assert!(out.status.success(), "{out:?}");
        let said = String::from_utf8(out.stdout).expect("text");
        let entries: Vec<_> = said.lines().skip(1).collect();
        (!entries.is_empty()).then(|| entries.join("\n"))
    }
}
