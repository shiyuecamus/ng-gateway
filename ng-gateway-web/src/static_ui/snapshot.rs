//! Prepare complete immutable resources; no directory enumeration or request I/O.

use super::{
    error::UiError,
    preparation::{arc_bytes, UiControl},
    quota::{AssetInputs, PreparedAssets},
    UiService,
};
use actix_web::{
    http::header::{ContentEncoding, EntityTag, HeaderValue, HttpDate},
    web::Data,
};
use bytes::Bytes;
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
#[cfg(unix)]
use cap_std::fs::OpenOptionsExt;
use cap_std::{
    ambient_authority,
    fs::{Dir, File, OpenOptions},
};
use hashbrown::HashMap;
use memchr::memmem;
use ng_gateway_compression::{Compression, CompressionFailure};
use ng_gateway_domain::settings::WebUiMode;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::BackingOwner,
};
#[cfg(feature = "ui-embedded")]
use ng_gateway_ui_manifest::UiTreeAccumulator;
use ng_gateway_ui_manifest::{
    UiContentHash, UiManifestDecoder, UiManifestEntry, UiManifestLimits, UiTreeId,
    HEADER_LINE_BYTES, STORE_OWNER,
};
use sha2::{Digest, Sha256};
use std::{
    alloc::Layout,
    cell::Cell,
    fmt::Write as _,
    hash::RandomState,
    io::{BufRead, BufReader, Read},
    path::{Component, Path},
    str as std_str,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
#[cfg(feature = "ui-embedded")]
use std::{borrow::Cow, mem::size_of};

#[cfg(feature = "ui-embedded")]
#[derive(rust_embed::RustEmbed)]
#[folder = "$NG_EMBEDDED_UI_DIR"]
/// The verified UI tree embedded in this build.
pub(super) struct EmbeddedUi;

/// An independently validated complete HTTP representation.
pub(super) struct Representation {
    pub(super) body: Bytes,
    pub(super) tag: EntityTag,
    pub(super) etag: HeaderValue,
    pub(super) encoding: ContentEncoding,
    pub(super) boundary_suffix: u8,
}

pub(super) struct Asset {
    pub(super) identity: Representation,
    pub(super) coded: [Representation; 4],
    pub(super) modified: Option<HttpDate>,
    pub(super) modified_header: Option<HeaderValue>,
    pub(super) content_type: &'static str,
}

/// Construction failures destroy the actual map before releasing its charge.
struct StagedIndex {
    files: HashMap<Bytes, Asset, RandomState>,
    inputs: AssetInputs,
    lease: ByteLease,
}

pub(super) struct Index {
    pub(super) files: HashMap<Bytes, Asset, RandomState>,
    pub(super) tree: UiTreeId,
    pub(super) router_prefix: Box<str>,
    _lease: ByteLease,
}

/// Reserve the complete payload before allocation and retain credit through its last alias.
pub(super) fn copy_bytes(
    bytes: &[u8],
    budget: &ByteBudget,
    resource: &'static str,
) -> Result<Bytes, UiError> {
    if bytes.is_empty() {
        return Ok(Bytes::new());
    }
    let charge = bytes.len();
    let lease = budget.reserve(charge).ok_or(UiError::Capacity(resource))?;
    let mut data = Vec::new();
    data.try_reserve_exact(bytes.len())?;
    if data.capacity() != bytes.len() {
        return Err(UiError::Invalid("pinned Global Vec capacity"));
    }
    data.extend_from_slice(bytes);
    Ok(Bytes::from_owner(BackingOwner::new(
        data.into_boxed_slice(),
        lease,
    )))
}

/// Header formatting retains the complete reserved Vec capacity, including slack.
pub(super) struct HeaderBuffer {
    data: Vec<u8>,
    lease: ByteLease,
    limit: usize,
}
impl HeaderBuffer {
    pub(super) fn new(limit: usize, budget: &ByteBudget) -> Result<Self, UiError> {
        let charge = limit;
        let lease = budget
            .reserve(charge)
            .ok_or(UiError::Capacity("response metadata"))?;
        let mut data = Vec::new();
        data.try_reserve_exact(limit)?;
        if data.capacity() != limit {
            return Err(UiError::Invalid("pinned header capacity"));
        }
        Ok(Self { data, lease, limit })
    }
    pub(super) fn push(&mut self, bytes: &[u8]) -> Result<(), UiError> {
        if self
            .data
            .len()
            .checked_add(bytes.len())
            .filter(|n| *n <= self.limit)
            .is_none()
        {
            return Err(UiError::Capacity("response metadata bound"));
        }
        self.data.extend_from_slice(bytes);
        Ok(())
    }
    /// Seal the retained header without copying its admitted backing.
    pub(super) fn finish(self) -> Bytes {
        Bytes::from_owner(BackingOwner::new(self.data, self.lease))
    }
}

/// Pinned hashbrown0.17.1 supported-target bound, verified against allocation_size.
pub(super) fn table_bytes<T>(capacity: usize) -> Result<usize, UiError> {
    if capacity == 0 {
        return Ok(0);
    }
    let layout = Layout::new::<T>();
    let group = 16;
    let alignment = layout.align().max(group);
    let buckets = if capacity < 15 {
        let minimum = match layout.size() {
            0..=1 => 14,
            2..=3 => 7,
            _ => 3,
        };
        match capacity.max(minimum) {
            0..=3 => 4,
            4..=7 => 8,
            _ => 16,
        }
    } else {
        capacity
            .checked_mul(8)
            .and_then(|n| n.checked_div(7))
            .and_then(usize::checked_next_power_of_two)
            .ok_or(UiError::Overflow("index buckets"))?
    };
    let offset = layout
        .size()
        .checked_mul(buckets)
        .and_then(|n| n.checked_add(alignment - 1))
        .map(|n| n & !(alignment - 1))
        .ok_or(UiError::Overflow("index layout"))?;
    let bytes = offset
        .checked_add(buckets)
        .and_then(|n| n.checked_add(group))
        .ok_or(UiError::Overflow("index layout"))?;
    if bytes > isize::MAX as usize - (alignment - 1) {
        return Err(UiError::Overflow("index layout"));
    }
    Ok(bytes)
}

struct Job {
    control: Arc<UiControl>,
    deadline: Instant,
    started_at: Instant,
    work: Cell<u64>,
}
impl Job {
    fn checkpoint(&self) -> Result<(), UiError> {
        self.control.checkpoint(self.deadline)
    }
    fn work(&self, bytes: u64) -> Result<(), UiError> {
        self.checkpoint()?;
        let next = self
            .work
            .get()
            .checked_add(bytes)
            .filter(|n| *n <= self.control.limits().max_work_bytes)
            .ok_or(UiError::Capacity("preparation work"))?;
        self.work.set(next);
        Ok(())
    }
    fn reserve(&self, bytes: usize, resource: &'static str) -> Result<ByteLease, UiError> {
        self.checkpoint()?;
        let lease = self
            .control
            .budget
            .reserve(bytes)
            .ok_or(UiError::Capacity(resource))?;
        self.control
            .quota
            .observe_retained(self.control.budget.used_bytes());
        Ok(lease)
    }
    fn options() -> OpenOptions {
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        #[cfg(unix)]
        options.custom_flags(libc::O_NONBLOCK);
        options
    }
    fn root(&self, path: &Path) -> Result<Dir, UiError> {
        self.checkpoint()?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let name = path
            .file_name()
            .ok_or(UiError::Invalid("filesystem store root"))?;
        Dir::open_ambient_dir(parent, ambient_authority())
            .and_then(|p| p.open_dir_nofollow(name))
            .map_err(|source| UiError::Io {
                operation: "open capability store root",
                source,
            })
    }
    fn file(&self, root: &Dir, path: &Path) -> Result<File, UiError> {
        self.checkpoint()?;
        let mut current = root.try_clone().map_err(|source| UiError::Io {
            operation: "clone capability root",
            source,
        })?;
        let mut parts = path.components().peekable();
        while let Some(part) = parts.next() {
            let Component::Normal(name) = part else {
                return Err(UiError::Invalid("relative file path"));
            };
            if parts.peek().is_some() {
                current = current
                    .open_dir_nofollow(name)
                    .map_err(|source| UiError::Io {
                        operation: "open nofollow parent",
                        source,
                    })?;
            } else {
                let file = current
                    .open_with(name, &Self::options())
                    .map_err(|source| UiError::Io {
                        operation: "open nofollow file",
                        source,
                    })?;
                let metadata = file.metadata().map_err(|source| UiError::Io {
                    operation: "inspect opened file",
                    source,
                })?;
                if !metadata.is_file() {
                    return Err(UiError::Invalid("opened nonregular file"));
                }
                return Ok(file);
            }
        }
        Err(UiError::Invalid("empty file path"))
    }
    fn control<const N: usize>(&self, root: &Dir, path: &str) -> Result<([u8; N], usize), UiError> {
        let mut file = self.file(root, Path::new(path))?;
        let mut data = [0; N];
        let mut length = 0;
        while length < N {
            self.checkpoint()?;
            let read = file
                .read(&mut data[length..])
                .map_err(|source| UiError::Io {
                    operation: "read bounded control file",
                    source,
                })?;
            if read == 0 {
                break;
            }
            self.work(read as u64)?;
            length += read;
        }
        Ok((data, length))
    }
    fn index(&self, count: usize) -> Result<StagedIndex, UiError> {
        if count == 0 || count > self.control.limits().max_files {
            return Err(UiError::Capacity("file count"));
        }
        let table = table_bytes::<(Bytes, Asset)>(count)?;
        let fixed = arc_bytes::<Index>()?;
        let mut lease = self.reserve(
            fixed
                .checked_add(table)
                .ok_or(UiError::Overflow("index owner"))?,
            "resource index",
        )?;
        let mut files = HashMap::with_hasher(RandomState::new());
        files.try_reserve(count)?;
        let actual = files.allocation_size();
        if actual > table {
            return Err(UiError::Invalid("pinned hashbrown allocation envelope"));
        }
        if !lease.shrink_to(fixed + actual) {
            return Err(UiError::Invalid("index unused reservation"));
        }
        Ok(StagedIndex {
            files,
            inputs: AssetInputs::default(),
            lease,
        })
    }
    fn finish(
        &self,
        mut staged: StagedIndex,
        tree: UiTreeId,
        manifest_bytes: Option<u64>,
    ) -> Result<Data<UiService>, UiError> {
        self.checkpoint()?;
        let prefix = self
            .control
            .settings
            .web
            .router_prefix
            .trim_end_matches('/');
        if !staged.lease.grow(prefix.len()) {
            return Err(UiError::Capacity("UI router prefix"));
        }
        let router_prefix = Box::<str>::from(prefix);
        let service_lease = self.reserve(arc_bytes::<UiService>()?, "UI service owner")?;
        let index = Arc::new(Index {
            files: staged.files,
            tree,
            router_prefix,
            _lease: staged.lease,
        });
        self.checkpoint()?;
        let quota = &self.control.quota;
        quota.observe_retained(self.control.budget.used_bytes());
        quota
            .prepared
            .set(PreparedAssets {
                tree,
                files: index.files.len(),
                inputs: staged.inputs,
                manifest_bytes,
                work_bytes: self.work.get(),
                elapsed_ms: u64::try_from(self.started_at.elapsed().as_millis())
                    .unwrap_or(u64::MAX),
                preparation_peak: quota.retained_peak(),
            })
            .map_err(|_| UiError::Invalid("duplicate prepared UI quota metadata"))?;
        tracing::info!(ui_tree=%index.tree,assets=index.files.len(),"Immutable UI resource set verified before listener activation");
        Ok(Data::new(UiService {
            index,
            control: Arc::clone(&self.control),
            _lease: service_lease,
        }))
    }
    fn payload(
        &self,
        mut file: File,
        expected: UiManifestEntry<'_>,
        tree: UiTreeId,
        ordinal: u64,
    ) -> Result<(Bytes, SystemTime), UiError> {
        let before = file.metadata().map_err(|source| UiError::Io {
            operation: "inspect payload",
            source,
        })?;
        if before.len() != expected.bytes {
            return Err(UiError::Content {
                tree,
                record: ordinal,
            });
        }
        let length =
            usize::try_from(expected.bytes).map_err(|_| UiError::Overflow("payload length"))?;
        let charge = length;
        let lease = self.reserve(charge, "payload backing")?;
        let mut data = Vec::new();
        data.try_reserve_exact(length)?;
        if data.capacity() != length {
            return Err(UiError::Invalid("pinned payload capacity"));
        }
        let mut digest = Sha256::new();
        while data.len() < length {
            self.checkpoint()?;
            let start = data.len();
            let amount = (length - start).min(64 * 1024);
            Read::by_ref(&mut file)
                .take(amount as u64)
                .read_to_end(&mut data)
                .map_err(|source| UiError::Io {
                    operation: "read bounded payload",
                    source,
                })?;
            self.work((data.len() - start) as u64)?;
            if data.len() - start != amount || data.capacity() != length {
                return Err(UiError::Content {
                    tree,
                    record: ordinal,
                });
            }
            self.work(amount as u64)?;
            digest.update(&data[start..]);
        }
        self.checkpoint()?;
        let mut extra = [0];
        if file.read(&mut extra).map_err(|source| UiError::Io {
            operation: "check payload EOF",
            source,
        })? != 0
        {
            return Err(UiError::Content {
                tree,
                record: ordinal,
            });
        }
        let after = file.metadata().map_err(|source| UiError::Io {
            operation: "inspect final payload",
            source,
        })?;
        let before_time = before.modified().map_err(|source| UiError::Io {
            operation: "read payload time",
            source,
        })?;
        let after_time = after.modified().map_err(|source| UiError::Io {
            operation: "read final payload time",
            source,
        })?;
        if before.len() != after.len()
            || before_time != after_time
            || UiContentHash::from(<[u8; 32]>::from(digest.finalize())) != expected.sha256
        {
            return Err(UiError::Content {
                tree,
                record: ordinal,
            });
        }
        self.checkpoint()?;
        let bytes = if length == 0 {
            drop(lease);
            Bytes::new()
        } else {
            Bytes::from_owner(BackingOwner::new(data.into_boxed_slice(), lease))
        };
        Ok((bytes, before_time.into_std()))
    }
    fn filesystem(&self) -> Result<Data<UiService>, UiError> {
        let limits: UiManifestLimits = self.control.limits().into();
        let line_max = limits.entry_line_bytes()?.max(HEADER_LINE_BYTES);
        let workspace = limits
            .decode_workspace_bytes()?
            .checked_add(line_max + 1)
            .and_then(|n| n.checked_add(128 * 1024))
            .ok_or(UiError::Overflow("manifest workspace"))?;
        let _workspace = self.reserve(workspace, "manifest and path workspace")?;
        let root = self.root(
            &self
                .control
                .settings
                .paths()
                .resolve(&self.control.settings.web.ui.filesystem_root),
        )?;
        let (owner, count) = self.control::<{ STORE_OWNER.len() + 1 }>(&root, "OWNER")?;
        if &owner[..count] != STORE_OWNER {
            return Err(UiError::Invalid("V2 store ownership marker"));
        }
        let (pointer, count) = self.control::<66>(&root, "CURRENT")?;
        let raw =
            std_str::from_utf8(&pointer[..count]).map_err(|_| UiError::Invalid("CURRENT UTF8"))?;
        let tree: UiTreeId = raw.strip_suffix('\n').unwrap_or(raw).parse()?;
        let filename = format!("manifests/{tree}.jsonl");
        let file = self.file(&root, Path::new(&filename))?;
        let before = file.metadata().map_err(|source| UiError::Io {
            operation: "inspect manifest",
            source,
        })?;
        if before.len() > limits.max_manifest_bytes as u64 {
            return Err(UiError::Capacity("manifest bytes"));
        }
        let mut input = BufReader::with_capacity(64 * 1024, file);
        let mut line = Vec::new();
        line.try_reserve_exact(line_max + 1)?;
        self.line(&mut input, &mut line, HEADER_LINE_BYTES)?;
        let mut decoder = UiManifestDecoder::new(&line, tree, limits)?;
        let declared =
            usize::try_from(decoder.header().files).map_err(|_| UiError::Overflow("file count"))?;
        let mut index = self.index(declared)?;
        let object = root
            .open_dir_nofollow(format!("objects/{tree}"))
            .map_err(|source| UiError::Io {
                operation: "open original object",
                source,
            })?;
        for ordinal in 0..declared {
            self.line(&mut input, &mut line, limits.entry_line_bytes()?)?;
            let entry = decoder.entry(&line)?;
            let key = copy_bytes(
                entry.path.as_bytes(),
                &self.control.budget,
                "UI key backing",
            )?;
            let file = self.file(&object, Path::new(entry.path))?;
            let (body, modified) = self.payload(file, entry, tree, ordinal as u64)?;
            let asset = Asset::prepare(
                self,
                body,
                entry.sha256,
                Some(modified),
                entry.path,
                &mut index.lease,
            )?;
            if index.files.insert(key, asset).is_some() {
                return Err(UiError::Invalid("duplicate published key"));
            }
            index.inputs.record(entry.path, entry.bytes);
            self.control
                .quota
                .observe_retained(self.control.budget.used_bytes());
        }
        self.line(&mut input, &mut line, limits.entry_line_bytes()?)?;
        if !line.is_empty() {
            return Err(UiError::Invalid("trailing manifest record"));
        }
        if decoder.finish()?.id != tree {
            return Err(UiError::Invalid("final manifest identity"));
        }
        let after = input.get_ref().metadata().map_err(|source| UiError::Io {
            operation: "inspect final manifest",
            source,
        })?;
        if before.len() != after.len()
            || before.modified().map_err(|source| UiError::Io {
                operation: "read manifest time",
                source,
            })? != after.modified().map_err(|source| UiError::Io {
                operation: "read final manifest time",
                source,
            })?
        {
            return Err(UiError::Invalid("manifest changed during preparation"));
        }
        self.finish(index, tree, Some(before.len()))
    }
    fn line<R: BufRead>(
        &self,
        input: &mut R,
        line: &mut Vec<u8>,
        maximum: usize,
    ) -> Result<(), UiError> {
        self.checkpoint()?;
        line.clear();
        let limit = u64::try_from(
            maximum
                .checked_add(1)
                .ok_or(UiError::Overflow("line limit"))?,
        )
        .map_err(|_| UiError::Overflow("line limit"))?;
        Read::by_ref(input)
            .take(limit)
            .read_until(b'\n', line)
            .map_err(|source| UiError::Io {
                operation: "read bounded manifest line",
                source,
            })?;
        self.work(line.len() as u64)?;
        if line.len() > maximum {
            return Err(UiError::Capacity("manifest record bytes"));
        }
        self.work(line.len() as u64)?;
        Ok(())
    }
    #[cfg(feature = "ui-embedded")]
    fn embedded(&self) -> Result<Data<UiService>, UiError> {
        let limits: UiManifestLimits = self.control.limits().into();
        let raw = env!("NG_EMBEDDED_UI_TREE");
        if raw == "unavailable" {
            return Err(UiError::Invalid("embedded UI is unavailable"));
        }
        let tree: UiTreeId = raw.parse()?;
        let count = EmbeddedUi::iter().count();
        if count == 0 || count > limits.max_files {
            return Err(UiError::Capacity("embedded file count"));
        }
        let temporary = count
            .checked_mul(size_of::<&str>())
            .and_then(|n| n.checked_add(128 * 1024))
            .ok_or(UiError::Overflow("embedded workspace"))?;
        let _workspace = self.reserve(temporary, "embedded metadata workspace")?;
        let mut names = Vec::new();
        names.try_reserve_exact(count)?;
        let mut longest = 0;
        for path in EmbeddedUi::iter() {
            let Cow::Borrowed(path) = path else {
                return Err(UiError::Invalid("embedded path owns mutable storage"));
            };
            limits.validate_path(path)?;
            longest = longest.max(path.len());
            names.push(path);
        }
        let sort_work = count
            .checked_mul(8)
            .and_then(|n| n.checked_mul((count.ilog2() as usize) + 1))
            .and_then(|n| n.checked_mul(longest + 1))
            .ok_or(UiError::Overflow("embedded index work"))?;
        self.work(sort_work as u64)?;
        names.sort_unstable();
        let mut index = self.index(count)?;
        let mut identity = UiTreeAccumulator::default();
        let mut total = 0u64;
        for path in names {
            self.checkpoint()?;
            let image =
                EmbeddedUi::get(path).ok_or(UiError::Invalid("embedded descriptor disappeared"))?;
            let Cow::Borrowed(bytes) = image.data else {
                return Err(UiError::Invalid(
                    "embedded resource performed runtime read or decode",
                ));
            };
            if bytes.len() as u64 > limits.max_asset_bytes {
                return Err(UiError::Capacity("embedded asset bytes"));
            }
            total = total
                .checked_add(bytes.len() as u64)
                .filter(|n| *n <= limits.max_content_bytes)
                .ok_or(UiError::Capacity("embedded content bytes"))?;
            self.work(bytes.len() as u64)?;
            let digest = UiContentHash::from(<[u8; 32]>::from(Sha256::digest(bytes)));
            if digest.as_ref() != image.metadata.sha256_hash() {
                return Err(UiError::Invalid("embedded digest differs from image"));
            }
            identity.push(UiManifestEntry {
                path,
                bytes: bytes.len() as u64,
                sha256: digest,
            })?;
            let body = Bytes::from_static(bytes);
            let key = Bytes::from_static(path.as_bytes());
            let asset = Asset::prepare(self, body, digest, None, path, &mut index.lease)?;
            if index.files.insert(key, asset).is_some() {
                return Err(UiError::Invalid("duplicate embedded key"));
            }
            index.inputs.record(path, bytes.len() as u64);
            self.control
                .quota
                .observe_retained(self.control.budget.used_bytes());
        }
        if identity.finish().id != tree || !index.files.contains_key(b"index.html".as_slice()) {
            return Err(UiError::Invalid("embedded complete tree identity"));
        }
        self.finish(index, tree, None)
    }
    #[cfg(not(feature = "ui-embedded"))]
    fn embedded(&self) -> Result<Data<UiService>, UiError> {
        Err(UiError::Invalid("embedded UI requires ui-embedded feature"))
    }
}

pub(super) fn boundary(tag: &EntityTag, suffix: u8) -> [u8; 67] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut result = [0; 67];
    result[0] = b'n';
    result[1..65].copy_from_slice(tag.tag().as_bytes());
    result[65] = HEX[(suffix >> 4) as usize];
    result[66] = HEX[(suffix & 15) as usize];
    result
}

