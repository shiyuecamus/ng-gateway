//! Read OCI documents only after authenticating the exact exporter or registry bytes.
//! Platform identity is required on every child of an index. An outer OCI layout may
//! instead point directly to one image, with the target confirmed by its configuration.
use super::{document, sha, CONFIG, DESCRIPTOR, INDEX, LAYER, MANIFEST, MAXIMUM};
use crate::package::native::Target;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{de::Error as SerdeError, Deserialize, Deserializer};
use std::collections::{BTreeMap, BTreeSet};

fn external<'de, D: Deserializer<'de>>(_: D) -> Result<(), D::Error> {
    Err(D::Error::custom(
        "Unsupported external, inline or artifact descriptor",
    ))
}

#[derive(Deserialize)]
struct Platform {
    os: String,
    architecture: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::sdk) struct Descriptor {
    pub(in crate::sdk) media_type: String,
    pub(in crate::sdk) digest: String,
    pub(in crate::sdk) size: u64,
    platform: Option<Platform>,
    #[serde(default)]
    annotations: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "external", rename = "urls")]
    _urls: (),
    #[serde(default, deserialize_with = "external", rename = "data")]
    _data: (),
    #[serde(default, deserialize_with = "external", rename = "artifactType")]
    _artifact: (),
}

impl Descriptor {
    pub(in crate::sdk) fn check(&self, expected: &str, bytes: u64) -> AnyhowResult<()> {
        sha(&self.digest)?;
        let limit = if expected == LAYER {
            MAXIMUM
        } else {
            DESCRIPTOR
        };
        ensure!(
            self.media_type == expected && self.size == bytes && (1..=limit).contains(&bytes),
            "Invalid OCI descriptor type or size for {}",
            self.digest
        );
        Ok(())
    }

    fn matches(&self, target: Target) -> bool {
        self.platform.as_ref().is_some_and(|p| {
            p.os == "linux" && p.architecture == target.package_arch() && target.linux()
        })
    }

    pub(in crate::sdk) fn runtime(&self, target: Target) -> AnyhowResult<()> {
        ensure!(
            self.matches(target) && self.attestation()?.is_none(),
            "Unmatched Linux image platform"
        );
        Ok(())
    }

    pub(in crate::sdk) fn attestation(&self) -> AnyhowResult<Option<&str>> {
        match (
            self.annotations
                .get("vnd.docker.reference.type")
                .map(String::as_str),
            self.annotations.get("vnd.docker.reference.digest"),
        ) {
            (None, None) => Ok(None),
            (Some("attestation-manifest"), Some(id)) => {
                ensure!(
                    self.platform
                        .as_ref()
                        .is_some_and(|p| p.os == "unknown" && p.architecture == "unknown"),
                    "An attestation cannot establish a runnable platform"
                );
                sha(id)?;
                Ok(Some(id))
            }
            _ => anyhow::bail!("Unrecognized OCI reference role"),
        }
    }

    pub(in crate::sdk) fn direct(&self, target: Target) -> AnyhowResult<()> {
        ensure!(
            self.platform.is_none() || self.matches(target),
            "Wrong direct image target"
        );
        ensure!(self.attestation()?.is_none(), "Expected a runnable image");
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct LayoutIndex {
    pub(super) schema_version: u32,
    pub(super) manifests: [Descriptor; 1],
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::sdk) struct Index {
    media_type: String,
    schema_version: u32,
    pub(in crate::sdk) manifests: Vec<Descriptor>,
}

impl Index {
    pub(in crate::sdk) fn read(raw: &str, key: &str) -> AnyhowResult<Self> {
        let index: Self = document(raw, key)?;
        ensure!(
            index.schema_version == 2 && index.media_type == INDEX && !index.manifests.is_empty(),
            "Invalid OCI platform index"
        );
        Ok(index)
    }

    /// A pinned compiler index may also advertise platforms outside this SDK release.
    pub(in crate::sdk) fn compiler(&self, target: Target) -> AnyhowResult<&Descriptor> {
        let mut entries = self.manifests.iter().filter(|item| item.matches(target));
        let item = entries.next().context("Missing compiler platform")?;
        ensure!(entries.next().is_none(), "Duplicate compiler platform");
        item.runtime(target)?;
        item.check(MANIFEST, item.size)?;
        Ok(item)
    }

    /// The release index is closed. Attestations must refer to a selected runtime.
    pub(in crate::sdk) fn select(
        &self,
        targets: &[Target],
    ) -> AnyhowResult<BTreeMap<Target, &Descriptor>> {
        let mut selected = BTreeMap::new();
        let mut identities = BTreeSet::new();
        let mut associated = Vec::new();
        for entry in &self.manifests {
            entry.check(MANIFEST, entry.size)?;
            ensure!(identities.insert(&entry.digest), "Repeated OCI descriptor");
            if let Some(subject) = entry.attestation()? {
                associated.push(subject);
                continue;
            }
            let target = targets
                .iter()
                .find(|&&t| entry.matches(t))
                .context("Unregistered OCI target")?;
            ensure!(
                selected.insert(*target, entry).is_none(),
                "Duplicate SDK platform"
            );
        }
        ensure!(
            selected.len() == targets.len()
                && !targets.is_empty()
                && associated
                    .iter()
                    .all(|id| selected.values().any(|entry| entry.digest == *id)),
            "Missing OCI platform or unrelated attestation"
        );
        Ok(selected)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::sdk) struct Manifest {
    media_type: String,
    schema_version: u32,
    pub(in crate::sdk) config: Descriptor,
    pub(in crate::sdk) layers: Vec<Descriptor>,
}

impl Manifest {
    pub(in crate::sdk) fn read(raw: &str, key: &str) -> AnyhowResult<Self> {
        let manifest: Self = document(raw, key)?;
        ensure!(
            manifest.media_type == MANIFEST && manifest.schema_version == 2,
            "Invalid OCI image manifest"
        );
        manifest.config.check(CONFIG, manifest.config.size)?;
        Ok(manifest)
    }

    pub(in crate::sdk) fn runtime(
        &self,
        config: &str,
        target: Target,
    ) -> AnyhowResult<Configuration> {
        self.config.check(CONFIG, config.len() as u64)?;
        let data: Configuration = document(config, &self.config.digest)?;
        ensure!(
            data.os == "linux" && data.architecture == target.architecture()?,
            "Different Linux configuration"
        );
        ensure!(
            data.rootfs.kind == "layers"
                && (1..=128).contains(&self.layers.len())
                && self.layers.len() == data.rootfs.diff_ids.len(),
            "Missing or inconsistent root filesystem"
        );
        for (layer, diff) in self.layers.iter().zip(&data.rootfs.diff_ids) {
            layer.check(LAYER, layer.size)?;
            sha(diff)?;
        }
        Ok(data)
    }
}

#[derive(Deserialize)]
pub(crate) struct Configuration {
    os: String,
    pub(crate) architecture: String,
    pub(crate) config: Launch,
    pub(crate) rootfs: RootFs,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct Launch {
    pub(crate) labels: BTreeMap<String, String>,
    cmd: Vec<String>,
    working_dir: String,
    entrypoint: Option<Vec<String>>,
}

impl Launch {
    pub(crate) fn invokes(&self, command: &[&str]) -> bool {
        self.working_dir == "/app"
            && self.cmd == command
            && self.entrypoint.as_ref().is_none_or(Vec::is_empty)
    }
}

#[derive(Deserialize)]
pub(crate) struct RootFs {
    #[serde(rename = "type")]
    kind: String,
    pub(crate) diff_ids: Vec<String>,
}
