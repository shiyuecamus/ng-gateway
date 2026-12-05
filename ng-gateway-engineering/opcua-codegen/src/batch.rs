//! Prepared generation artifacts; preparing never opens a product output path.

use std::{
    fs::File,
    io::{Error as IoError, Result as StdResult, Write},
    path::{Component, Path},
};

use serde::Serialize;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use opcua_codegen::{
    error::CodeGenError,
    input::snapshot::{GenerationInputs, InputManifest},
};

/// Logical output bounds. These do not claim parser or renderer peak-memory admission.
#[derive(Clone, Copy, Debug)]
pub struct BatchLimits {
    /// Maximum number of distinct generated source files.
    pub files: usize,
    /// Maximum total UTF-8 source bytes retained by the batch.
    pub total_bytes: usize,
    /// Maximum bytes retained in any one generated source file.
    pub file_bytes: usize,
    /// Maximum serialized artifact bytes, including escaping and metadata.
    pub artifact_bytes: u64,
}

/// One complete output; paths remain logical until a separately reviewed application.
#[derive(Serialize)]
struct GeneratedFile {
    path: String,
    sha256: String,
    content: String,
}

/// Complete prepared output. No method applies it to a source tree.
pub struct PreparedGeneration {
    limits: BatchLimits,
    files: Vec<GeneratedFile>,
    total_bytes: usize,
    sealed: bool,
    inputs: Option<GenerationInputs>,
}

#[derive(Serialize)]
struct Artifact<'a> {
    format_version: u32,
    producer_package_version: &'static str,
    publisher_package_version: &'static str,
    content_bytes: usize,
    inputs: InputManifest<'a>,
    files: &'a [GeneratedFile],
}

struct LimitedWriter<'a> {
    file: &'a mut File,
    remaining: u64,
}

impl Write for LimitedWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        let length = u64::try_from(bytes.len()).map_err(IoError::other)?;
        if length > self.remaining {
            return Err(IoError::other("generation artifact byte limit exceeded"));
        }
        let written = self.file.write(bytes)?;
        self.remaining -= written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> StdResult<()> {
        self.file.flush()
    }
}

fn checked_path(path: &Path) -> Result<String, CodeGenError> {
    if path.as_os_str().is_empty() {
        return Err(CodeGenError::other("empty generation output path"));
    }
    let mut parts = Vec::new();
    for part in path.components() {
        let Component::Normal(part) = part else {
            return Err(CodeGenError::other(
                "generation output must be a relative normal path",
            ));
        };
        let part = part
            .to_str()
            .ok_or_else(|| CodeGenError::other("non-UTF8 generation path"))?;
        if part.is_empty()
            || part.len() > 128
            || part.ends_with('.')
            || !part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        {
            return Err(CodeGenError::other(
                "non-portable generation path component",
            ));
        }
        let stem = part
            .split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && matches!(stem.as_bytes()[3], b'1'..=b'9'))
        {
            return Err(CodeGenError::other("reserved generation path component"));
        }
        parts.push(part);
    }
    let path = parts.join("/");
    if path.len() > 1024 || !path.ends_with(".rs") {
        return Err(CodeGenError::other(
            "generation output must be a bounded Rust source path",
        ));
    }
    Ok(path)
}

impl PreparedGeneration {
    /// Create an empty unsealed batch with explicit positive logical bounds.
    pub(crate) fn new(limits: BatchLimits) -> Result<Self, CodeGenError> {
        if limits.files == 0
            || limits.file_bytes == 0
            || limits.total_bytes == 0
            || limits.file_bytes > limits.total_bytes
            || limits.artifact_bytes == 0
        {
            return Err(CodeGenError::other("invalid generation batch limits"));
        }
        Ok(Self {
            limits,
            files: Vec::new(),
            total_bytes: 0,
            sealed: false,
            inputs: None,
        })
    }

