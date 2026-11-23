//! Exact captured input bytes and leases retained by their actual buffer owners.
use crate::{
    error::{CodeGenError, CodeGenErrorKind},
    input::{
        authority::{DirectoryAuthority, FileVersion},
        context::{GenerationContext, InputLimits},
        source::{SourceDeclaration, SourceDigest, SourceFormat},
    },
    CodeGenConfig,
};
use ng_gateway_runtime::admission::ByteLease;
use serde::{
    ser::{SerializeSeq, SerializeStruct},
    Serialize, Serializer,
};
use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    str::FromStr,
};

/// Actual input buffer precedes its lease so destruction frees memory before credit.
struct CapturedFile {
    /// Original exact-capacity raw backing; never grown on input mutation.
    bytes: Vec<u8>,
    /// Canonical runtime charge released after the actual backing is destroyed.
    _lease: ByteLease,
    /// Retained original file descriptor, independent of later path resolution.
    descriptor: File,
    /// Normal relative path used only to recheck the original named incarnation.
    path: PathBuf,
    /// Original descriptor identity, extent and mutation version.
    version: FileVersion,
    /// Digest of the bytes actually read and checked against the recipe.
    digest: SourceDigest,
}
impl CapturedFile {
    /// Capture one original FD directly into an admitted exact backing, never grow on input changes.
    fn capture(
        root: &DirectoryAuthority,
        path: &Path,
        maximum: usize,
        expected: Option<SourceDigest>,
        context: &GenerationContext,
    ) -> Result<Self, CodeGenError> {
        context.check()?;
        let mut descriptor = root.open_file(path, context)?;
        let version = FileVersion::try_from(
            descriptor
                .metadata()
                .map_err(|e| CodeGenError::io("inspect original source", e))?,
        )?;
        let size = usize::try_from(version.bytes())
            .map_err(|_| CodeGenError::new(CodeGenErrorKind::InputLimit("source extent")))?;
        if size > maximum {
            return Err(CodeGenError::new(CodeGenErrorKind::InputLimit(
                "source bytes",
            )));
        }
        let lease = context
            .budget
            .reserve(size)
            .ok_or_else(|| CodeGenError::new(CodeGenErrorKind::Quota))?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(size)
            .map_err(|_| CodeGenError::new(CodeGenErrorKind::Quota))?;
        // Pinned Rust Global/RawVec returns this requested capacity; a toolchain change needs a new audit.
        if bytes.capacity() != size {
            return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                "unsupported raw backing capacity",
            )));
        }
        bytes.resize(size, 0);
        let mut offset = 0;
        while offset < size {
            context.check()?;
            let end = offset.saturating_add(64 * 1024).min(size);
            match descriptor.read(&mut bytes[offset..end]) {
                Ok(0) => {
                    return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                        "original source truncated during capture",
                    )))
                }
                Ok(read) => offset += read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(CodeGenError::io("read original source", error)),
            }
        }
        context.check()?;
        let mut probe = [0];
        loop {
            context.check()?;
            match descriptor.read(&mut probe) {
                Ok(0) => break,
                Ok(_) => {
                    return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                        "original source grew during capture",
                    )))
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(CodeGenError::io("probe original source extent", error)),
            }
        }
        let after = FileVersion::try_from(
            descriptor
                .metadata()
                .map_err(|e| CodeGenError::io("recheck original source", e))?,
        )?;
        if after != version {
            return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                "original source version changed during capture",
            )));
        }
        let digest = SourceDigest::of(&bytes);
        if expected.is_some_and(|expected| expected != digest) {
            return Err(CodeGenError::new(CodeGenErrorKind::DigestMismatch));
        }
        std::str::from_utf8(&bytes).map_err(|_| {
            CodeGenError::new(CodeGenErrorKind::InputContract("source must be UTF8"))
        })?;
        context.check()?;
        let file = Self {
            bytes,
            _lease: lease,
            descriptor,
            path: path.to_owned(),
            version,
            digest,
        };
        file.check(root, context)?;
        Ok(file)
    }
    /// Reject path/FD replacement or mutation without rereading another content generation.
    fn check(
        &self,
        root: &DirectoryAuthority,
        context: &GenerationContext,
    ) -> Result<(), CodeGenError> {
        context.check()?;
        let held = FileVersion::try_from(
            self.descriptor
                .metadata()
                .map_err(|e| CodeGenError::io("inspect retained source", e))?,
        )?;
        let named = FileVersion::try_from(
            root.open_file(&self.path, context)?
                .metadata()
                .map_err(|e| CodeGenError::io("inspect named source", e))?,
        )?;
        if held != self.version || named != self.version {
            return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                "original source incarnation or version changed",
            )));
        }
        Ok(())
    }
    fn text(&self) -> Result<&str, CodeGenError> {
        std::str::from_utf8(&self.bytes).map_err(|_| {
            CodeGenError::new(CodeGenErrorKind::InputContract(
                "captured source must be UTF8",
            ))
        })
    }
}

