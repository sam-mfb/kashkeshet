//! Whether the upgraded copy can take the database's place by a rename, as
//! the database is now, before anything is made: the file has one name, is
//! not a mount point, and is this process's user's.
//!
//! A rename gives one name a new file. Another name for the old file (a
//! hard link) would keep the old database, and a file mounted on its own
//! cannot be renamed over. The copy is given the original's owner, which
//! only that owner or the administrator can do.

use super::StepError;
use std::fs::Metadata;
use std::path::Path;

/// The facts the decision is made from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Facts {
    /// How many names the file has.
    links: u64,
    /// Whether it is a mount point, or `None` where the system cannot say.
    mount_root: Option<bool>,
    /// The devices of the file and of its folder.
    device: u64,
    folder_device: u64,
    /// The file's owner and this process's effective user.
    owner: u32,
    user: u32,
}

/// Refuses the database at `db`, with `found` its metadata and `folder`'s
/// its folder's, if a rename could not put the upgraded copy in its place.
pub(super) fn check(db: &Path, found: &Metadata, folder: &Metadata) -> Result<(), StepError> {
    decide(db, facts(db, found, folder))
}

fn decide(db: &Path, facts: Facts) -> Result<(), StepError> {
    let path = db.to_path_buf();
    if facts.links > 1 {
        return Err(StepError::Linked {
            path,
            links: facts.links,
        });
    }
    if facts.mount_root == Some(true) || facts.device != facts.folder_device {
        return Err(StepError::Mounted(path));
    }
    // The administrator may give a file any owner.
    if facts.owner != facts.user && facts.user != 0 {
        return Err(StepError::OtherOwner {
            path,
            owner: facts.owner,
            user: facts.user,
        });
    }
    Ok(())
}

#[cfg(unix)]
fn facts(db: &Path, found: &Metadata, folder: &Metadata) -> Facts {
    use std::os::unix::fs::MetadataExt;
    Facts {
        links: found.nlink(),
        mount_root: mount_root(db),
        device: found.dev(),
        folder_device: folder.dev(),
        owner: found.uid(),
        // SAFETY: it only reads this process's effective user ID.
        user: unsafe { libc::geteuid() },
    }
}

#[cfg(not(unix))]
fn facts(_: &Path, _: &Metadata, _: &Metadata) -> Facts {
    Facts {
        links: 1,
        mount_root: None,
        device: 0,
        folder_device: 0,
        owner: 0,
        user: 0,
    }
}

/// Whether Linux says `db` is the root of a mount, as a file bind-mounted
/// on its own is; a mount of a file from the same disk keeps the folder's
/// device, so the devices alone do not show it. `None` when the kernel
/// cannot say.
#[cfg(all(target_os = "linux", any(target_env = "gnu", target_env = "musl")))]
fn mount_root(db: &Path) -> Option<bool> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(db.as_os_str().as_bytes()).ok()?;
    // SAFETY: `statx` is plain data for which all zeroes is a valid value.
    let mut stat: libc::statx = unsafe { std::mem::zeroed() };
    // SAFETY: `path` is a valid C string and `stat` a valid buffer, both
    // for the length of the call.
    let done = unsafe {
        libc::statx(
            libc::AT_FDCWD,
            path.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
            libc::STATX_BASIC_STATS,
            &mut stat,
        )
    };
    let flag = libc::STATX_ATTR_MOUNT_ROOT as u64;
    (done == 0 && stat.stx_attributes_mask & flag != 0).then_some(stat.stx_attributes & flag != 0)
}

#[cfg(not(all(target_os = "linux", any(target_env = "gnu", target_env = "musl"))))]
fn mount_root(_: &Path) -> Option<bool> {
    None
}

#[cfg(test)]
mod tests {
    use super::{Facts, StepError, decide};
    use std::path::Path;

    const PLAIN: Facts = Facts {
        links: 1,
        mount_root: Some(false),
        device: 7,
        folder_device: 7,
        owner: 501,
        user: 501,
    };

    fn refused(facts: Facts) -> Option<StepError> {
        decide(Path::new("/d/kkt.db"), facts).err()
    }

    #[test]
    fn a_plain_file_of_this_users_can_be_replaced() {
        assert!(refused(PLAIN).is_none());
        assert!(
            refused(Facts {
                mount_root: None,
                ..PLAIN
            })
            .is_none()
        );
        // The administrator can give the copy any owner.
        assert!(refused(Facts { user: 0, ..PLAIN }).is_none());
    }

    #[test]
    fn a_file_with_another_name_is_refused() {
        let err = refused(Facts { links: 2, ..PLAIN }).expect("refused");
        assert!(matches!(err, StepError::Linked { links: 2, .. }), "{err}");
        let said = err.to_string();
        assert!(
            said.contains("/d/kkt.db has 2 names (hard links)"),
            "{said}"
        );
        assert!(said.contains("-samefile /d/kkt.db"), "{said}");
    }

    #[test]
    fn a_mount_point_is_refused_whether_or_not_its_device_differs() {
        for facts in [
            Facts {
                mount_root: Some(true),
                ..PLAIN
            },
            Facts {
                mount_root: None,
                device: 8,
                ..PLAIN
            },
            Facts { device: 8, ..PLAIN },
        ] {
            let err = refused(facts).expect("refused");
            assert!(matches!(err, StepError::Mounted(_)), "{facts:?}: {err}");
            assert!(err.to_string().contains("mounted on its own"), "{err}");
        }
    }

    #[test]
    fn another_users_file_is_refused() {
        let err = refused(Facts { owner: 0, ..PLAIN }).expect("refused");
        assert!(
            matches!(
                err,
                StepError::OtherOwner {
                    owner: 0,
                    user: 501,
                    ..
                }
            ),
            "{err}"
        );
        assert!(
            err.to_string()
                .contains("/d/kkt.db belongs to user 0, and kkt runs as user 501"),
            "{err}"
        );
    }
}