pub(super) fn load(control: Arc<UiControl>, deadline: Instant) -> Result<Data<UiService>, UiError> {
    let job = Job {
        control,
        deadline,
        started_at: Instant::now(),
        work: Cell::new(0),
    };
    match job.control.settings.web.ui.mode {
        WebUiMode::Embedded => job.embedded(),
        WebUiMode::Filesystem => job.filesystem(),
    }
}

impl Representation {
    fn new(
        job: &Job,
        body: Bytes,
        digest: UiContentHash,
        index: &mut ByteLease,
        encoding: ContentEncoding,
    ) -> Result<Self, UiError> {
        job.checkpoint()?;
        if !index.grow(64) {
            return Err(UiError::Capacity("typed entity tag"));
        }
        let mut text = String::new();
        text.try_reserve_exact(64)?;
        write!(&mut text, "{digest}").map_err(|_| UiError::Invalid("entity tag formatting"))?;
        if text.len() != 64 || text.capacity() != 64 {
            return Err(UiError::Invalid("pinned entity tag backing"));
        }
        let tag = EntityTag::new_strong(text);
        let mut raw = [b'"'; 66];
        raw[1..65].copy_from_slice(tag.tag().as_bytes());
        let etag =
            HeaderValue::from_maybe_shared(copy_bytes(&raw, &job.control.budget, "ETag backing")?)?;
        let mut suffix = 0;
        loop {
            job.work(body.len() as u64)?;
            let candidate = boundary(&tag, suffix);
            if memmem::find(&body, &candidate).is_none() {
                break;
            }
            suffix = suffix
                .checked_add(1)
                .ok_or(UiError::Capacity("multipart delimiter search"))?;
        }
        Ok(Self {
            body,
            tag,
            etag,
            encoding,
            boundary_suffix: suffix,
        })
    }
}

