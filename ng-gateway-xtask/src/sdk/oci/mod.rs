//! Validate OCI descriptor paths, sizes, platform selection and original content digests.
use self::descriptor::{Configuration, Descriptor, Index, LayoutIndex, Manifest};
use super::contract::SdkVersion;
use crate::{
    build_artifacts::is_sha256,
    package::{native::Target, version::GatewayVersion},
    verify::{abi::digest, evidence::decode},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use flate2::read::MultiGzDecoder;
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};
use tar::{Archive, Builder, Header};

pub(super) mod descriptor;

pub(super) const DESCRIPTOR: u64 = 8 * 1024 * 1024;
pub(super) const MAXIMUM: u64 = 8 * 1024 * 1024 * 1024;
pub(super) const INDEX: &str = "application/vnd.oci.image.index.v1+json";
pub(super) const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
pub(super) const CONFIG: &str = "application/vnd.oci.image.config.v1+json";
pub(super) const LAYER: &str = "application/vnd.oci.image.layer.v1.tar+gzip";

struct Blob {
    offset: u64,
    size: u64,
}

pub(crate) struct Layout {
    path: PathBuf,
    archive: File,
    checksum: String,
    blobs: BTreeMap<String, Blob>,
    root: Descriptor,
}

/// A validated image always has an exact executable configuration and ordered rootfs layers.
pub(crate) struct Image {
    pub(crate) manifest: String,
    pub(crate) config: String,
    pub(crate) configuration: Configuration,
    pub(crate) layers: Vec<String>,
}

/// The two runnable SDK images must describe the same release and checkout.
pub(super) struct Release<'a> {
    pub(super) version: &'a SdkVersion,
    pub(super) commit: &'a str,
    pub(super) ui: &'a str,
}

impl Release<'_> {
    pub(super) fn labels(&self, target: Target, config: &Configuration) -> AnyhowResult<()> {
        let platform = target.platform()?;
        let labels = &config.config.labels;
        ensure!(
            config.architecture == target.architecture()?,
            "Different Linux configuration"
        );
        ensure!(
            !labels.contains_key("com.ng-gateway.development"),
            "{platform} development image cannot qualify a release"
        );
        ensure!(
            labels
                .get("org.opencontainers.image.revision")
                .map(String::as_str)
                == Some(self.commit),
            "{platform} revision mismatch"
        );
        ensure!(
            labels
                .get("org.opencontainers.image.version")
                .map(String::as_str)
                == Some(self.version.as_str()),
            "{platform} wrong version"
        );
        ensure!(
            labels.get("com.ng-gateway.ui.gitlink").map(String::as_str) == Some(self.ui),
            "{platform} UI gitlink mismatch"
        );
        ensure!(
            config
                .config
                .invokes(&["./bin/ng-gateway-bin", "--config", "/app/gateway.toml"]),
            "{platform} different SDK reference entry point"
        );
        Ok(())
    }
}

pub(super) fn sha(digest: &str) -> AnyhowResult<&str> {
    digest
        .strip_prefix("sha256:")
        .filter(|s| is_sha256(s))
        .context("Invalid OCI SHA-256")
}

/// Check the original JSON bytes before parsing. Reserializing a document changes its OCI identity.
fn document<T: DeserializeOwned>(text: &str, id: &str) -> AnyhowResult<T> {
    ensure!(
        (1..=DESCRIPTOR).contains(&(text.len() as u64))
            && sha(id)? == super::compilation::checksum(text),
        "Different OCI metadata"
    );
    decode(text.as_bytes())
}

impl Image {
    /// Validate the independent runtime launch contract against the product version.
    pub(crate) fn runtime(&self, version: &GatewayVersion) -> AnyhowResult<()> {
        let launch = &self.configuration.config;
        ensure!(
            launch.invokes(&["./ng-gateway-bin"])
                && launch.labels.get("org.opencontainers.image.version")
                    == Some(&version.to_string()),
            "Unexpected runtime entry point or product version"
        );
        Ok(())
    }