/// Immutable configuration and all declared source snapshots for one original generation.
pub struct GenerationInputs {
    /// Original directory authority held through every prepared output owner.
    root: DirectoryAuthority,
    /// Decoded immutable recipe corresponding to configuration_file.
    pub(crate) configuration: CodeGenConfig,
    /// Actual configuration bytes, provenance and raw allocation charge.
    configuration_file: CapturedFile,
    /// Captured source owners in exact declaration order; no second file reads.
    files: Vec<CapturedFile>,
    /// Original cancellation, deadline and aggregate domain owned by this generation.
    pub(crate) context: GenerationContext,
    /// Declared input-work limits used before native decoding.
    pub(crate) limits: InputLimits,
}
impl GenerationInputs {
    /// Capture every declared source and its exact expected digest before typed loading.
    pub fn capture(
        configuration_path: &Path,
        context: GenerationContext,
        limits: InputLimits,
    ) -> Result<Self, CodeGenError> {
        limits.validate()?;
        context.check()?;
        let (root, path) = DirectoryAuthority::capture(configuration_path, &context)?;
        let configuration_file = CapturedFile::capture(
            &root,
            &path,
            crate::config::MAX_CONFIGURATION_BYTES.min(limits.total_bytes),
            None,
            &context,
        )?;
        let configuration = CodeGenConfig::from_str(configuration_file.text()?)?;
        if configuration.sources.len() > limits.sources {
            return Err(CodeGenError::new(CodeGenErrorKind::InputLimit(
                "declared sources",
            )));
        }
        for (index, declaration) in configuration.sources.iter().enumerate() {
            declaration.validate()?;
            DirectoryAuthority::validate_path(&declaration.path)?;
            if declaration.path == path
                || configuration.sources[..index]
                    .iter()
                    .any(|other| other.id == declaration.id || other.path == declaration.path)
            {
                return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                    "duplicate source ID or path",
                )));
            }
        }
        let mut total = configuration_file.bytes.len();
        let mut files: Vec<CapturedFile> = Vec::new();
        for declaration in &configuration.sources {
            let remaining = limits.total_bytes.checked_sub(total).ok_or_else(|| {
                CodeGenError::new(CodeGenErrorKind::InputLimit("aggregate source bytes"))
            })?;
            let file = CapturedFile::capture(
                &root,
                &declaration.path,
                limits.file_bytes.min(remaining),
                Some(declaration.sha256),
                &context,
            )
            .map_err(|e| e.in_file(declaration.path.to_string_lossy()))?;
            if file.version.same_file(configuration_file.version)
                || files
                    .iter()
                    .any(|other| file.version.same_file(other.version))
            {
                return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                    "duplicate original source file",
                )));
            }
            total = total.checked_add(file.bytes.len()).ok_or_else(|| {
                CodeGenError::new(CodeGenErrorKind::InputLimit("aggregate source bytes"))
            })?;
            files.push(file);
        }
        let inputs = Self {
            root,
            configuration,
            configuration_file,
            files,
            context,
            limits,
        };
        inputs.check_current()?;
        Ok(inputs)
    }
    /// Locate only an explicitly declared source ID; filenames and URIs are not fallback aliases.
    pub(crate) fn source(&self, id: &str) -> Result<(&SourceDeclaration, &str), CodeGenError> {
        self.context.check()?;
        if id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                "invalid source ID reference",
            )));
        }
        let (index, declaration) = self
            .configuration
            .sources
            .iter()
            .enumerate()
            .find(|(_, source)| source.id == id)
            .ok_or_else(|| {
                CodeGenError::new(CodeGenErrorKind::InputContract(
                    "target references an undeclared source ID",
                ))
            })?;
        let file = self.files.get(index).ok_or_else(|| {
            CodeGenError::new(CodeGenErrorKind::InputContract(
                "captured source index invariant",
            ))
        })?;
        Ok((declaration, file.text()?))
    }
    /// Validate every declared target role before any typed schema loading or output generation.
    pub(crate) fn validate_targets(&self) -> Result<(), CodeGenError> {
        let require = |id: &str, format: SourceFormat| -> Result<(), CodeGenError> {
            if self.source(id)?.0.format != format {
                return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                    "target source has the wrong declared format",
                )));
            }
            Ok(())
        };
        for target in &self.configuration.targets {
            self.context.check()?;
            match target {
                crate::CodeGenTarget::Types(target) => {
                    let format = self.source(&target.source)?.0.format;
                    if !matches!(format, SourceFormat::NodeSet | SourceFormat::BinarySchema) {
                        return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                            "Types target requires node-set or binary-schema",
                        )));
                    }
                    if format == SourceFormat::BinarySchema
                        && (!target.dependent_nodesets.is_empty() || target.node_ids_from_nodeset)
                    {
                        return Err(CodeGenError::new(CodeGenErrorKind::InputContract(
                            "nodeset-only Types options cannot be ignored for binary-schema",
                        )));
                    }
                    for dependent in &target.dependent_nodesets {
                        require(&dependent.source, SourceFormat::NodeSet)?;
                    }
                }
                crate::CodeGenTarget::Nodes(target) => {
                    require(&target.source, SourceFormat::NodeSet)?;
                    if target.max_nodes_per_file == 0
                        || target.max_nodes_per_file > self.limits.xml_nodes as usize
                    {
                        return Err(CodeGenError::new(CodeGenErrorKind::InputLimit(
                            "nodes per generated file",
                        )));
                    }
                    for schema in &target.types {
                        require(&schema.source, SourceFormat::XmlSchema)?;
                    }
                }
                crate::CodeGenTarget::Ids(target) => {
                    require(&target.source, SourceFormat::NodeIds)?
                }
                crate::CodeGenTarget::Events(target) => {
                    require(&target.source, SourceFormat::NodeSet)?;
                    for schema in &target.types {
                        require(&schema.source, SourceFormat::XmlSchema)?;
                    }
                    for dependent in &target.dependent_nodesets {
                        require(&dependent.source, SourceFormat::NodeSet)?;
                    }
                }
            }
        }
        Ok(())
    }
    /// Publication must still observe the original root, files, cancellation and fixed deadline.
    pub fn check_current(&self) -> Result<(), CodeGenError> {
        self.root.check(&self.context)?;
        self.configuration_file.check(&self.root, &self.context)?;
        for file in &self.files {
            file.check(&self.root, &self.context)?;
        }
        self.context.check()
    }
    /// Borrow actual captured provenance without cloning source bytes or identity strings.
    pub fn manifest(&self) -> InputManifest<'_> {
        InputManifest(self)
    }
}

