//! One admitted native callback owns publication, exact rollback and durable uncertainty.

use super::PreparedApConfig;
use ng_gateway_error::{
    network::{ApChangeEvidence, ApFileFault, ApFileStage},
    NGError, NGResult,
};
use ng_gateway_models::web::input::RequestInput;
use std::{
    fs::{self, File, OpenOptions},
    future::Future,
    io::{self, Seek, SeekFrom, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};
use tracing::error;

/// A specific native inode, passed by value rather than reconstructed from a pathname.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileId {
    /// Filesystem identity remains part of the ownership witness.
    device: u64,
    /// Only the original or actually created inode authorizes destructive recovery.
    inode: u64,
}

impl FileId {
    /// Native metadata is borrowed; no diagnostic or variable field is allocated.
    fn of(value: &fs::Metadata) -> Self {
        Self {
            device: value.dev(),
            inode: value.ino(),
        }
    }
}

/// Every independent restoration failure remains available after all safe recovery is attempted.
#[derive(Debug, Default)]
pub(in crate::network) struct RestoreReport {
    /// Targets are restored independently in reverse publication order.
    pub(in crate::network) files: [Option<ApFileFault>; 3],
    /// Journal or directory retirement has an independent failure outcome.
    pub(in crate::network) metadata: Option<ApFileFault>,
}

impl RestoreReport {
    /// Service recovery may run only after every file and the durable intent were confirmed.
    pub(in crate::network) fn complete(&self) -> bool {
        self.files.iter().all(Option::is_none) && self.metadata.is_none()
    }
}

/// Published files remain reversible until the caller chooses a durable commit decision.
pub(in crate::network) struct Applied<'a> {
    /// The real prepared owner keeps every output/path/error allocation alive through recovery.
    prepared: &'a PreparedApConfig,
    /// Original input checks fence every new business effect; rollback uses preaccepted authority.
    context: &'a RequestInput<()>,
    /// Directory durability is part of both success and restoration.
    parent: File,
    /// Exclusive fixed intent fences another writer or a process restart from automatic replay.
    intent: File,
    /// Only this exact intent inode may be retired.
    intent_id: FileId,
    /// Original regular files or symlinks retain their actual inode, metadata and contents.
    original: [Option<FileId>; 3],
    /// Native staging inodes authorize publication and later exact cleanup.
    staged: [Option<FileId>; 3],
    /// A created path with unavailable metadata remains an explicit unconfirmed stage.
    created: u8,
    /// Selected files may be a subset for an environment or channel-only update.
    selected: u8,
    /// Originals actually moved to the unique preimage path.
    preserved: u8,
    /// Candidates actually published at their intended target.
    published: u8,
    /// The caller has chosen the complete new generation; cleanup must not undo that decision.
    committed: bool,
    /// An unretired intent is reported as pending rather than successful retirement.
    intent_alive: bool,
    /// Explicit error reporting is distinguished from an abandoned native owner.
    reported: bool,
}