    /// Reconstruct the selected object from the original exporter documents.
    pub(crate) fn replay(
        root: &str,
        index: Option<&str>,
        manifest: &str,
        config: &str,
        target: Target,
    ) -> AnyhowResult<Self> {
        let key = if let Some(raw) = index {
            let index = Index::read(raw, root)?;
            ensure!(
                index.manifests.len() == 1,
                "Unexpected members in a single-platform runtime export"
            );
            let descriptor = index
                .select(&[target])?
                .remove(&target)
                .context("No selected runtime")?;
            descriptor.check(MANIFEST, manifest.len() as u64)?;
            descriptor.digest.clone()
        } else {
            root.to_owned()
        };
        let item = Manifest::read(manifest, &key)?;
        let configuration = item.runtime(config, target)?;
        Ok(Self {
            manifest: key,
            config: item.config.digest,
            configuration,
            layers: item.layers.into_iter().map(|row| row.digest).collect(),
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LayoutVersion {
    image_layout_version: String,
}

fn metadata<T: DeserializeOwned>(source: impl Read, size: u64) -> AnyhowResult<T> {
    ensure!((1..=DESCRIPTOR).contains(&size), "Oversized OCI descriptor");
    let mut data = Vec::with_capacity(size as usize);
    source.take(size + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 == size, "Truncated OCI descriptor");
    decode(data.as_slice())
}
impl Layout {
    pub(crate) fn open(path: &Path) -> AnyhowResult<Self> {
        ensure!(
            path.is_file()
                && path.canonicalize()? == path
                && (1..=MAXIMUM).contains(&path.metadata()?.len()),
            "Invalid OCI archive path or size"
        );
        let checksum = digest(path)?;
        let mut seen = BTreeSet::new();
        let mut blobs = BTreeMap::new();
        let mut root = None;
        let mut layout: Option<LayoutVersion> = None;
        let mut archive = Archive::new(File::open(path)?);
        for item in archive.entries()?.raw(true) {
            let mut entry = item?;
            let name = std::str::from_utf8(&entry.path_bytes())?.to_owned();
            ensure!(
                seen.len() < 4096 && seen.insert(name.clone()) && entry.link_name_bytes().is_none(),
                "Repeated or linked OCI entry"
            );
            let kind = entry.header().entry_type();
            if kind.is_dir() {
                ensure!(
                    matches!(name.trim_end_matches('/'), "blobs" | "blobs/sha256"),
                    "Unexpected OCI directory {name}"
                );
                continue;
            }
            let size = entry.size();
            ensure!(
                kind.is_file() && size <= MAXIMUM,
                "Invalid OCI archive member"
            );
            match name.as_str() {
                "index.json" => root = Some(metadata(entry, size)?),
                "oci-layout" => layout = Some(metadata(entry, size)?),
                "manifest.json" => {
                    metadata::<Value>(entry, size)?;
                }
                _ => {
                    let expected = name
                        .strip_prefix("blobs/sha256/")
                        .filter(|v| is_sha256(v))
                        .context("Unexpected OCI blob path")?;
                    let offset = entry.raw_file_position();
                    let mut hash = Sha256::new();
                    let mut buffer = vec![0; 128 * 1024];
                    let mut consumed = 0;
                    loop {
                        let n = entry.read(&mut buffer)?;
                        if n == 0 {
                            break;
                        }
                        hash.update(&buffer[..n]);
                        consumed += n as u64;
                    }
                    ensure!(
                        consumed == size && hex::encode(hash.finalize()) == expected,
                        "OCI blob differs from {expected}"
                    );
                    blobs.insert(format!("sha256:{expected}"), Blob { offset, size });
                }
            }
        }
        let mut file = archive.into_inner();
        let mut trailer = Vec::new();
        (&mut file)
            .take(1024 * 1024 + 1)
            .read_to_end(&mut trailer)?;
        ensure!(
            (512..=1024 * 1024).contains(&trailer.len())
                && trailer.len().is_multiple_of(512)
                && trailer.iter().all(|&value| value == 0),
            "Invalid OCI tar trailer"
        );
        let root: LayoutIndex = root.context("Missing root OCI index")?;
        ensure!(
            layout.is_some_and(|value| value.image_layout_version == "1.0.0")
                && root.schema_version == 2
                && !blobs.is_empty()
                && digest(path)? == checksum,
            "Missing OCI layout or changed archive"
        );
        let [root] = root.manifests;
        Ok(Self {
            path: path.to_owned(),
            archive: file,
            checksum,
            blobs,
            root,
        })
    }

    fn resolve(&self, row: &Descriptor, mime: &str) -> AnyhowResult<()> {
        let blob = self.blobs.get(&row.digest).context("Missing OCI member")?;
        row.check(mime, blob.size)
    }

    /// Keep just the authenticated JSON descriptors for portable CI reinspection.
    pub(crate) fn document(&mut self, key: &str) -> AnyhowResult<String> {
        let member = self.blobs.get(key).context("Missing OCI metadata")?;
        ensure!(
            (1..=DESCRIPTOR).contains(&member.size),
            "Unbounded OCI metadata"
        );
        self.archive.seek(SeekFrom::Start(member.offset))?;
        let mut text = String::new();
        (&mut self.archive)
            .take(member.size)
            .read_to_string(&mut text)?;
        ensure!(
            text.len() as u64 == member.size && sha(key)? == super::compilation::checksum(&text),
            "OCI metadata changed"
        );
        Ok(text)
    }

    /// Only input selected by the outer OCI layout may supply a platform.
    pub(crate) fn images(
        &mut self,
        index: &str,
        targets: &[Target],
    ) -> AnyhowResult<BTreeMap<Target, Image>> {
        ensure!(
            self.root.digest == index && !targets.is_empty(),
            "OCI root digest differs from build metadata"
        );
        let mut selected = BTreeMap::new();
        if self.root.media_type == INDEX {
            self.resolve(&self.root, INDEX)?;
            let nested = Index::read(&self.document(index)?, index)?;
            for entry in &nested.manifests {
                self.resolve(entry, MANIFEST)?;
            }
            for (target, entry) in nested.select(targets)? {
                selected.insert(target, self.load(&entry.digest, target)?);
            }
        } else {
            let [target] = targets else {
                anyhow::bail!("Expected a platform index")
            };
            self.resolve(&self.root, MANIFEST)?;
            self.root.direct(*target)?;
            selected.insert(*target, self.load(index, *target)?);
        }
        self.rootfs(&selected)?;
        Ok(selected)
    }

    fn load(&mut self, identity: &str, target: Target) -> AnyhowResult<Image> {
        let manifest = Manifest::read(&self.document(identity)?, identity)?;
        self.resolve(&manifest.config, CONFIG)?;
        for layer in &manifest.layers {
            self.resolve(layer, LAYER)?;
        }
        let configuration = manifest.runtime(&self.document(&manifest.config.digest)?, target)?;
        Ok(Image {
            manifest: identity.to_owned(),
            config: manifest.config.digest,
            configuration,
            layers: manifest
                .layers
                .into_iter()
                .map(|layer| layer.digest)
                .collect(),
        })
    }

    /// OCI diff IDs cover the decompressed tar stream, not its transport encoding.
    /// Read a shared layer once and never extract a layer member to the host.
    fn rootfs(&mut self, images: &BTreeMap<Target, Image>) -> AnyhowResult<()> {
        let mut observed = BTreeMap::<&str, String>::new();
        let mut expanded = 0u64;
        let mut buffer = vec![0; 128 * 1024];
        for image in images.values() {
            let selected = &image.configuration.rootfs.diff_ids;
            for (layer, expected) in image.layers.iter().zip(selected) {
                if !observed.contains_key(layer.as_str()) {
                    let blob = self
                        .blobs
                        .get(layer)
                        .context("Missing selected root filesystem layer")?;
                    self.archive.seek(SeekFrom::Start(blob.offset))?;
                    let mut decoded = MultiGzDecoder::new((&mut self.archive).take(blob.size));
                    let mut sha = Sha256::new();
                    let before = expanded;
                    loop {
                        let bytes = decoded.read(&mut buffer)?;
                        if bytes == 0 {
                            break;
                        }
                        expanded = expanded
                            .checked_add(bytes as u64)
                            .context("Layer expansion overflow")?;
                        ensure!(
                            expanded <= MAXIMUM,
                            "Expanded OCI filesystem exceeds its budget"
                        );
                        sha.update(&buffer[..bytes]);
                    }
                    ensure!(
                        expanded > before && decoded.into_inner().limit() == 0,
                        "Missing or incomplete layer stream"
                    );
                    observed.insert(layer, format!("sha256:{}", hex::encode(sha.finalize())));
                }
                ensure!(
                    observed.get(layer.as_str()) == Some(expected),
                    "Uncompressed rootfs identity differs from the selected layer {layer}"
                );
            }
        }
        ensure!(
            digest(&self.path)? == self.checksum,
            "Original OCI bytes changed during review"
        );
        Ok(())
    }

    /// A Docker load manifest only names byte-identical members already authenticated above.
    pub(crate) fn docker_archive(
        &mut self,
        image: &Image,
        tag: &str,
        output: &Path,
    ) -> AnyhowResult<()> {
        ensure!(
            tag.starts_with("ng-qualification-")
                && tag
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-:".contains(&b)),
            "Unexpected local image name"
        );
        let config = format!("{}.json", sha(&image.config)?);
        let layers = image
            .layers
            .iter()
            .map(|id| Ok(format!("{}.tar.gz", sha(id)?)))
            .collect::<AnyhowResult<Vec<_>>>()?;
        let info =
            serde_json::to_vec(&json!([{"Config":config,"RepoTags":[tag],"Layers":layers}]))?;
        let mut tar = Builder::new(File::create_new(output)?);
        let mut head = Header::new_gnu();
        head.set_mode(0o600);
        head.set_size(info.len() as u64);
        head.set_cksum();
        tar.append_data(&mut head, "manifest.json", info.as_slice())?;
        let mut written = BTreeSet::new();
        for (filename, id) in
            std::iter::once((&config, &image.config)).chain(layers.iter().zip(&image.layers))
        {
            if !written.insert(id) {
                continue;
            }
            let blob = self.blobs.get(id).context("Missing image member")?;
            self.archive.seek(SeekFrom::Start(blob.offset))?;
            let mut head = Header::new_gnu();
            head.set_mode(0o600);
            head.set_size(blob.size);
            head.set_cksum();
            tar.append_data(&mut head, filename, (&mut self.archive).take(blob.size))?;
        }
        tar.into_inner()?.sync_all()?;
        ensure!(
            digest(&self.path)? == self.checksum,
            "OCI input changed while staging the local image"
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/sdk_images.rs"]
mod tests;
