//! Only the current identity runtime's empty, unlocked coordination file may be retired.
use super::retire_identity;
use anyhow::Result as AnyhowResult;
use rustix::process::geteuid;
use std::{
    fs::{self, File},
    os::unix::fs::symlink,
};

#[test]
fn material_teardown_rejects_live_markers_foreign_entries_and_links() -> AnyhowResult<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let runtime = base.join("fixture-runtime");
    fs::create_dir(&runtime)?;
    let cache = runtime.join(format!("ng-gateway-native-images-{}", geteuid().as_raw()));
    fs::create_dir(&cache)?;
    let path = cache.join("coordination.lock");
    let live = File::create_new(&path)?;
    live.try_lock()?;
    assert!(retire_identity(&runtime).is_err());
    drop(live);
    let other = cache.join("unrelated");
    fs::write(&other, b"other")?;
    assert!(retire_identity(&runtime).is_err());
    assert_eq!(fs::read(&other)?, b"other");
    fs::remove_file(other)?;
    fs::write(&path, b"not empty")?;
    assert!(retire_identity(&runtime).is_err());
    fs::remove_file(&path)?;
    let foreign = base.join("owner");
    fs::write(&foreign, b"")?;
    symlink(&foreign, &path)?;
    assert!(retire_identity(&runtime).is_err());
    assert!(foreign.is_file());
    fs::remove_file(&path)?;
    fs::write(&path, b"")?;
    retire_identity(&runtime)?;
    assert!(runtime.read_dir()?.next().is_none());
    temp.close()?;
    Ok(())
}
