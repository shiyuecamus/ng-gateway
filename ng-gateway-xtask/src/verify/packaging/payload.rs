//! Audit the package consumer's bytes, independent of tar, nFPM and OCI metadata.
use super::Artifact;
use crate::{
    build_artifacts::{checksum, is_sha256, BuildManifest},
    package::{
        native::{ImageKind, Target},
        stage::Kind,
        version::GatewayVersion,
        xsd::{self, Manifest as XsdManifest},
    },
    sdk::contract::Contract,
    verify::{
        abi::digest,
        evidence::{bounded_bytes, decode},
        execution::RunContext,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Seek,
    os::unix::fs::MetadataExt,
    path::Path,
};

const LICENSE: &str = "5d4873884a890122a4b9b20ad56ac6f7da1d796a5bfcf04a427970ac96217626";
const BUILD: &str = "libexec/ng-plugin-build-manifest.json";
const PAYLOAD: &str = "libexec/ng-plugin-build-payload.sha256";
const VALIDATOR: &str = "libexec/xmllint";
const XSD_MANIFEST: &str = "libexec/xsd-validator-manifest.json";
const XSD_CHECKS: &str = "libexec/xsd-validator-payload.sha256";
const COPYRIGHT: &str = "libexec/libxml2-Copyright";
const BOOT: &str = "bin/ng-gateway-bin";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Member {
    pub(super) sha256: String,
    mode: u32,
    bytes: u64,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Payload {
    pub(super) files: BTreeMap<String, Member>,
    pub(super) build_manifest: String,
    validator_manifest: String,
    xsd: ValidatorRun,
}

/// The target probe is independent of the build machine's native or deferred check.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ValidatorRun {
    target: Target,
    sha256: String,
    version: String,
    valid: String,
    refused: String,
}

impl ValidatorRun {
    fn verify(&self, manifest: &XsdManifest, target: Target) -> AnyhowResult<()> {
        ensure!(
            manifest.version == "2.15.4"
                && manifest.target == target
                && manifest.source_sha256
                    == "98087fd181d9070724f3fbc65c7377db03038eb92bd882374daff44940138821"
                && manifest.license_sha256 == LICENSE,
            "Unapproved validator release, target, source or license"
        );
        ensure!(
            self.target == target
                && is_sha256(&self.sha256)
                && self.sha256 == manifest.binary_sha256
                && xsd::version_output(&self.version)
                && self.valid.trim() == "- validates"
                && self.refused.lines().last() == Some("- fails to validate")
                && self.refused.contains("unsignedShort"),
            "Missing or mismatched validator execution on {}",
            target.triple()
        );
        Ok(())
    }
}

/// The byte source for each installed auxiliary file is fixed, not discovered in the archive.
fn auxiliary(kind: Artifact) -> BTreeMap<String, (String, u32)> {
    let mut names = BTreeMap::new();
    let config = match kind {
        Artifact::Homebrew => "homebrew",
        Artifact::Deb | Artifact::Rpm => "linux",
        Artifact::Runtime => "docker",
    };
    names.insert(
        "gateway.toml".into(),
        (format!("deploy/{config}/resources/gateway.toml"), 0o644),
    );
    match kind {
        Artifact::Homebrew => {
            names.insert(
                "libexec/verify-builtin.sh".into(),
                (
                    "deploy/linux/scripts/runtime/verify-builtin.sh".into(),
                    0o755,
                ),
            );
        }
        Artifact::Deb | Artifact::Rpm => {
            for stem in [
                "ap-bootstrap",
                "ap-setup",
                "hostapd",
                "dnsmasq",
                "ap-auto",
                "first-boot",
                "installation",
                "",
            ] {
                let name = if stem.is_empty() {
                    "ng-gateway.service".to_owned()
                } else {
                    format!("ng-gateway-{stem}.service")
                };
                names.insert(
                    format!("systemd/{name}"),
                    (format!("deploy/linux/systemd/{name}"), 0o644),
                );
            }
            for stem in [
                "initialize-config",
                "verify-builtin",
                "init-network",
                "ap-setup",
                "ap-teardown",
                "ap-auto-provision",
                "first-boot-resize",
                "verify-image",
                "_common",
            ] {
                let directory = if stem == "_common" {
                    "shared"
                } else {
                    "runtime"
                };
                names.insert(
                    format!("scripts/{stem}.sh"),
                    (format!("deploy/linux/scripts/{directory}/{stem}.sh"), 0o755),
                );
            }
        }
        Artifact::Runtime => {}
    }
    names
}

fn collect(base: &Path, kind: Artifact) -> AnyhowResult<BTreeMap<String, Member>> {
    ensure!(
        base.is_dir() && base.canonicalize()? == base,
        "Redirected package root"
    );
    let mut files = BTreeMap::new();
    let mut dirs = vec![base.to_owned()];
    let mut paths = BTreeSet::new();
    while let Some(dir) = dirs.pop() {
        for item in fs::read_dir(dir)? {
            let item = item?;
            let path = item.path();
            let name = path
                .strip_prefix(base)?
                .to_str()
                .context("Invalid package path")?;
            ensure!(
                paths.len() < 256 && paths.insert(name.to_lowercase()),
                "Excessive or ambiguous package inventory"
            );
            let meta = path.symlink_metadata()?;
            if meta.is_dir() {
                ensure!(
                    matches!(
                        name,
                        "bin"
                            | "drivers"
                            | "drivers/builtin"
                            | "plugins"
                            | "plugins/builtin"
                            | "libexec"
                            | "scripts"
                            | "systemd"
                            | "data"
                            | "certs"
                            | "pki"
                            | "pki/own"
                            | "pki/private"
                            | "ui"
                    ),
                    "Unexpected package directory {name}"
                );
                if name == "ui" {
                    ensure!(kind == Artifact::Runtime, "Unexpected filesystem UI");
                } else {
                    dirs.push(path);
                }
                continue;
            }
            ensure!(
                meta.is_file()
                    && path.canonicalize()? == path
                    && meta.len() <= 512 * 1024 * 1024
                    && meta.nlink() == 1,
                "Unexpected package member {name}"
            );
            let key = if kind == Artifact::Runtime && name == "ng-gateway-bin" {
                BOOT
            } else {
                name
            };
            let member = Member {
                sha256: digest(&path)?,
                bytes: meta.len(),
                mode: meta.mode() & 0o7777,
            };
            ensure!(
                files.insert(key.to_owned(), member).is_none(),
                "Duplicate logical package member"
            );
        }
    }
    Ok(files)
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

impl Payload {
    pub(super) fn unchanged(&self, base: &Path, kind: Artifact) -> AnyhowResult<()> {
        ensure!(
            collect(base, kind)? == self.files,
            "Installation changed the package sources"
        );
        Ok(())
    }

    pub(super) fn inspect(
        root: &Path,
        base: &Path,
        kind: Artifact,
        target: Target,
        ui: &str,
        work: &Path,
        run: &RunContext,
    ) -> AnyhowResult<Self> {
        let files = collect(base, kind)?;
        let build_manifest = String::from_utf8(bounded_bytes(&base.join(BUILD), 65536)?)?;
        let validator_manifest = String::from_utf8(bounded_bytes(
            &base.join(XSD_MANIFEST),
            xsd::MANIFEST_LIMIT,
        )?)?;
        let build: BuildManifest = decode(build_manifest.as_bytes())?;
        let paths = Kind::Full.files(&build, target)?;
        for item in &build.artifacts {
            let relative = &paths[&item.filename];
            let host = relative == Path::new(BOOT);
            let binary = if kind == Artifact::Runtime && host {
                base.join("ng-gateway-bin")
            } else {
                base.join(relative)
            };
            let mut file = File::open(&binary)?;
            target.verify(
                &mut file,
                if host {
                    ImageKind::Program
                } else {
                    ImageKind::Library
                },
            )?;
            file.rewind()?;
            ensure!(
                checksum(&mut file, None, Some(&build.build_id))? == item.sha256,
                "Mismatched installed native image: {}",
                binary.display()
            );
        }
        xsd::validate(&base.join("libexec"), target)?;
        ensure!(target.native(), "Validator must execute on its target");
        fs::create_dir(work)?;
        let version = xsd::probe(run, work, &base.join(VALIDATOR))?;
        let xsd = ValidatorRun {
            target,
            sha256: digest(&base.join(VALIDATOR))?,
            version: version.trim().to_owned(),
            valid: fs::read_to_string(work.join("valid.stderr"))?,
            refused: fs::read_to_string(work.join("refused.stderr"))?,
        };
        ensure!(
            files == collect(base, kind)?,
            "Payload changed during inspection"
        );
        let result = Self {
            files,
            build_manifest,
            validator_manifest,
            xsd,
        };
        result.verify(root, kind, target, ui)?;
        Ok(result)
    }

    pub(super) fn verify(
        &self,
        root: &Path,
        kind: Artifact,
        target: Target,
        ui: &str,
    ) -> AnyhowResult<()> {
        let manifest: BuildManifest = decode(self.build_manifest.as_bytes())?;
        let select = manifest
            .package
            .as_ref()
            .context("Missing packaged build origin")?;
        let runtime = kind == Artifact::Runtime;
        ensure!(
            select.cargo_lock_sha256 == digest(&root.join("Cargo.lock"))?
                && select.ui_tree == ui
                && select.ui_embedded != runtime
                && select.target.as_deref() == (!runtime).then_some(target.triple())
                && select.gateway_version == GatewayVersion::declared(root)?
                && Contract::read(root)?.version == select.sdk_version,
            "Wrong build target, UI, SDK or lock"
        );
        let paths = Kind::Full.files(&manifest, target)?;
        let mut expected = BTreeMap::new();
        for item in &manifest.artifacts {
            let path = paths[&item.filename]
                .to_str()
                .context("Invalid product path")?
                .to_owned();
            expected.insert(path, (item.sha256.clone(), 0o755));
        }
        let body = expected
            .iter()
            .map(|(file, (sha, _))| format!("{sha}  {file}\n"))
            .collect::<String>();
        expected.insert(PAYLOAD.into(), (hash(body.as_bytes()), 0o644));
        expected.insert(BUILD.into(), (hash(self.build_manifest.as_bytes()), 0o644));
        for (name, (original, mode)) in auxiliary(kind) {
            expected.insert(name, (digest(&root.join(original))?, mode));
        }
        let validator = XsdManifest::packaged(self.validator_manifest.as_bytes(), target)?;
        self.xsd.verify(&validator, target)?;
        let binary = validator.binary_sha256;
        let metadata = hash(self.validator_manifest.as_bytes());
        let control=format!("{binary}  xmllint\n{LICENSE}  libxml2-Copyright\n{metadata}  xsd-validator-manifest.json\n");
        expected.insert(VALIDATOR.into(), (binary, 0o755));
        expected.insert(COPYRIGHT.into(), (LICENSE.to_owned(), 0o644));
        expected.insert(XSD_MANIFEST.into(), (metadata, 0o644));
        expected.insert(XSD_CHECKS.into(), (hash(control.as_bytes()), 0o644));
        ensure!(
            self.files.len() == expected.len(),
            "Unexpected packaged files"
        );
        for (name, (sha, mode)) in expected {
            ensure!(
                self.files
                    .get(&name)
                    .is_some_and(|f| f.sha256 == sha && f.mode == mode && f.bytes > 0),
                "Missing or changed package file {name}"
            );
        }
        ensure!(
            self.files
                .get(XSD_MANIFEST)
                .is_some_and(|file| file.bytes == self.validator_manifest.len() as u64)
                && self
                    .files
                    .get(BUILD)
                    .is_some_and(|file| file.bytes == self.build_manifest.len() as u64),
            "Incorrect packaged manifest size"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Target, ValidatorRun, XsdManifest};
    use crate::package::xsd::tests::approved_validator;
    use anyhow::Result as AnyhowResult;
    use serde_json::json;

    /// Even a build-side approval error must not rewrite the packaging policy.
    #[test]
    fn matching_build_and_probe_cannot_approve_another_source() -> AnyhowResult<()> {
        let target = Target::LinuxArm;
        let hash = "a".repeat(64);
        let original = approved_validator(target.triple(), &hash);
        let mut run = ValidatorRun {
            target,
            sha256: hash,
            version:
                "/installed/xmllint: using libxml version 21504\n   compiled with: Threads Schemas"
                    .into(),
            valid: "- validates\n".into(),
            refused: "Element 'sample': invalid xs:unsignedShort\n- fails to validate\n".into(),
        };
        let manifest = XsdManifest::packaged(&serde_json::to_vec(&original)?, target)?;
        run.verify(&manifest, target)?;
        for (key, value) in [
            ("version", json!("2.15.5")),
            ("source_sha256", json!("b".repeat(64))),
            ("license_sha256", json!("c".repeat(64))),
            ("binary_sha256", json!("d".repeat(64))),
            ("target", json!(Target::LinuxIntel)),
        ] {
            let mut changed = original.clone();
            changed[key] = value;
            let wrong: XsdManifest = serde_json::from_value(changed)?;
            assert!(run.verify(&wrong, target).is_err(), "{key}");
        }
        run.valid = "- never validates".into();
        assert!(run.verify(&manifest, target).is_err());
        Ok(())
    }
}