impl<'a> Applied<'a> {
    /// Admit nothing late: all bodies, path copies and error evidence already belong to Prepared.
    pub(super) fn begin(
        prepared: &'a PreparedApConfig,
        context: &'a RequestInput<()>,
    ) -> NGResult<Self> {
        context
            .check()
            .map_err(crate::network::platform::input_failure)?;
        prepared
            .owner
            .check_output()
            .map_err(crate::network::platform::input_failure)?;
        if !context
            .origin()
            .allocation_budget()
            .is_same_domain(prepared.owner.allocation_budget())
        {
            return Err(crate::network::platform::input_failure(
                io::ErrorKind::InvalidInput.into(),
            ));
        }
        fs::create_dir_all(&prepared.directory.value)
            .map_err(|error| fault(3, ApFileStage::Prepare, error))?;
        let parent = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_DIRECTORY)
            .open(&prepared.directory.value)
            .map_err(|error| fault(3, ApFileStage::Prepare, error))?;
        let intent = match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(&prepared.intent.value)
        {
            Ok(value) => value,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                return Err(fault(3, ApFileStage::Pending, error))
            }
            Err(error) => return Err(fault(3, ApFileStage::Intent, error)),
        };
        let intent_id = FileId::of(
            &intent
                .metadata()
                .map_err(|error| fault(3, ApFileStage::Intent, error))?,
        );
        let selected = prepared
            .files
            .iter()
            .enumerate()
            .fold(0u8, |mask, (index, file)| {
                mask | if file.content.is_some() {
                    1 << index
                } else {
                    0
                }
            });
        let mut value = Self {
            prepared,
            context,
            parent,
            intent,
            intent_id,
            original: [None; 3],
            staged: [None; 3],
            created: 0,
            selected,
            preserved: 0,
            published: 0,
            committed: false,
            intent_alive: true,
            reported: false,
        };
        if let Err(primary) = value.record().and_then(|()| {
            value
                .parent
                .sync_all()
                .map_err(|error| fault(3, ApFileStage::Intent, error))
        }) {
            return Err(value.fail(primary));
        }
        if let Err(primary) = value.publish() {
            return Err(value.fail(primary));
        }
        Ok(value)
    }

    /// No rename, open-for-write or new candidate publication may renew business authority.
    fn check(&self) -> NGResult<()> {
        self.context
            .check()
            .and_then(|()| self.prepared.owner.check_output())
            .map_err(crate::network::platform::input_failure)
    }

    /// A fixed intent is durable before target mutations; no DOM or late diagnostic allocation.
    fn record(&mut self) -> NGResult<()> {
        let mut bytes = [0u8; 64];
        bytes[..8].copy_from_slice(b"NGAPCF01");
        bytes[8..24].copy_from_slice(self.prepared.nonce.as_bytes());
        bytes[24] = self.selected;
        bytes[25] = self
            .original
            .iter()
            .enumerate()
            .fold(0, |mask, (index, value)| {
                mask | if value.is_some() { 1 << index } else { 0 }
            });
        bytes[26] = self.preserved;
        bytes[27] = self.published;
        bytes[28] = u8::from(self.committed);
        bytes[32..36].copy_from_slice(&std::process::id().to_le_bytes());
        self.intent
            .seek(SeekFrom::Start(0))
            .and_then(|_| self.intent.write_all(&bytes))
            .and_then(|()| self.intent.set_len(bytes.len() as u64))
            .and_then(|()| self.intent.sync_all())
            .map_err(|error| fault(3, ApFileStage::Intent, error))
    }

    /// Complete and sync every selected candidate before the first original can be moved.
    fn publish(&mut self) -> NGResult<()> {
        for index in 0..3 {
            let file = &self.prepared.files[index];
            let Some(content) = &file.content else {
                continue;
            };
            self.check()?;
            self.original[index] = match fs::symlink_metadata(&file.path.value) {
                Ok(metadata) if metadata.is_file() || metadata.file_type().is_symlink() => {
                    Some(FileId::of(&metadata))
                }
                Ok(_) => {
                    return Err(fault(
                        index as u8,
                        ApFileStage::Prepare,
                        io::ErrorKind::InvalidInput.into(),
                    ))
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(fault(index as u8, ApFileStage::Prepare, error)),
            };
            match fs::symlink_metadata(&file.backup.value) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Ok(_) => {
                    return Err(fault(
                        index as u8,
                        ApFileStage::Preserve,
                        io::ErrorKind::AlreadyExists.into(),
                    ))
                }
                Err(error) => return Err(fault(index as u8, ApFileStage::Preserve, error)),
            }
            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(nix::libc::O_NOFOLLOW)
                .open(&file.temporary.value)
                .map_err(|error| fault(index as u8, ApFileStage::Stage, error))?;
            self.created |= 1 << index;
            self.staged[index] =
                Some(FileId::of(&output.metadata().map_err(|error| {
                    fault(index as u8, ApFileStage::Stage, error)
                })?));
            for bytes in content.as_ref().chunks(64 * 1024) {
                self.check()?;
                output
                    .write_all(bytes)
                    .map_err(|error| fault(index as u8, ApFileStage::Stage, error))?;
            }
            output
                .sync_all()
                .map_err(|error| fault(index as u8, ApFileStage::Stage, error))?;
        }
        self.record()?;
        self.parent
            .sync_all()
            .map_err(|error| fault(3, ApFileStage::Stage, error))?;
        for index in 0..3 {
            if self.selected & (1 << index) == 0 {
                continue;
            }
            self.check()?;
            let file = &self.prepared.files[index];
            if let Some(original) = self.original[index] {
                verify(&file.path.value, Some(original))
                    .map_err(|error| fault(index as u8, ApFileStage::Ownership, error))?;
                self.record()?;
                fs::rename(&file.path.value, &file.backup.value)
                    .map_err(|error| fault(index as u8, ApFileStage::Preserve, error))?;
                self.preserved |= 1 << index;
            } else {
                verify(&file.path.value, None)
                    .map_err(|error| fault(index as u8, ApFileStage::Ownership, error))?;
            }
            self.check()?;
            self.record()?;
            verify(&file.temporary.value, self.staged[index])
                .map_err(|error| fault(index as u8, ApFileStage::Ownership, error))?;
            fs::rename(&file.temporary.value, &file.path.value)
                .map_err(|error| fault(index as u8, ApFileStage::Publish, error))?;
            self.published |= 1 << index;
            self.record()?;
            self.parent
                .sync_all()
                .map_err(|error| fault(3, ApFileStage::Publish, error))?;
            #[cfg(test)]
            if let Some((after, control)) = &self.prepared.cancel_after_publish {
                if *after == index as u8 {
                    control.cancel();
                }
            }
            #[cfg(test)]
            if self.prepared.fail_after_publish == Some(index as u8) {
                return Err(fault(
                    index as u8,
                    ApFileStage::Publish,
                    io::ErrorKind::Other.into(),
                ));
            }
        }
        self.check()
    }

    /// Retire only the original intent inode, after all known native work was durably settled.
    fn retire(&mut self) -> Result<(), ApFileFault> {
        verify(&self.prepared.intent.value, Some(self.intent_id))
            .map_err(|error| ApFileFault::new(3, ApFileStage::Ownership, &error))?;
        fs::remove_file(&self.prepared.intent.value)
            .and_then(|()| self.parent.sync_all())
            .map_err(|error| ApFileFault::new(3, ApFileStage::Cleanup, &error))?;
        self.intent_alive = false;
        Ok(())
    }

    /// Restore exact native originals (including symlink metadata and prior absence) with no quota.
    pub(in crate::network) fn restore(&mut self) -> RestoreReport {
        let mut report = RestoreReport::default();
        for index in (0..3).rev() {
            let file = &self.prepared.files[index];
            let result = (|| {
                if self.preserved & (1 << index) != 0 {
                    verify(&file.backup.value, self.original[index])?;
                    verify(
                        &file.path.value,
                        if self.published & (1 << index) != 0 {
                            self.staged[index]
                        } else {
                            None
                        },
                    )?;
                    fs::rename(&file.backup.value, &file.path.value)?;
                    self.preserved &= !(1 << index);
                    self.published &= !(1 << index);
                } else if self.published & (1 << index) != 0 {
                    verify(&file.path.value, self.staged[index])?;
                    fs::remove_file(&file.path.value)?;
                    self.published &= !(1 << index);
                }
                if self.created & (1 << index) != 0 && self.staged[index].is_none() {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                if let Some(owned) = self.staged[index] {
                    match fs::symlink_metadata(&file.temporary.value) {
                        Ok(metadata) if FileId::of(&metadata) == owned => {
                            fs::remove_file(&file.temporary.value)?
                        }
                        Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error),
                    }
                }
                Ok::<_, io::Error>(())
            })();
            if let Err(error) = result {
                report.files[index] =
                    Some(ApFileFault::new(index as u8, ApFileStage::Restore, &error));
            }
        }
        if let Err(error) = self.parent.sync_all() {
            report.metadata = Some(ApFileFault::new(3, ApFileStage::Restore, &error));
        }
        if report.complete() {
            if let Err(error) = self.retire() {
                report.metadata = Some(error);
            }
        }
        self.reported = true;
        report
    }

    /// Preserve the primary cause and every independent file/metadata cleanup failure.
    pub(in crate::network) fn fail(mut self, primary: NGError) -> NGError {
        let report = self.restore();
        self.finish_failure(primary, report, None)
    }

    /// Service recovery is preaccepted, but cannot reload an unconfirmed file generation.
    pub(in crate::network) async fn fail_after<F>(mut self, primary: NGError, reload: F) -> NGError
    where
        F: Future<Output = NGResult<()>>,
    {
        let report = self.restore();
        let reload = if report.complete() {
            reload.await.err()
        } else {
            None
        };
        self.finish_failure(primary, report, reload)
    }

    /// The prepared concrete error cell avoids allocating while original authority is revoked.
    fn finish_failure(
        &mut self,
        primary: NGError,
        report: RestoreReport,
        reload: Option<NGError>,
    ) -> NGError {
        self.reported = true;
        self.prepared
            .failure
            .clone()
            .record(ApChangeEvidence {
                primary,
                restore: report.files,
                metadata: report.metadata,
                reload,
                recovery_pending: self.intent_alive,
            })
            .into()
    }

    /// The caller validates its commit decision before this method; only specific cleanup follows.
    pub(in crate::network) fn commit(mut self) -> NGResult<()> {
        self.committed = true;
        if let Err(primary) = self.record() {
            return Err(self.finish_failure(primary, RestoreReport::default(), None));
        }
        let mut report = RestoreReport::default();
        for index in 0..3 {
            if self.preserved & (1 << index) == 0 {
                continue;
            }
            let path = &self.prepared.files[index].backup.value;
            let result = verify(path, self.original[index]).and_then(|()| fs::remove_file(path));
            if let Err(error) = result {
                report.files[index] =
                    Some(ApFileFault::new(index as u8, ApFileStage::Cleanup, &error));
            }
        }
        if let Err(error) = self.parent.sync_all() {
            report.metadata = Some(ApFileFault::new(3, ApFileStage::Cleanup, &error));
        }
        if report.complete() {
            if let Err(error) = self.retire() {
                report.metadata = Some(error);
            }
        }
        if report.complete() {
            self.reported = true;
            Ok(())
        } else {
            let primary = report
                .files
                .iter()
                .flatten()
                .next()
                .copied()
                .or(report.metadata)
                .map(NGError::ApFile)
                .unwrap_or(NGError::ServiceUnavailable);
            Err(self.finish_failure(primary, report, None))
        }
    }
}

impl Drop for Applied<'_> {
    fn drop(&mut self) {
        if self.intent_alive && !self.reported {
            error!(transaction=%self.prepared.nonce,selected=self.selected,preserved=self.preserved,published=self.published,
                committed=self.committed,"AP file owner abandoned; durable intent and preimages retained, automatic replay prohibited");
        }
    }
}

/// The three known target roles provide context without constructing an owned message.
fn fault(file: u8, stage: ApFileStage, error: io::Error) -> NGError {
    ApFileFault::new(file, stage, &error).into()
}

/// An absent target or a specific inode is a different authority from a matching pathname.
fn verify(path: &Path, expected: Option<FileId>) -> io::Result<()> {
    match (fs::symlink_metadata(path), expected) {
        (Ok(metadata), Some(expected)) if FileId::of(&metadata) == expected => Ok(()),
        (Err(error), None) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        (Err(error), _) => Err(error),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}