    /// Bind the exact original source/context owner, with no public synthetic-manifest path.
    pub(crate) fn bind_inputs(&mut self, inputs: GenerationInputs) -> Result<(), CodeGenError> {
        if self.inputs.is_some() || self.sealed {
            return Err(CodeGenError::other(
                "generation inputs already bound or sealed",
            ));
        }
        inputs.check_current()?;
        self.inputs = Some(inputs);
        Ok(())
    }
    /// Retain a complete new source file. Duplicate, case-fold and ancestor collisions fail closed.
    pub(crate) fn add_file(
        &mut self,
        path: &Path,
        header: &str,
        source: &str,
    ) -> Result<(), CodeGenError> {
        if self.sealed || self.files.len() >= self.limits.files {
            return Err(CodeGenError::other(
                "sealed batch or generated file count limit",
            ));
        }
        let path = checked_path(path)?;
        let folded = path.to_ascii_lowercase();
        if self.files.iter().any(|file| {
            let existing = file.path.to_ascii_lowercase();
            existing == folded
                || existing
                    .strip_prefix(&folded)
                    .is_some_and(|s| s.starts_with('/'))
                || folded
                    .strip_prefix(&existing)
                    .is_some_and(|s| s.starts_with('/'))
        }) {
            return Err(CodeGenError::other("colliding generation output paths"));
        }
        let bytes = header
            .len()
            .checked_add(source.len())
            .ok_or_else(|| CodeGenError::other("generation byte overflow"))?;
        let total = self
            .total_bytes
            .checked_add(bytes)
            .ok_or_else(|| CodeGenError::other("generation byte overflow"))?;
        if bytes > self.limits.file_bytes || total > self.limits.total_bytes {
            return Err(CodeGenError::other("generated source byte limit exceeded"));
        }
        let mut content = String::new();
        content
            .try_reserve_exact(bytes)
            .map_err(|_| CodeGenError::other("generation allocation refused"))?;
        content.push_str(header);
        content.push_str(source);
        self.files.push(GeneratedFile {
            path,
            sha256: String::new(),
            content,
        });
        self.total_bytes = total;
        Ok(())
    }

    /// Append another item belonging to the same target module; no file is opened.
    pub(crate) fn append_file(&mut self, path: &Path, source: &str) -> Result<(), CodeGenError> {
        if self.sealed {
            return Err(CodeGenError::other("sealed generation batch"));
        }
        let path = checked_path(path)?;
        let file = self
            .files
            .iter_mut()
            .find(|file| file.path == path)
            .ok_or_else(|| CodeGenError::other("generation append without original module"))?;
        let bytes = file
            .content
            .len()
            .checked_add(source.len())
            .ok_or_else(|| CodeGenError::other("generation byte overflow"))?;
        let total = self
            .total_bytes
            .checked_add(source.len())
            .ok_or_else(|| CodeGenError::other("generation byte overflow"))?;
        if bytes > self.limits.file_bytes || total > self.limits.total_bytes {
            return Err(CodeGenError::other("generated source byte limit exceeded"));
        }
        file.content
            .try_reserve_exact(source.len())
            .map_err(|_| CodeGenError::other("generation allocation refused"))?;
        file.content.push_str(source);
        self.total_bytes = total;
        Ok(())
    }

    /// Validate every complete Rust file and freeze deterministic file identities.
    pub(crate) fn seal(&mut self) -> Result<(), CodeGenError> {
        if self.sealed || self.files.is_empty() {
            return Err(CodeGenError::other(
                "empty or already sealed generation batch",
            ));
        }
        self.files.sort_by(|a, b| a.path.cmp(&b.path));
        for file in &mut self.files {
            syn::parse_file(&file.content)
                .map_err(|e| CodeGenError::from(e).in_file(&file.path))?;
            file.sha256 = hex::encode(Sha256::digest(file.content.as_bytes()));
        }
        self.sealed = true;
        Ok(())
    }

