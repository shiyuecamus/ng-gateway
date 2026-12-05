//! Read and persist quota policies in the single selected startup TOML.

use ng_gateway_domain::{
    domain::{
        resource_quota::{
            ExtensionStoreQuotaPatch, GlobalQuotaKey, GlobalQuotaPatch, QuotaAmount,
            QuotaConfiguration, QuotaField,
        },
        system_settings::SettingValueSource,
    },
    error::{NGError, NGResult},
    settings::{ExtensionStoreSettings, Settings, ENV_PREFIX, ENV_SEPARATOR},
};
use ng_gateway_utils::hash::sha256_hex;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::{
    env,
    fs::{self, File, Metadata, OpenOptions, TryLockError},
    io::{Error as IoError, ErrorKind as StdErrorKind, Read, Write},
    iter,
    path::{Path, PathBuf},
    str as std_str,
};
use tempfile::Builder;
use toml_edit::{DocumentMut, Formatted, Item, Table, TableLike, Value};

/// Limit the control-plane copy and TOML parse before entering the configuration writer.
const MAX_CONFIG_BYTES: u64 = 4 * 1024 * 1024;
/// Conservative storage for one native read and a reload through the canonical TOML parser.
pub const SOURCE_OBSERVATION_RESERVATION_BYTES: usize = 4 * MAX_CONFIG_BYTES as usize;
const BOM: &[u8] = b"\xef\xbb\xbf";

/// Read a coherent configuration sample, without touching the actor or writing the source.
pub fn configuration<P: GlobalQuotaPatch>(
    settings: &Settings,
) -> NGResult<QuotaConfiguration<P::Key>> {
    Ok(Source::<P>::read(settings.config_path())?.view)
}

/// Read the actual startup policy again without acquiring a second writer.
pub fn confirm_live_source<P: GlobalQuotaPatch>(
    settings: &Settings,
    expected_hash: &str,
) -> NGResult<P::Values> {
    confirmed_policy::<P>(settings.config_path(), expected_hash)
}

fn confirmed_policy<P: GlobalQuotaPatch>(path: &Path, expected_hash: &str) -> NGResult<P::Values> {
    let source = Source::<P>::read(path)?;
    if source.view.source_hash.as_deref() != Some(expected_hash) {
        return Err(source_changed());
    }
    Ok(source.desired)
}

/// An exact scoped policy derived from the currently selected configuration bytes.
pub struct ExtensionStorePolicyObservation {
    source_hash: Option<String>,
    /// The policy the original startup loader would read right now.
    pub policy: ExtensionStoreSettings,
}

impl ExtensionStorePolicyObservation {
    /// Revalidate the real bounded file even if its metadata could have remained unchanged.
    /// Within one process only a changed content fingerprint needs to be parsed again.
    pub fn sample(settings: &Settings, previous: Option<Self>) -> NGResult<Self> {
        let source = FileContents::read(settings.config_path())?;
        let source_hash = source.hash();
        if let Some(prior) = previous {
            if prior.source_hash == source_hash {
                return Ok(prior);
            }
        }
        Ok(Self {
            source_hash,
            policy: validated_settings::<ExtensionStoreQuotaPatch>(
                settings.config_path(),
                source.text()?,
            )?,
        })
    }
}

/// Validate a proposed policy and source version without acquiring a write lock.
pub fn preview<P: GlobalQuotaPatch>(
    settings: &Settings,
    expected_hash: Option<&str>,
    patch: P,
) -> NGResult<QuotaPolicyPreview<P::Values>> {
    let path = settings.config_path();
    Source::<P>::read(path)?
        .draft(path, expected_hash, patch)
        .map(|draft| QuotaPolicyPreview {
            current: draft.current,
            desired: draft.desired,
        })
}

/// The policy read from disk and the policy that would result from a validated edit.
pub struct QuotaPolicyPreview<Values> {
    /// Effective startup policy from the sampled file and environment.
    pub current: Values,
    /// Effective startup policy after only the requested fields are edited.
    pub desired: Values,
}

