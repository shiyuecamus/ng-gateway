//! Exercise pre-publication failures using only private synthetic files.
use super::{directory, Material, Publication};
use std::{
    fs::{self, Permissions},
    io::Write,
    os::unix::fs::{symlink, PermissionsExt},
};

#[test]
fn before_commit_no_name_is_visible_and_a_replaced_input_cannot_revalidate() {
    let temp = tempfile::tempdir().expect("private root");
    let path = temp.path().canonicalize().expect("canonical root");
    fs::set_permissions(&path, Permissions::from_mode(0o700)).expect("private directory");
    let destination = path.join("result.json");
    {
        let mut draft = Publication::begin(&destination).expect("anonymous draft");
        draft.draft.write_all(b"partial").expect("partial write");
        assert!(!destination.exists());
        assert!(path.read_dir().expect("owned directory").next().is_none());
    }
    assert!(path.read_dir().expect("owned directory").next().is_none());
    let first = path.join("source");
    fs::write(&first, b"first").expect("owned input");
    fs::set_permissions(&first, Permissions::from_mode(0o600)).expect("private input");
    let dir = directory(&path, true).expect("private descriptor");
    let file = Material::open(&dir, "source", true).expect("read");
    fs::rename(&first, path.join("obsolete")).expect("rotation");
    fs::write(&first, b"first").expect("same bytes");
    fs::set_permissions(&first, Permissions::from_mode(0o600)).expect("private input");
    let current = Material::open(&dir, "source", true).expect("second read");
    assert!(file.still_current(&current).is_err());
    fs::write(&first, b"other").expect("same length edit");
    assert!(current
        .still_current(&Material::open(&dir, "source", true).expect("third read"))
        .is_err());
    fs::write(&first, vec![b'a'; 65536]).expect("exact bound");
    assert!(Material::open(&dir, "source", true).is_ok());
    fs::write(&first, vec![b'a'; 65537]).expect("over bound");
    assert!(Material::open(&dir, "source", true).is_err());
    let link = path.join("link");
    symlink(&path, &link).expect("symlink");
    assert!(Publication::begin(&link.join("output")).is_err());
}