    /// Publish one complete artifact without replacing an existing destination.
    ///
    /// The destination parent must already exist. A parent sync failure after publication
    /// is returned as commit-uncertain; the published artifact is retained for inspection.
    pub fn publish_artifact(&self, path: &Path) -> Result<(), CodeGenError> {
        if !self.sealed {
            return Err(CodeGenError::other(
                "unsealed generation cannot be published",
            ));
        }
        let inputs = self
            .inputs
            .as_ref()
            .ok_or_else(|| CodeGenError::other("unbound generation inputs cannot publish"))?;
        inputs.check_current()?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| CodeGenError::other("artifact requires an explicit existing parent"))?;
        let mut pending = NamedTempFile::new_in(parent)
            .map_err(|e| CodeGenError::io("create generation artifact pending", e))?;
        let mut writer = LimitedWriter {
            file: pending.as_file_mut(),
            remaining: self.limits.artifact_bytes,
        };
        serde_json::to_writer(
            &mut writer,
            &Artifact {
                format_version: 2,
                inputs: inputs.manifest(),
                producer_package_version: opcua_codegen::PACKAGE_VERSION,
                publisher_package_version: env!("CARGO_PKG_VERSION"),
                content_bytes: self.total_bytes,
                files: &self.files,
            },
        )
        .map_err(|e| CodeGenError::other(format!("serialize generation artifact: {e}")))?;
        writer
            .flush()
            .map_err(|e| CodeGenError::io("flush generation artifact", e))?;
        pending
            .as_file()
            .sync_all()
            .map_err(|e| CodeGenError::io("sync generation artifact", e))?;
        inputs.check_current()?;
        let published = pending.persist_noclobber(path).map_err(|e| {
            CodeGenError::io("publish generation artifact without replacement", e.error)
        })?;
        published
            .sync_all()
            .map_err(|e| CodeGenError::io("published generation artifact commit uncertain", e))?;
        File::open(parent)
            .and_then(|file| file.sync_all())
            .map_err(|e| CodeGenError::io("generation artifact directory commit uncertain", e))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{BatchLimits, PreparedGeneration};
    use crate::test_support;
    use opcua_codegen::error::CodeGenErrorKind;
    use serde_json::Value;
    use std::{
        error::Error as StdError, fs, io::ErrorKind as StdErrorKind, path::Path, sync::Barrier,
        thread,
    };

    fn limits() -> BatchLimits {
        BatchLimits {
            files: 4,
            total_bytes: 4096,
            file_bytes: 2048,
            artifact_bytes: 32768,
        }
    }

    fn bound_batch(
        root: &Path,
        limits: BatchLimits,
    ) -> Result<PreparedGeneration, Box<dyn StdError>> {
        let mut batch = PreparedGeneration::new(limits)?;
        batch.bind_inputs(test_support::empty_inputs(root)?)?;
        Ok(batch)
    }
    #[test]
    fn logical_paths_reject_escape_portability_and_collision() -> Result<(), Box<dyn StdError>> {
        let mut batch = PreparedGeneration::new(limits())?;
        for path in [
            "/outside.rs",
            "../outside.rs",
            "a/../../outside.rs",
            "a\\b.rs",
            "a/NUL.rs",
            "a/COM1.rs",
            "a/b.txt",
            "",
        ] {
            assert!(
                batch
                    .add_file(Path::new(path), "", "pub struct Item;")
                    .is_err(),
                "{path}"
            );
        }
        batch.add_file(Path::new("owner/item.rs"), "", "pub struct Item;")?;
        assert!(batch
            .add_file(Path::new("OWNER/ITEM.rs"), "", "pub struct Other;")
            .is_err());
        assert!(batch
            .add_file(Path::new("owner/item.rs/child.rs"), "", "pub struct Child;")
            .is_err());
        Ok(())
    }