/// A file mutation with an exclusive writer and a frozen source version.
///
/// The caller must durably register the before/after fingerprints before calling
/// `persist`. Retaining this value retains the original file writer.
pub struct PreparedQuotaPolicy<P: GlobalQuotaPatch> {
    writer: QuotaFileWriter,
    draft: Draft<P>,
}

impl<P: GlobalQuotaPatch> PreparedQuotaPolicy<P> {
    /// Bind the edit to the exact selected startup path without exposing the path itself.
    pub fn source_id(&self) -> String {
        self.writer.source_id()
    }

    /// Source that authorized this edit. A missing initial file has no fingerprint.
    pub fn before_hash(&self) -> Option<&str> {
        self.draft.before_hash.as_deref()
    }

    /// Expected fingerprint after a durable replacement, used by crash recovery.
    pub fn after_hash(&self) -> &str {
        &self.draft.after_hash
    }

    /// Policy the owning actor must compare and apply after the file is durable.
    pub fn desired(&self) -> P::Values {
        self.draft.desired
    }

    /// Original startup policy used to verify that the running owner has no source drift.
    pub fn current(&self) -> P::Values {
        self.draft.current
    }

    /// Replace and synchronize the exact source confirmed by the caller's journal.
    pub fn persist(self, authorize: impl FnOnce() -> NGResult<()>) -> NGResult<QuotaFileWriter> {
        let current = FileContents::read(&self.writer.file)?;
        if current.hash().as_deref() != self.before_hash() {
            return Err(source_changed());
        }
        if !current.writable {
            return Err(unsupported_source());
        }
        let staging = if self.before_hash() != Some(self.after_hash()) {
            let mut staging = Builder::new()
                .prefix(".ng-config-")
                .tempfile_in(&self.writer.directory)
                .map_err(|error| config_io("create private configuration staging file", error))?;
            staging
                .write_all(&self.draft.bytes)
                .and_then(|()| staging.as_file().sync_all())
                .map_err(|error| config_io("sync private configuration staging file", error))?;
            // A local editor may ignore the advisory lock. Recheck immediately before rename.
            let current = FileContents::read(&self.writer.file)?;
            if !current.writable || current.hash().as_deref() != self.before_hash() {
                return Err(source_changed());
            }
            Some(staging)
        } else {
            None
        };
        authorize()?;
        if let Some(staging) = staging {
            staging
                .persist(&self.writer.file)
                .map_err(|error| config_io("replace the startup configuration", error.error))?;
        }
        // A failing directory sync leaves the durable outcome unresolved. The
        // journal can compare both hashes and sync again before applying.
        if self.writer.confirm_persisted::<P>(self.after_hash())? != self.draft.desired {
            return Err(source_changed());
        }
        Ok(self.writer)
    }
}

/// The selected TOML's advisory writer, retained through persistence and runtime readback.
pub struct QuotaFileWriter {
    file: PathBuf,
    directory: PathBuf,
    _lock: File,
}

impl QuotaFileWriter {
    /// Resolve the actual startup path and acquire its exclusive writer.
    pub fn open(settings: &Settings) -> NGResult<Self> {
        let file = settings.config_path();
        let parent = file.parent().ok_or_else(unsupported_source)?;
        let directory = parent
            .canonicalize()
            .map_err(|error| config_io("resolve configuration directory", error))?;
        let file = directory.join(file.file_name().ok_or_else(unsupported_source)?);
        let lock = lock_writer(&file)?;
        Ok(Self {
            file,
            directory,
            _lock: lock,
        })
    }

    /// Non-secret binding to the physical configuration path, independent of its contents.
    pub fn source_id(&self) -> String {
        sha256_hex(self.file.as_os_str().as_encoded_bytes())
    }

    /// Current file fingerprint under the writer, including known absence.
    pub fn source_hash(&self) -> NGResult<Option<String>> {
        Ok(FileContents::read(&self.file)?.hash())
    }

