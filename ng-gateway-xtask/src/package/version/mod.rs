//! Product identity and its reversible projections onto the supported package channels.
use super::{native::Target, HOST};
use crate::{
    architecture::workspace::Workspace,
    verify::{checkout, execution::RunContext},
};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use semver::Version;
use serde::{de::Error as DeserializeError, Deserialize, Deserializer, Serialize, Serializer};
use std::{
    fmt::{Display, Formatter, Result as FmtResult},
    fs,
    path::Path,
    str::FromStr,
};
use toml_edit::DocumentMut;

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) struct GatewayVersion(Version);

impl FromStr for GatewayVersion {
    type Err = AnyhowError;
    fn from_str(text: &str) -> AnyhowResult<Self> {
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
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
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
            .map_err(DeserializeError::custom)
    }
}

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
    /// Reviewer input is the checked-out product manifest and its workspace
    /// declaration. It never comes from the process inspecting the candidate.
    pub(crate) fn declared(root: &Path) -> AnyhowResult<Self> {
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
    pub(crate) fn resolve(root: &Path, run: &RunContext) -> AnyhowResult<Self> {
        let before = Self::declared(root)?;
        let temp = tempfile::tempdir()?;
        let graph = Workspace::capture(root, run, &temp.path().canonicalize()?.join("product"))?;
        temp.close()?;
        let path = root.join(HOST).join("Cargo.toml");
        let mut matches = graph
            .members()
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
        let observed = package.version.parse::<Self>()?;
        ensure!(
            observed == before && Self::declared(root)? == before,
            "Cargo selected {observed}, workspace declares {before}"
        );
        Ok(observed)
    }

    fn accepts_release(&self, tag: &str, history: &str) -> AnyhowResult<()> {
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
    pub(super) fn verify_tag(&self, root: &Path, tag: &str) -> AnyhowResult<()> {
        let history = checkout::git(root, &["tag", "--list", "v[0-9]*"])?;
        self.accepts_release(tag, &history)?;
        ensure!(
            checkout::git(root, &["rev-parse", "--is-shallow-repository"])?.trim() == "false",
            "Product version checks require the complete tag history"
        );
        let resolved = checkout::git(
            root,
            &[
                "rev-parse",
                "--verify",
                &format!("refs/tags/{tag}^{{commit}}"),
            ],
        )?;
        ensure!(
            resolved == checkout::git(root, &["rev-parse", "--verify", "HEAD^{commit}"])?
                && checkout::git(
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
    pub(crate) fn linux(&self) -> String {
        self.to_string().replacen('-', "~", 1)
    }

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
#[path = "../../../tests/unit/product_version.rs"]
mod tests;
