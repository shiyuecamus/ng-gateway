//! Product identity and its reversible projections onto the supported package channels.
use super::{native::Target, HOST};
use anyhow::{ensure, Context};
use semver::Version;
use serde::{de::Error as _, Deserialize, Deserializer, Serialize, Serializer};
use serde_saphyr::{from_slice_with_options, options, MergeKeyPolicy};
use std::{
    fmt::{self, Display, Formatter},
    fs,
    path::{Path, PathBuf},
    process::Command,
    str::FromStr,
};
use toml_edit::DocumentMut;

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: Version,
    manifest_path: PathBuf,
    targets: Vec<CargoTarget>,
}

#[derive(Deserialize)]
struct CargoTarget {
    name: String,
    kind: Vec<String>,
    src_path: PathBuf,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Chart {
    app_version: GatewayVersion,
}

/// Read the independently versioned SDK and check the current shared wire version.
pub(crate) fn sdk_version(root: &Path) -> anyhow::Result<Version> {
    let mut sdk = None;
    for name in [
        "ng-gateway-sdk",
        "ng-gateway-error",
        "ng-gateway-models",
        "ng-gateway-plugin-wire",
    ] {
        let file = root.join(name).join("Cargo.toml");
        ensure!(
            file.canonicalize()? == file,
            "Redirected SDK package {name}"
        );
        let manifest = fs::read_to_string(&file)?.parse::<DocumentMut>()?;
        let package = manifest.get("package").context("Missing SDK package")?;
        ensure!(
            package.get("name").and_then(|item| item.as_str()) == Some(name),
            "Incorrect SDK package {name}"
        );
        let version = package
            .get("version")
            .and_then(|v| v.as_str())
            .context("Missing explicit SDK version")?
            .parse::<Version>()?;
        if let Some(expected) = &sdk {
            ensure!(expected == &version, "SDK package version mismatch: {name}");
        } else {
            // The current plugin handshake carries only three unsigned 16-bit fields.
            ensure!(
                version.pre.is_empty()
                    && version.build.is_empty()
                    && [version.major, version.minor, version.patch]
                        .into_iter()
                        .all(|v| u16::try_from(v).is_ok()),
                "SDK {version} cannot be represented on the wire"
            );
            sdk = Some(version);
        }
    }
    sdk.context("Missing SDK version")
}

fn git(root: &Path, args: &[&str]) -> anyhow::Result<String> {
    let result = Command::new("git")
        .current_dir(root)
        .args(["--no-replace-objects", "--no-optional-locks"])
        .args(args)
        .output()?;
    ensure!(
        result.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(String::from_utf8(result.stdout)?)
}

/// A release identifier that preserves ordering across SemVer, DEB and RPM.
#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) struct GatewayVersion(Version);

impl FromStr for GatewayVersion {
    type Err = anyhow::Error;
    fn from_str(text: &str) -> anyhow::Result<Self> {
        let value = Version::parse(text).context("Invalid gateway SemVer")?;
        // SemVer compares mixed identifiers lexically, while dpkg and RPM
        // split digit runs. Keep the sequence number in its own component.
        let ordered = value.pre.is_empty()
            || value.pre.split_once('.').is_some_and(|(stage, ordinal)| {
                matches!(stage, "alpha" | "beta" | "rc")
                    && ordinal.bytes().all(|c| c.is_ascii_digit())
                    && ordinal.parse::<u64>().is_ok()
            });
        ensure!(
            value.build.is_empty() && ordered && text.len() <= 128,
            "Gateway version {text} needs a stable release or alpha.N, beta.N or rc.N without build metadata"
        );
        Ok(Self(value))
    }
}

impl Display for GatewayVersion {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl Serialize for GatewayVersion {
    fn serialize<S: Serializer>(&self, output: S) -> Result<S::Ok, S::Error> {
        output.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for GatewayVersion {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        String::deserialize(input)?
            .parse()
            .map_err(D::Error::custom)
    }
}

/// Machine-readable names consumed by the release scripts.
#[derive(Serialize)]
pub(super) struct Distribution<'a> {
    version: &'a GatewayVersion,
    git_tag: String,
    linux_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<Platform>,
}

#[derive(Serialize)]
struct Platform {
    triple: &'static str,
    architecture: &'static str,
    machine: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    homebrew: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    deb: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rpm: Option<String>,
}

impl GatewayVersion {
    /// Require the host binary to inherit its version from this workspace.
    pub(crate) fn declared(root: &Path) -> anyhow::Result<Self> {
        let manifest = root.join(HOST).join("Cargo.toml");
        ensure!(
            manifest.canonicalize()? == manifest,
            "Redirected gateway package"
        );
        let bin = fs::read_to_string(&manifest)?.parse::<DocumentMut>()?;
        let package = bin.get("package").context("Missing gateway package")?;
        ensure!(
            package.get("name").and_then(|s| s.as_str()) == Some(HOST)
                && package
                    .get("version")
                    .and_then(|v| v.get("workspace"))
                    .and_then(|v| v.as_bool())
                    == Some(true),
            "The gateway binary must inherit its workspace version"
        );
        let file = root.join("Cargo.toml");
        ensure!(file.canonicalize()? == file, "Redirected gateway workspace");
        let manifest = fs::read_to_string(file)?.parse::<DocumentMut>()?;
        manifest
            .get("workspace")
            .and_then(|w| w.get("package"))
            .and_then(|p| p.get("version"))
            .and_then(|v| v.as_str())
            .context("Missing gateway workspace version")?
            .parse()
    }

    /// Select by manifest, name and actual binary target in the same locked graph.
    pub(super) fn resolve(root: &Path) -> anyhow::Result<Self> {
        let before = Self::declared(root)?;
        let result = Command::new("cargo")
            .current_dir(root)
            .args(["metadata", "--locked", "--no-deps", "--format-version", "1"])
            .output()?;
        ensure!(
            result.status.success(),
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        let graph: Metadata = serde_json::from_slice(&result.stdout)?;
        let path = root.join(HOST).join("Cargo.toml");
        let mut matches = graph
            .packages
            .into_iter()
            .filter(|p| p.name == HOST || p.manifest_path == path);
        let package = matches.next().context("Missing declared gateway binary")?;
        ensure!(
            matches.next().is_none()
                && package.name == HOST
                && package.manifest_path == path
                && package
                    .targets
                    .iter()
                    .filter(|t| t.name == HOST
                        && t.kind == ["bin"]
                        && t.src_path == root.join(HOST).join("src/main.rs"))
                    .count()
                    == 1,
            "Ambiguous or redirected gateway executable"
        );
        let observed = Self(package.version);
        let chart: Chart = from_slice_with_options(
            &fs::read(root.join("deploy/helm/ng-gateway/Chart.yaml"))?,
            options! {merge_keys: MergeKeyPolicy::Error},
        )?;
        ensure!(
            chart.app_version == observed,
            "Helm appVersion {} differs from Cargo {observed}",
            chart.app_version
        );
        ensure!(
            observed == before && Self::declared(root)? == before,
            "Cargo selected {observed}, workspace declares {before}"
        );
        Ok(observed)
    }

    fn accepts_release(&self, tag: &str, history: &str) -> anyhow::Result<()> {
        ensure!(
            tag == format!("v{self}") && (self.0.major, self.0.minor, self.0.patch) != (0, 0, 0),
            "Expected a distributable tag v{self}, got {tag}"
        );
        for key in history.lines().filter(|old| *old != tag) {
            let Some(number) = key.strip_prefix('v') else {
                continue;
            };
            if let Ok(prior) = Version::parse(number) {
                ensure!(
                    self.0.cmp_precedence(&prior).is_gt(),
                    "Gateway {self} does not advance {key}"
                );
            }
        }
        Ok(())
    }

    /// A release event can only publish a version fully qualified by this checkout.
    pub(super) fn verify_tag(&self, root: &Path, tag: &str) -> anyhow::Result<()> {
        let history = git(root, &["tag", "--list", "v[0-9]*"])?;
        self.accepts_release(tag, &history)?;
        ensure!(
            git(root, &["rev-parse", "--is-shallow-repository"])?.trim() == "false",
            "Product version checks require the complete tag history"
        );
        let resolved = git(
            root,
            &[
                "rev-parse",
                "--verify",
                &format!("refs/tags/{tag}^{{commit}}"),
            ],
        )?;
        ensure!(
            resolved == git(root, &["rev-parse", "--verify", "HEAD^{commit}"])?
                && git(
                    root,
                    &[
                        "status",
                        "--porcelain=v1",
                        "--untracked-files=all",
                        "--ignore-submodules=none"
                    ]
                )?
                .is_empty(),
            "Release tag {tag} does not identify this clean checkout"
        );
        Ok(())
    }

    /// Both nFPM backends use tilde for a prerelease that sorts before its final release.
    fn linux(&self) -> String {
        self.to_string().replacen('-', "~", 1)
    }

    /// Project this version onto the selected target and its package formats.
    pub(super) fn distribution(&self, target: Option<Target>) -> Distribution<'_> {
        let linux_version = self.linux();
        let platform = target.map(|target| {
            let arch = target.package_arch();
            let machine = target.machine();
            Platform {
                triple: target.triple(),
                architecture: arch,
                machine,
                homebrew: (!target.linux())
                    .then(|| format!("ng-gateway-{self}-darwin-{arch}.tar.gz")),
                deb: target
                    .linux()
                    .then(|| format!("ng-gateway_{linux_version}_{arch}.deb")),
                rpm: target
                    .linux()
                    .then(|| format!("ng-gateway-{linux_version}-1.{machine}.rpm")),
            }
        });
        Distribution {
            version: self,
            git_tag: format!("v{self}"),
            linux_version,
            target: platform,
        }
    }
}

#[cfg(test)]
mod tests;
