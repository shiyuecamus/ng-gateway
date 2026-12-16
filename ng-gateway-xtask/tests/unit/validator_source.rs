//! Negative archive cases independent of the pin and of the CMake build.
use super::{extract, snapshot, RELEASE, SOURCE_SHA256};
use anyhow::Result as AnyhowResult;
use std::{
    fs::{self, File, OpenOptions},
    io::Cursor,
    os::unix::fs::symlink,
};
use tar::{Builder, EntryType, Header};

/// Construct headers directly so the producer's own sanitization cannot mask a bad path.
fn fixture(entries: &[(&str, EntryType, u64)]) -> AnyhowResult<Vec<u8>> {
    let mut builder = Builder::new(Vec::new());
    for &(name, kind, size) in entries {
        let mut header = Header::new_gnu();
        header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        header.set_size(size);
        header.set_mode(0o644);
        header.set_entry_type(kind);
        header.set_cksum();
        builder.append(&header, &[1; 8][..size as usize])?;
    }
    Ok(builder.into_inner()?)
}

/// A forbidden header must never cause an output outside the private staging root.
#[test]
fn invalid_members_never_create_files_beyond_the_source_tree() -> AnyhowResult<()> {
    let file = EntryType::Regular;
    let good = "libxml2-2.15.4/Copyright";
    for rows in [
        vec![("/other", file, 1)],
        vec![("libxml2-2.15.4/../escape", file, 1)],
        vec![("libxml2-2.15.4/./alias", file, 1)],
        vec![("libxml2-2.15.4//alias", file, 1)],
        vec![("other/file", file, 1)],
        vec![(good, file, 1), (good, file, 1)],
        vec![(good, EntryType::Symlink, 0)],
        vec![(good, EntryType::Link, 0)],
        vec![(good, EntryType::Fifo, 0)],
        vec![(good, EntryType::GNUSparse, 0)],
        vec![(good, EntryType::Directory, 1)],
    ] {
        let root = tempfile::tempdir()?;
        let destination = root.path().join("stage");
        fs::create_dir(&destination)?;
        assert!(
            extract(Cursor::new(fixture(&rows)?), &destination).is_err(),
            "{rows:?}"
        );
        assert!(!root.path().join("escape").exists());
    }
    let root = tempfile::tempdir()?;
    let valid = fixture(&[
        ("libxml2-2.15.4/", EntryType::Directory, 0),
        (good, file, 4),
    ])?;
    extract(Cursor::new(&valid), root.path())?;
    assert_eq!(fs::read(root.path().join(good))?, [1; 4]);
    let short = tempfile::tempdir()?;
    assert!(extract(Cursor::new(&valid[..1026]), short.path()).is_err());
    Ok(())
}

/// A missing explicit input, poisoned cache or linked file must stop before network access.
#[test]
fn a_requested_archive_must_be_regular_bounded_and_match_the_pin() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    assert_eq!(RELEASE.archive(), "libxml2-2.15.4.tar.xz");
    let archive = root.join(RELEASE.archive());
    let output = root.join("selected");
    assert!(snapshot(&archive, &output).is_err());
    fs::write(&archive, b"wrong digest")?;
    let error = snapshot(&archive, &output).unwrap_err();
    assert!(format!("{error:#}").contains("digest"), "{error:#}");
    assert!(!output.exists());
    let link = root.join("redirect");
    symlink(&archive, &link)?;
    assert!(snapshot(&link, &output).is_err());
    File::open(&archive)?.metadata()?;
    OpenOptions::new()
        .write(true)
        .open(&archive)?
        .set_len(8 * 1024 * 1024 + 1)?;
    let error = snapshot(&archive, &output).unwrap_err();
    assert!(format!("{error:#}").contains("size"), "{error:#}");
    assert!(!output.exists());
    assert_eq!(
        SOURCE_SHA256,
        "98087fd181d9070724f3fbc65c7377db03038eb92bd882374daff44940138821"
    );
    Ok(())
}