impl Asset {
    fn prepare(
        job: &Job,
        body: Bytes,
        digest: UiContentHash,
        modified: Option<SystemTime>,
        path: &str,
        index: &mut ByteLease,
    ) -> Result<Self, UiError> {
        let identity = Representation::new(job, body, digest, index, ContentEncoding::Identity)?;
        let mut encode = |compression: Compression| {
            let encoded = compression
                .encode(&identity.body, &job.control.budget, |bytes| {
                    job.work(bytes as u64)
                })
                .map_err(|error| match error {
                    CompressionFailure::Checkpoint(original) => original,
                    CompressionFailure::Encoding(error) => UiError::Compression(error),
                })?;
            job.work(encoded.as_ref().len() as u64)?;
            let digest = UiContentHash::from(<[u8; 32]>::from(Sha256::digest(encoded.as_ref())));
            job.work(encoded.as_ref().len() as u64)?;
            let bytes = copy_bytes(encoded.as_ref(), &job.control.budget, "coded UI backing")?;
            drop(encoded);
            let encoding = match compression {
                Compression::Brotli => ContentEncoding::Brotli,
                Compression::Zstd => ContentEncoding::Zstd,
                Compression::Gzip => ContentEncoding::Gzip,
                Compression::Deflate => ContentEncoding::Deflate,
            };
            Representation::new(job, bytes, digest, index, encoding)
        };
        let coded = [
            encode(Compression::Brotli)?,
            encode(Compression::Zstd)?,
            encode(Compression::Gzip)?,
            encode(Compression::Deflate)?,
        ];
        let modified = modified
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .filter(|time| time.as_secs() <= 253_402_300_799)
            .map(|time| HttpDate::from(UNIX_EPOCH + Duration::from_secs(time.as_secs())));
        let modified_header = if let Some(date) = modified {
            let text = date.to_string();
            Some(HeaderValue::from_maybe_shared(copy_bytes(
                text.as_bytes(),
                &job.control.budget,
                "Last-Modified backing",
            )?)?)
        } else {
            None
        };
        let guessed = mime_guess::from_path(path)
            .first_raw()
            .unwrap_or("application/octet-stream");
        let content_type = match guessed {
            "text/html" => "text/html; charset=utf-8",
            "text/css" => "text/css; charset=utf-8",
            "text/javascript" | "application/javascript" => "text/javascript; charset=utf-8",
            "application/json" => "application/json; charset=utf-8",
            "text/plain" => "text/plain; charset=utf-8",
            other => other,
        };
        Ok(Self {
            identity,
            coded,
            modified,
            modified_header,
            content_type,
        })
    }
}
