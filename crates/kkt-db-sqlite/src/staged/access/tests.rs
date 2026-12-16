//! The rules for a copy's access, over access lists that fail on cue. The
//! system's own lists are tested with the whole upgrade (`staged::tests`).

use super::{AccessError, List, Lists, keep_with};
use std::cell::Cell;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{MetadataExt, PermissionsExt};

/// What the disk does with the list of the copy.
#[derive(Clone, Copy, PartialEq)]
enum Disk {
    Keeps,
    RefusesToSet,
    /// Says it did, and did not.
    Forgets,
    Unreadable,
}

/// One list, on the original; the copy gets it from `copy`.
struct OnCue {
    original: File,
    disk: Disk,
    copied: Cell<bool>,
}

impl Lists for OnCue {
    fn read(&self, file: &File) -> io::Result<Option<List>> {
        if self.disk == Disk::Unreadable {
            return Err(ErrorKind::PermissionDenied.into());
        }
        let is_original = file.metadata()?.ino() == self.original.metadata()?.ino();
        Ok((is_original || self.copied.get()).then(|| b"a reader".to_vec()))
    }

    fn copy(&self, _: &File, _: &File) -> io::Result<()> {
        if self.disk == Disk::RefusesToSet {
            return Err(ErrorKind::PermissionDenied.into());
        }
        self.copied.set(self.disk == Disk::Keeps);
        Ok(())
    }

    fn remove(&self, _: &File) -> io::Result<()> {
        self.copied.set(false);
        Ok(())
    }
}

/// Copies the access of one file to another on `disk`, and gives the mode
/// the copy then has.
fn kept_on(disk: Disk, name: &str) -> Result<u32, AccessError> {
    let dir = kkt_scratch::Dir::new(name);
    let file = |name: &str, mode| {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(name))
            .expect("a file");
        file.set_permissions(std::fs::Permissions::from_mode(mode))
            .expect("set mode");
        file
    };
    let (from, to) = (file("original", 0o640), file("copy", 0o600));
    let lists = OnCue {
        original: from.try_clone().expect("the same file"),
        disk,
        copied: Cell::new(false),
    };
    keep_with(&lists, &from, &to)
        .map(|_| to.metadata().expect("the copy").permissions().mode() & 0o777)
}

#[test]
fn a_list_the_disk_keeps_is_copied_with_the_mode() {
    assert_eq!(kept_on(Disk::Keeps, "access-keeps").expect("kept"), 0o640);
}

#[test]
fn a_list_that_cannot_be_read_set_or_found_again_is_refused() {
    let refused = |disk, name| kept_on(disk, name).expect_err("refused");
    assert!(matches!(
        refused(Disk::Unreadable, "access-unreadable"),
        AccessError::ReadList(_)
    ));
    assert!(matches!(
        refused(Disk::RefusesToSet, "access-refuses"),
        AccessError::SetList(_)
    ));
    assert!(matches!(
        refused(Disk::Forgets, "access-forgets"),
        AccessError::Differs
    ));
}

/// An attribute that decides nothing about access stops nothing.
#[cfg(target_os = "linux")]
#[test]
fn other_attributes_are_copied_and_one_that_cannot_be_is_returned() {
    use super::super::tests::lists::{attribute, set_attribute};
    use super::{AttributeNotKept, keep};
    let dir = kkt_scratch::Dir::new("access-attributes");
    let [from, to] = ["original", "copy"].map(|name| dir.join(name));
    let open = |path| {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        options.open(path).expect("a file")
    };
    let (original, copy) = (open(&from), open(&to));
    match set_attribute(&from, c"user.label", b"blue") {
        Err(e) if e.kind() == ErrorKind::Unsupported => {
            eprintln!("SKIPPED: this disk keeps no extended attributes: {e}");
            return;
        }
        set => set.expect("a label"),
    }

    assert!(keep(&original, &copy).expect("kept").is_empty());
    assert_eq!(attribute(&to, c"user.label").as_deref(), Some(&b"blue"[..]));

    // Its owner may not write to it, so nor to its attributes.
    set_attribute(&from, c"user.label", b"green").expect("a label");
    copy.set_permissions(std::fs::Permissions::from_mode(0o400))
        .expect("set mode");
    let not_kept = keep(&original, &copy).expect("kept");
    // Root may write to any file.
    if attribute(&to, c"user.label").as_deref() != Some(b"green") {
        assert!(
            matches!(&not_kept[..], [AttributeNotKept::One { name, .. }] if name == "user.label"),
            "{not_kept:?}"
        );
    }
    assert_eq!(
        copy.metadata().expect("the copy").mode(),
        original.metadata().expect("the original").mode()
    );
}
