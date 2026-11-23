//! Retained filesystem authority for original configuration and source files.
use crate::{
    error::{CodeGenError, CodeGenErrorKind},
    input::context::GenerationContext,
};
use rustix::fs::{open, openat, Mode, OFlags};
use std::{
    fs::{self, File, Metadata},
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// Immutable metadata witnessing the original regular file incarnation and version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileVersion {
    device: u64,
    inode: u64,
    bytes: u64,
    links: u64,
    mtime: i64,
    mtime_ns: i64,
    ctime: i64,
    ctime_ns: i64,
}
impl TryFrom<Metadata> for FileVersion {
    type Error = CodeGenError;
    fn try_from(m: Metadata) -> Result<Self, Self::Error> {
        if !m.is_file() || m.nlink() != 1 {
            return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                "source must be an original regular single-link file",
            )));
        }
        Ok(Self {
            device: m.dev(),
            inode: m.ino(),
            bytes: m.len(),
            links: m.nlink(),
            mtime: m.mtime(),
            mtime_ns: m.mtime_nsec(),
            ctime: m.ctime(),
            ctime_ns: m.ctime_nsec(),
        })
    }
}
impl FileVersion {
    /// Raw extent used for admission before allocation.
    pub(crate) fn bytes(self) -> u64 {
        self.bytes
    }
    /// Check duplicate underlying files, including names created before capture.
    pub(crate) fn same_file(self, other: Self) -> bool {
        self.device == other.device && self.inode == other.inode
    }
}

/// Original root descriptor, independent of later path resolution.
pub(crate) struct DirectoryAuthority {
    directory: File,
    canonical: PathBuf,
    device: u64,
    inode: u64,
}

fn io_error(operation: &str, error: impl Into<io::Error>) -> CodeGenError {
    CodeGenError::io(operation, error.into())
}

impl DirectoryAuthority {
    /// Pin the operator-selected configuration directory; descendants never follow symlinks.
    pub(crate) fn capture(
        configuration: &Path,
        context: &GenerationContext,
    ) -> Result<(Self, PathBuf), CodeGenError> {
        context.check()?;
        let absolute = std::path::absolute(configuration)
            .map_err(|e| io_error("locate original configuration", e))?;
        let parent = absolute.parent().ok_or_else(|| {
            CodeGenError::new(CodeGenErrorKind::InputContract(
                "configuration parent is missing",
            ))
        })?;
        let name = absolute.file_name().ok_or_else(|| {
            CodeGenError::new(CodeGenErrorKind::InputContract(
                "configuration name is missing",
            ))
        })?;
        let canonical =
            fs::canonicalize(parent).map_err(|e| io_error("resolve original input root", e))?;
        let directory = File::from(
            open(
                &canonical,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| io_error("open original input root", e))?,
        );
        let m = directory
            .metadata()
            .map_err(|e| io_error("inspect original input root", e))?;
        let authority = Self {
            directory,
            canonical,
            device: m.dev(),
            inode: m.ino(),
        };
        authority.check(context)?;
        Ok((authority, PathBuf::from(name)))
    }
    /// Relative source paths are explicit portable components, without normalization aliases.
    pub(crate) fn validate_path(path: &Path) -> Result<(), CodeGenError> {
        let text = path.to_str().ok_or_else(|| {
            CodeGenError::new(CodeGenErrorKind::InputContract("source path must be UTF8"))
        })?;
        if text.is_empty()
            || text.len() > 4096
            || text.contains(['\\', '\0'])
            || text.split('/').count() > 32
            || text
                .split('/')
                .any(|part| part.is_empty() || matches!(part, "." | ".."))
            || path.is_absolute()
        {
            return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                "source path must contain bounded normal relative components",
            )));
        }
        Ok(())
    }
    /// Open each relative component against retained descriptors, never a followed child path.
    pub(crate) fn open_file(
        &self,
        path: &Path,
        context: &GenerationContext,
    ) -> Result<File, CodeGenError> {
        Self::validate_path(path)?;
        self.check(context)?;
        let mut directory = None;
        let mut components = path.components().peekable();
        while let Some(component) = components.next() {
            context.check()?;
            let parent = directory.as_ref().unwrap_or(&self.directory);
            let mut flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
            if components.peek().is_some() {
                flags |= OFlags::DIRECTORY;
            }
            let file = File::from(
                openat(parent, component.as_os_str(), flags, Mode::empty())
                    .map_err(|e| io_error("open original declared source", e))?,
            );
            if components.peek().is_none() {
                return Ok(file);
            }
            directory = Some(file);
        }
        Err(CodeGenError::new(CodeGenErrorKind::InputContract(
            "source file component is missing",
        )))
    }
    /// Root incarnation must still be the one captured by this job.
    pub(crate) fn check(&self, context: &GenerationContext) -> Result<(), CodeGenError> {
        context.check()?;
        let held = self
            .directory
            .metadata()
            .map_err(|e| io_error("inspect retained input root", e))?;
        let named = fs::symlink_metadata(&self.canonical)
            .map_err(|e| io_error("inspect current input root", e))?;
        if !held.is_dir()
            || !named.is_dir()
            || held.dev() != self.device
            || held.ino() != self.inode
            || named.dev() != self.device
            || named.ino() != self.inode
        {
            return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                "original input root incarnation changed",
            )));
        }
        Ok(())
    }
}
