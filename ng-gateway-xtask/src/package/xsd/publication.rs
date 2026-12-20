//! Keep the previous four files reachable until the new manifest has been verified.
use super::{validate, Target, FILES};
use crate::{
    build_artifacts::is_sha256,
    package::{regular, write_file},
    verify::{abi::digest, evidence::decode},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use rustix::fs::{renameat_with, RenameFlags};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions, Permissions},
    io::{ErrorKind as StdErrorKind, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};
use tempfile::Builder;

const PENDING: &str = ".xsd-validator-pending";
const INTENT: &str = "intent.json";

/// The backup and the publication order are fixed. No filename comes from a receipt.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    before: [Option<String>; 4],
    after: [String; 4],
}

fn identity(path: &Path) -> AnyhowResult<Option<String>> {
    match path.symlink_metadata() {
        Ok(meta) => {
            ensure!(
                meta.is_file(),
                "Invalid XSD destination: {}",
                path.display()
            );
            Ok(Some(digest(path)?))
        }
        Err(e) if e.kind() == StdErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// A missing or unowned backup never authorizes deleting a path outside this generation.
fn rollback(output: &Path, journal: &Path, intent: &Intent) -> AnyhowResult<()> {
    for (i, name) in FILES.iter().enumerate().rev() {
        let current = output.join(name);
        let now = identity(&current)?;
        if now == intent.before[i] {
            continue;
        }
        ensure!(
            now.as_ref() == Some(&intent.after[i]),
            "Foreign change while restoring {name}"
        );
        if let Some(old) = &intent.before[i] {
            let backup = journal.join(name);
            ensure!(
                identity(&backup)?.as_ref() == Some(old),
                "Invalid recovery bytes for {name}"
            );
            fs::rename(&backup, &current)?;
        } else {
            fs::remove_file(&current)?;
        }
        ensure!(
            identity(&current)? == intent.before[i],
            "XSD restoration mismatch for {name}"
        );
    }
    File::open(output)?.sync_all()?;
    Ok(())
}

/// Remove only the fixed files belonging to the verified transaction.
fn disarm(output: &Path, journal: &Path, intent: &Intent) -> AnyhowResult<()> {
    for (i, name) in FILES.iter().enumerate() {
        let backup = journal.join(name);
        if let Some(actual) = identity(&backup)? {
            ensure!(
                Some(&actual) == intent.before[i].as_ref(),
                "XSD backup changed for {name}"
            );
            fs::remove_file(backup)?;
        }
    }
    fs::remove_file(journal.join(INTENT))?;
    fs::remove_dir(journal)?;
    File::open(output)?.sync_all()?;
    Ok(())
}

/// Until the marker has gone a reader must not consume the directory. Restoring
/// a previous file is idempotent even if recovery itself was interrupted.
fn recover(output: &Path) -> AnyhowResult<()> {
    let journal = output.join(PENDING);
    let meta = match journal.symlink_metadata() {
        Ok(meta) => meta,
        Err(e) if e.kind() == StdErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        meta.is_dir() && meta.mode() & 0o077 == 0 && meta.uid() == output.metadata()?.uid(),
        "Untrusted XSD recovery directory"
    );
    let mut found = false;
    for entry in fs::read_dir(&journal)? {
        let entry = entry?;
        let name = entry.file_name();
        ensure!(
            entry.file_type()?.is_file()
                && (name == INTENT || FILES.iter().any(|file| name == *file)),
            "Unexpected XSD recovery member"
        );
        found = true;
    }
    if !found {
        fs::remove_dir(&journal)?;
        File::open(output)?.sync_all()?;
        return Ok(());
    }
    let stream = regular(&journal.join(INTENT))?;
    ensure!(
        stream.metadata()?.len() <= 4096,
        "Oversized XSD recovery intent"
    );
    let intent: Intent = decode(stream.take(4097))?;
    ensure!(
        intent
            .after
            .iter()
            .chain(intent.before.iter().flatten())
            .all(|s| is_sha256(s)),
        "Invalid XSD recovery identity"
    );
    let mut committed = true;
    for (i, name) in FILES.iter().enumerate() {
        let current = identity(&output.join(name))?;
        committed &= current.as_ref() == Some(&intent.after[i]);
    }
    if !committed {
        rollback(output, &journal, &intent)?;
    }
    disarm(output, &journal, &intent)
}

/// Arm a complete private journal in one exclusive rename before the first replacement.
fn begin(output: &Path, owner: &File, prepared: &Path) -> AnyhowResult<Intent> {
    let backup = Builder::new()
        .prefix(".validator-previous-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(output)?;
    let mut intent = Intent {
        before: Default::default(),
        after: Default::default(),
    };
    for (i, name) in FILES.iter().enumerate() {
        let current = output.join(name);
        intent.after[i] = identity(&prepared.join(name))?.context("Incomplete XSD payload")?;
        intent.before[i] = identity(&current)?;
        if intent.before[i].is_some() {
            fs::hard_link(current, backup.path().join(name))?;
            ensure!(
                identity(&backup.path().join(name))? == intent.before[i],
                "XSD backup mismatch"
            );
        }
    }
    write_file(
        &backup.path().join(INTENT),
        serde_json::to_vec(&intent)?.as_slice(),
        0o600,
    )?;
    File::open(backup.path())?.sync_all()?;
    let source = backup.path().file_name().context("No backup name")?;
    renameat_with(owner, source, owner, PENDING, RenameFlags::NOREPLACE)?;
    drop(backup.keep());
    owner.sync_all()?;
    Ok(intent)
}

/// Serialize installation and reject concurrent writers. Place the manifest
/// last and read back the entire generation while retaining the directory lock.
pub(super) fn install(prepared: &Path, output: &Path, target: Target) -> AnyhowResult<()> {
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(output)?;
    directory
        .try_lock()
        .context("Another XSD publisher owns the output")?;
    recover(output)?;
    let intent = begin(output, &directory, prepared)?;
    let journal = output.join(PENDING);
    let result = (|| -> AnyhowResult<()> {
        for (i, name) in FILES.iter().enumerate() {
            let current = output.join(name);
            let next = prepared.join(name);
            ensure!(
                identity(&current)? == intent.before[i]
                    && identity(&next)?.as_ref() == Some(&intent.after[i]),
                "XSD generation changed before publication of {name}"
            );
            if intent.before[i].is_some() {
                fs::rename(next, current)?;
            } else {
                renameat_with(
                    File::open(prepared)?,
                    *name,
                    &directory,
                    *name,
                    RenameFlags::NOREPLACE,
                )?;
            }
            directory.sync_all()?;
        }
        validate(output, target)?;
        Ok(())
    })();
    if let Err(error) = result {
        if let Err(recovery) =
            rollback(output, &journal, &intent).and_then(|()| disarm(output, &journal, &intent))
        {
            return Err(error).context(format!("XSD rollback also failed: {recovery:#}"));
        }
        return Err(error);
    }
    disarm(output, &journal, &intent)
}

#[cfg(test)]
mod tests {
    use super::{begin, recover, FILES, PENDING};
    use anyhow::Result as AnyhowResult;
    use std::fs::{self, File};

    /// Recover every possible interruption boundary, including an initially absent file.
    #[test]
    fn interrupted_installations_never_mix_generations() -> AnyhowResult<()> {
        for moved in 0..=FILES.len() {
            let root = tempfile::tempdir()?;
            let output = root.path().join("live");
            let staged = root.path().join("staged");
            fs::create_dir(&output)?;
            fs::create_dir(&staged)?;
            fs::write(output.join("unrelated"), b"keep")?;
            for (i, name) in FILES.iter().enumerate() {
                if i != 1 {
                    fs::write(output.join(name), format!("old-{name}"))?;
                }
                fs::write(staged.join(name), format!("new-{name}"))?;
            }
            let owner = File::open(&output)?;
            owner.try_lock()?;
            begin(&output, &owner, &staged)?;
            for name in FILES.iter().take(moved) {
                fs::rename(staged.join(name), output.join(name))?;
            }
            recover(&output)?;
            recover(&output)?;
            assert!(!output.join(PENDING).exists());
            for (i, name) in FILES.iter().enumerate() {
                let current = output.join(name);
                if moved == FILES.len() {
                    assert_eq!(fs::read_to_string(current)?, format!("new-{name}"));
                } else if i == 1 {
                    assert!(!current.exists());
                } else {
                    assert_eq!(fs::read_to_string(current)?, format!("old-{name}"));
                }
            }
            assert_eq!(fs::read(output.join("unrelated"))?, b"keep");
        }
        Ok(())
    }
}