    /// Capture the edit from the currently observed source under the exclusive writer.
    pub fn prepare<P: GlobalQuotaPatch>(
        self,
        expected_hash: Option<&str>,
        patch: P,
    ) -> NGResult<PreparedQuotaPolicy<P>> {
        let draft = Source::<P>::read(&self.file)?.draft(&self.file, expected_hash, patch)?;
        Ok(PreparedQuotaPolicy {
            writer: self,
            draft,
        })
    }

    /// Confirm a durable replacement against its fingerprint and current environment.
    pub fn confirm_persisted<P: GlobalQuotaPatch>(
        &self,
        expected_hash: &str,
    ) -> NGResult<P::Values> {
        sync_source(&self.file, &self.directory, expected_hash)?;
        confirmed_policy::<P>(&self.file, expected_hash)
    }
}

/// Captured exact bytes and current ability to edit the selected source.
struct FileContents {
    bytes: Option<Vec<u8>>,
    writable: bool,
}

impl FileContents {
    fn read(path: &Path) -> NGResult<Self> {
        if path.extension().and_then(|ext| ext.to_str()) != Some("toml") {
            return Err(unsupported_source());
        }
        let parent = path.parent().ok_or_else(unsupported_source)?;
        let writable_parent = match fs::metadata(parent) {
            Ok(meta) => meta.is_dir() && !meta.permissions().readonly(),
            Err(error) if error.kind() == StdErrorKind::NotFound => false,
            Err(error) => return Err(config_io("inspect configuration directory", error)),
        };
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == StdErrorKind::NotFound => {
                let mut fallback = path.as_os_str().to_owned();
                fallback.push(".toml");
                if Path::new(&fallback).is_file() {
                    return Err(source_changed());
                }
                return Ok(Self {
                    bytes: None,
                    writable: writable_parent,
                });
            }
            Err(error) => return Err(config_io("inspect configuration source", error)),
        };
        if !metadata.is_file() && !metadata.is_symlink() {
            return Err(unsupported_source());
        }
        let file = open_regular(path)?;
        let bytes = read_file(&file)?;
        let writable = writable_parent
            && !metadata.is_symlink()
            && !metadata.permissions().readonly()
            && single_link(&metadata);
        Ok(Self {
            bytes: Some(bytes),
            writable,
        })
    }

    fn hash(&self) -> Option<String> {
        self.bytes.as_deref().map(sha256_hex)
    }

    fn text(&self) -> NGResult<&str> {
        let bytes = self.bytes.as_deref().unwrap_or_default();
        std_str::from_utf8(bytes.strip_prefix(BOM).unwrap_or(bytes)).map_err(|_| invalid_source())
    }
}

/// Typed current policy and editable syntax from the same file bytes.
struct Source<P: GlobalQuotaPatch> {
    desired: P::Values,
    document: DocumentMut,
    bom: bool,
    view: QuotaConfiguration<P::Key>,
}

impl<P: GlobalQuotaPatch> Source<P> {
    fn read(path: &Path) -> NGResult<Self> {
        let contents = FileContents::read(path)?;
        let text = contents.text()?;
        let desired = validated_settings::<P>(path, text)?;
        let document = text.parse::<DocumentMut>().map_err(|_| invalid_source())?;
        let defaults = P::defaults();
        let policy = P::TABLE_PATH
            .iter()
            .try_fold(document.as_item(), |item, key| item.get(key));
        let fields = P::Key::ALL
            .iter()
            .copied()
            .map(|key| {
                let catalog_value = policy.and_then(|table| table.get(key.as_str()));
                let persisted = catalog_value
                    .and_then(|item| {
                        item.as_integer()
                            .and_then(|value| u64::try_from(value).ok())
                            .or_else(|| item.as_str().and_then(|value| value.parse().ok()))
                    })
                    .map(QuotaAmount);
                let env_key = override_name(P::TABLE_PATH, key.as_str());
                let source = if env_key.is_some() {
                    SettingValueSource::Env
                } else if catalog_value.is_some() {
                    SettingValueSource::File
                } else {
                    SettingValueSource::Default
                };
                let (min, max) = key.bounds();
                QuotaField {
                    key,
                    unit: key.unit(),
                    effect_mode: key.effect(),
                    min,
                    max,
                    default: key.configured(&defaults),
                    persisted,
                    file_value_present: catalog_value.is_some(),
                    desired: key.configured(&desired),
                    source,
                    writable: contents.writable && env_key.is_none(),
                    env_key,
                }
            })
            .collect();
        Ok(Self {
            desired,
            document,
            bom: contents
                .bytes
                .as_deref()
                .is_some_and(|bytes| bytes.starts_with(BOM)),
            view: QuotaConfiguration {
                source_hash: contents.hash(),
                fields,
            },
        })
    }

