//! The packager runs on the build host. Its archive cannot be selected by the package target.
use super::{Distribution, Target};
use anyhow::Result as AnyhowResult;
use flate2::{write::GzEncoder, Compression};
use std::{fs, os::unix::fs::symlink};
use tar::{Builder, EntryType, Header};

#[test]
fn cross_packaging_uses_distinct_linux_host_assets_and_refuses_an_unverified_copy(
) -> AnyhowResult<()> {
    let arm = Distribution::try_from(Target::LinuxArm)?;
    let intel = Distribution::try_from(Target::LinuxIntel)?;
    assert!(arm.url.ends_with("_Linux_arm64.tar.gz"));
    assert!(intel.url.ends_with("_Linux_x86_64.tar.gz"));
    assert_ne!(arm.sha256, intel.sha256);
    for host in [Target::MacArm, Target::MacIntel] {
        assert!(Distribution::try_from(host).is_err());
    }
    let temp = tempfile::tempdir()?;
    for distribution in [arm, intel] {
        let path = temp.path().join(distribution.host.triple());
        fs::write(&path, b"untrusted copy")?;
        let failed = distribution.archive(&path).unwrap_err();
        assert!(failed.to_string().contains(distribution.host.triple()));
        let link = path.with_extension("redirected");
        symlink(&path, &link)?;
        assert!(distribution.archive(&link).is_err());
    }
    Ok(())
}

#[test]
fn missing_linked_duplicated_and_non_program_members_never_install() -> AnyhowResult<()> {
    let temp = tempfile::tempdir()?;
    let release = Distribution::try_from(Target::LinuxArm)?;
    let file = EntryType::Regular;
    for (entries, diagnostic) in [
        (vec![], "No nFPM executable"),
        (vec![EntryType::Symlink], "redirected"),
        (vec![file, file], "Duplicate"),
        (vec![file], "Truncated"),
    ] {
        let mut archive = Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for kind in entries {
            let mut header = Header::new_gnu();
            let bytes = if kind == file { b"ELF".as_slice() } else { b"" };
            header.set_entry_type(kind);
            if kind == EntryType::Symlink {
                header.set_link_name("another-tool")?;
            }
            header.set_size(bytes.len() as u64);
            archive.append_data(&mut header, "nfpm", bytes)?;
        }
        let bytes = archive.into_inner()?.finish()?;
        let failure = release.stage(&bytes, temp.path()).unwrap_err();
        assert!(format!("{failure:#}").contains(diagnostic), "{failure:#}");
        assert!(fs::read_dir(temp.path())?.next().is_none());
    }
    Ok(())
}