    #[test]
    fn rejected_or_unsealed_batch_preserves_product_sources_and_artifact(
    ) -> Result<(), Box<dyn StdError>> {
        let root = tempfile::tempdir()?;
        let sentinel = root.path().join("product.rs");
        fs::write(&sentinel, "original C2 source")?;
        let path = root.path().join("batch.json");
        let mut batch = bound_batch(root.path(), limits())?;
        batch.add_file(Path::new("product.rs"), "", "pub struct Valid;")?;
        assert!(batch.publish_artifact(&path).is_err());
        assert!(!path.exists());
        batch.add_file(Path::new("later.rs"), "", "invalid Rust {")?;
        assert!(batch.seal().is_err());
        assert!(batch.publish_artifact(&path).is_err());
        assert!(!path.exists());
        assert_eq!(fs::read_to_string(&sentinel)?, "original C2 source");
        Ok(())
    }

    #[test]
    fn complete_artifact_is_deterministic_and_never_replaces_destination(
    ) -> Result<(), Box<dyn StdError>> {
        let root = tempfile::tempdir()?;
        let mut batch = bound_batch(root.path(), limits())?;
        batch.add_file(Path::new("z.rs"), "// source\n", "pub struct Last;")?;
        batch.add_file(Path::new("a.rs"), "", "pub struct First;")?;
        batch.seal()?;
        let first = root.path().join("first.json");
        let second = root.path().join("second.json");
        batch.publish_artifact(&first)?;
        batch.publish_artifact(&second)?;
        let bytes = fs::read(&first)?;
        assert_eq!(bytes, fs::read(&second)?);
        let value: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(value["files"][0]["path"], "a.rs");
        assert!(batch.publish_artifact(&first).is_err());
        assert_eq!(bytes, fs::read(&first)?);
        assert!(batch
            .append_file(Path::new("a.rs"), "pub struct Later;")
            .is_err());
        Ok(())
    }

    #[test]
    fn concurrent_complete_batches_have_one_winner_without_mixing_outputs(
    ) -> Result<(), Box<dyn StdError>> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("generation.json");
        let mut first = bound_batch(root.path(), limits())?;
        first.add_file(Path::new("first.rs"), "", "pub struct First;")?;
        first.seal()?;
        let mut second = bound_batch(root.path(), limits())?;
        second.add_file(Path::new("second.rs"), "", "pub struct Second;")?;
        second.seal()?;
        let barrier = Barrier::new(2);
        let outcomes = thread::scope(|scope| {
            let publish = |batch: &PreparedGeneration| {
                barrier.wait();
                batch
                    .publish_artifact(&path)
                    .map_err(|error| match error.kind() {
                        CodeGenErrorKind::Io(_, cause) => Ok(cause.kind()),
                        _ => Err(error.to_string()),
                    })
            };
            let first = scope.spawn(move || publish(&first));
            let second = scope.spawn(move || publish(&second));
            Ok::<_, Box<dyn StdError>>([
                first.join().map_err(|_| "first publisher panicked")?,
                second.join().map_err(|_| "second publisher panicked")?,
            ])
        })?;
        assert_eq!(outcomes.iter().filter(|r| r.is_ok()).count(), 1);
        let failures: Vec<_> = outcomes.iter().filter_map(|r| r.as_ref().err()).collect();
        assert_eq!(failures, vec![&Ok(StdErrorKind::AlreadyExists)]);
        let value: Value = serde_json::from_slice(&fs::read(&path)?)?;
        assert_eq!(
            value["files"]
                .as_array()
                .ok_or("missing output file list")?
                .len(),
            1
        );
        assert!(matches!(
            value["files"][0]["path"].as_str(),
            Some("first.rs" | "second.rs")
        ));
        assert_eq!(fs::read_dir(root.path())?.count(), 2);
        Ok(())
    }

    #[test]
    fn artifact_limits_prevent_publication() -> Result<(), Box<dyn StdError>> {
        let root = tempfile::tempdir()?;
        let mut bounded = limits();
        bounded.artifact_bytes = 16;
        let mut batch = bound_batch(root.path(), bounded)?;
        batch.add_file(Path::new("item.rs"), "", "pub struct Item;")?;
        batch.seal()?;
        let path = root.path().join("batch.json");
        assert!(batch.publish_artifact(&path).is_err());
        assert!(!path.exists());
        assert_eq!(fs::read_dir(root.path())?.count(), 1);
        Ok(())
    }
}