    fn draft(mut self, path: &Path, expected_hash: Option<&str>, patch: P) -> NGResult<Draft<P>> {
        if self.view.source_hash.as_deref() != expected_hash {
            return Err(source_changed());
        }
        let desired = patch.desired(self.desired)?;
        let mut edits = patch.entries().peekable();
        if edits.peek().is_none() {
            return Err(NGError::ConfigurationError(
                "Select at least one resource quota field".into(),
            ));
        }
        for (key, value) in edits {
            let field = self
                .view
                .fields
                .iter()
                .find(|field| field.key == key)
                .ok_or_else(invalid_source)?;
            if let Some(env) = &field.env_key {
                return Err(NGError::ConfigurationConflict(format!(
                    "Resource quota field {} is controlled by {env}",
                    key.as_str()
                )));
            }
            if !field.writable {
                return Err(unsupported_source());
            }
            set_integer(&mut self.document, P::TABLE_PATH, key.as_str(), value)?;
        }
        if P::PRESERVE_ABSENT_TABLE_PROFILE
            && self
                .view
                .fields
                .iter()
                .all(|field| !field.file_value_present)
        {
            for field in self
                .view
                .fields
                .iter()
                .filter(|field| field.env_key.is_none())
            {
                set_integer(
                    &mut self.document,
                    P::TABLE_PATH,
                    field.key.as_str(),
                    field.key.configured(&desired),
                )?;
            }
        }
        let rendered = self.document.to_string();
        if validated_settings::<P>(path, &rendered)? != desired {
            return Err(source_changed());
        }
        let mut bytes = Vec::with_capacity(rendered.len() + if self.bom { BOM.len() } else { 0 });
        if self.bom {
            bytes.extend_from_slice(BOM);
        }
        bytes.extend_from_slice(rendered.as_bytes());
        if bytes.len() as u64 > MAX_CONFIG_BYTES {
            return Err(unsupported_source());
        }
        Ok(Draft {
            before_hash: self.view.source_hash,
            after_hash: sha256_hex(&bytes),
            bytes,
            current: self.desired,
            desired,
        })
    }
}

/// Fully validated bytes and effective policy, retained until commit or rejection.
struct Draft<P: GlobalQuotaPatch> {
    before_hash: Option<String>,
    after_hash: String,
    bytes: Vec<u8>,
    current: P::Values,
    desired: P::Values,
}

fn set_integer(
    document: &mut DocumentMut,
    table_path: &[&str],
    field: &str,
    amount: QuotaAmount,
) -> NGResult<()> {
    let value = i64::try_from(amount.0).map_err(|_| invalid_source())?;
    let mut table: &mut dyn TableLike = document.as_table_mut();
    for &segment in table_path {
        if !table.contains_key(segment) {
            table.insert(segment, Item::Table(Table::new()));
        }
        table = table
            .get_mut(segment)
            .and_then(Item::as_table_like_mut)
            .ok_or_else(invalid_source)?;
    }
    if let Some(Item::Value(old)) = table.get(field) {
        if old.as_integer() == Some(value) {
            return Ok(());
        }
        let mut replacement = Formatted::new(value);
        *replacement.decor_mut() = old.decor().clone();
        table.insert(field, Item::Value(Value::Integer(replacement)));
    } else {
        table.insert(field, toml_edit::value(value));
    }
    Ok(())
}