/// Borrow the original parsed recipe without permitting captured input mutation.
impl AsRef<CodeGenConfig> for GenerationInputs {
    fn as_ref(&self) -> &CodeGenConfig {
        &self.configuration
    }
}

/// Serialization borrows the actual captured owners, never a caller-supplied hash list.
pub struct InputManifest<'a>(&'a GenerationInputs);
#[derive(Serialize)]
struct FileIdentity<'a> {
    source_id: Option<&'a str>,
    format: Option<SourceFormat>,
    path: &'a Path,
    bytes: usize,
    sha256: SourceDigest,
}
struct SourceIdentities<'a>(&'a GenerationInputs);
impl Serialize for SourceIdentities<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(Some(self.0.files.len()))?;
        for (file, declaration) in self.0.files.iter().zip(&self.0.configuration.sources) {
            sequence.serialize_element(&FileIdentity {
                source_id: Some(&declaration.id),
                format: Some(declaration.format),
                path: &file.path,
                bytes: file.bytes.len(),
                sha256: file.digest,
            })?;
        }
        sequence.end()
    }
}
impl Serialize for InputManifest<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let config = &self.0.configuration_file;
        let mut manifest = serializer.serialize_struct("InputManifest", 2)?;
        manifest.serialize_field(
            "configuration",
            &FileIdentity {
                source_id: None,
                format: None,
                path: &config.path,
                bytes: config.bytes.len(),
                sha256: config.digest,
            },
        )?;
        manifest.serialize_field("sources", &SourceIdentities(self.0))?;
        manifest.end()
    }
}