fn validated_settings<P: GlobalQuotaPatch>(path: &Path, text: &str) -> NGResult<P::Values> {
    // Configuration parser errors can carry credentials from unrelated settings.
    Settings::from_toml(path.to_owned(), text)
        .map(|settings| P::values(&settings))
        .map_err(|_| invalid_source())
}

fn override_name(table: &[&str], key: &str) -> Option<String> {
    let candidate = iter::once(ENV_PREFIX)
        .chain(table.iter().copied())
        .chain(iter::once(key))
        .collect::<Vec<_>>()
        .join(ENV_SEPARATOR);
    // The existing configuration loader folds environment names to lowercase.
    env::vars_os().find_map(|(variable, _)| {
        let variable = variable.into_string().ok()?;
        variable
            .eq_ignore_ascii_case(&candidate)
            .then_some(variable)
    })
}

fn lock_writer(file: &Path) -> NGResult<File> {
    let mut name = file.as_os_str().to_owned();
    name.push(".resource-quota.lock");
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    options
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = options
        .open(name)
        .map_err(|error| config_io("open configuration writer", error))?;
    let metadata = file
        .metadata()
        .map_err(|error| config_io("inspect configuration writer", error))?;
    if !metadata.is_file() || !single_link(&metadata) {
        return Err(unsupported_source());
    }
    file.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => {
            NGError::ConfigurationConflict("Configuration writer is busy".into())
        }
        TryLockError::Error(error) => config_io("lock configuration writer", error),
    })?;
    Ok(file)
}

fn open_regular(path: &Path) -> NGResult<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let file = options
        .open(path)
        .map_err(|error| config_io("open configuration source", error))?;
    let metadata = file
        .metadata()
        .map_err(|error| config_io("inspect configuration source", error))?;
    if !metadata.is_file() || metadata.len() > MAX_CONFIG_BYTES {
        return Err(unsupported_source());
    }
    Ok(file)
}

fn read_file(file: &File) -> NGResult<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| config_io("read configuration source", error))?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(unsupported_source());
    }
    Ok(bytes)
}

fn sync_source(file: &Path, directory: &Path, expected_hash: &str) -> NGResult<()> {
    let before = fs::symlink_metadata(file)
        .map_err(|error| config_io("inspect committed configuration", error))?;
    if !before.is_file() || !single_link(&before) {
        return Err(source_changed());
    }
    let published = open_regular(file)?;
    if sha256_hex(&read_file(&published)?) != expected_hash {
        return Err(source_changed());
    }
    published
        .sync_all()
        .and_then(|()| File::open(directory)?.sync_all())
        .map_err(|error| config_io("sync committed configuration", error))?;
    if FileContents::read(file)?.hash().as_deref() != Some(expected_hash) {
        return Err(source_changed());
    }
    Ok(())
}

fn single_link(_metadata: &Metadata) -> bool {
    #[cfg(unix)]
    return _metadata.nlink() == 1;
    #[cfg(not(unix))]
    true
}

fn source_changed() -> NGError {
    NGError::ConfigurationConflict("The startup configuration fingerprint changed".into())
}

fn unsupported_source() -> NGError {
    NGError::ConfigurationError(
        "The startup configuration cannot be managed as writable TOML".into(),
    )
}

fn invalid_source() -> NGError {
    NGError::ConfigurationError("The startup configuration failed validation".into())
}

fn config_io(operation: &'static str, error: IoError) -> NGError {
    // Never include TOML contents or deployment paths in a public diagnostic.
    NGError::Error(format!("Failed to {operation}: {}", error.kind()))
}

#[cfg(test)]
#[path = "../../../tests/unit/settings/resource_quotas.rs"]
mod tests;
