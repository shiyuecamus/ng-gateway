//! Validate SDK identity and the package graph independently of registry operations.
use super::consumers::{Role, FIXTURES};
use crate::verify::{
    evidence::read_json,
    execution::{CommandSpec, RunContext},
};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use semver::Version;
use serde::{de::Error as DeserializeError, Deserialize, Deserializer, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::{Display, Formatter, Result as FmtResult},
    fs,
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};
use toml_edit::DocumentMut;

pub(super) const PACKAGES: [&str; 4] = [
    "ng-gateway-error",
    "ng-gateway-models",
    "ng-gateway-plugin-wire",
    "ng-gateway-sdk",
];

#[derive(Deserialize)]
pub(super) struct Graph {
    pub(super) packages: Vec<Package>,
    workspace_members: BTreeSet<String>,
    resolve: Resolution,
}
#[derive(Deserialize)]
struct Resolution {
    nodes: Vec<Node>,
}
#[derive(Deserialize)]
struct Node {
    id: String,
    deps: Vec<ResolvedEdge>,
}
#[derive(Deserialize)]
struct ResolvedEdge {
    name: String,
    pkg: String,
}
#[derive(Deserialize)]
pub(super) struct Package {
    pub(super) name: String,
    id: String,
    version: String,
    source: Option<String>,
    manifest_path: PathBuf,
    pub(super) dependencies: Vec<Dependency>,
}
#[derive(Deserialize)]
pub(super) struct Dependency {
    pub(super) name: String,
    pub(super) req: String,
    pub(super) rename: Option<String>,
    pub(super) kind: Option<String>,
    pub(super) target: Option<String>,
    pub(super) path: Option<PathBuf>,
    source: Option<String>,
    pub(super) features: Option<Vec<String>>,
    pub(super) uses_default_features: Option<bool>,
    pub(super) optional: Option<bool>,
}

/// The plugin handshake carries exactly three unsigned 16-bit components.
/// Distribution suffixes cannot survive that wire format.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(transparent)]
pub(crate) struct SdkVersion {
    canonical: String,
    #[serde(skip)]
    parts: [u16; 3],
}

impl FromStr for SdkVersion {
    type Err = AnyhowError;

    fn from_str(value: &str) -> AnyhowResult<Self> {
        let version = Version::parse(value).context("Invalid SDK SemVer")?;
        ensure!(
            version.pre.is_empty() && version.build.is_empty(),
            "SDK {value} cannot be encoded by the public three-component contract"
        );
        let parts = [
            u16::try_from(version.major).context("SDK major exceeds u16")?,
            u16::try_from(version.minor).context("SDK minor exceeds u16")?,
            u16::try_from(version.patch).context("SDK patch exceeds u16")?,
        ];
        Ok(Self {
            canonical: value.into(),
            parts,
        })
    }
}

impl<'de> Deserialize<'de> for SdkVersion {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        String::deserialize(input)?
            .parse()
            .map_err(DeserializeError::custom)
    }
}

impl Display for SdkVersion {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str(&self.canonical)
    }
}

impl SdkVersion {
    pub(crate) fn as_str(&self) -> &str {
        &self.canonical
    }
}

pub(crate) struct Contract {
    pub(crate) version: SdkVersion,
    pub(super) header: String,
    pub(crate) major: u16,
}

impl Contract {
    pub(crate) fn read(root: &Path) -> AnyhowResult<Self> {
        let sdk = root.join("ng-gateway-sdk");
        let metadata = fs::read_to_string(sdk.join("Cargo.toml"))?.parse::<DocumentMut>()?;
        let fields = metadata.get("package").context("No SDK package")?;
        let version = fields
            .get("version")
            .and_then(|v| v.as_str())
            .context("No SDK version")?
            .parse::<SdkVersion>()?;
        let headers = fields
            .get("include")
            .and_then(|v| v.as_array())
            .context("Missing SDK include list")?
            .iter()
            .filter_map(|entry| entry.as_str())
            .filter(|file| file.ends_with(".h"))
            .collect::<Vec<_>>();
        let [header] = headers.as_slice() else {
            anyhow::bail!("Expected one SDK ABI header")
        };
        let major = header
            .strip_prefix("abi/ng_gateway_plugin_v")
            .and_then(|v| v.strip_suffix(".h"))
            .context("Bad SDK ABI header")?
            .parse::<u16>()?;
        let abi = fs::read_to_string(sdk.join(header))?;
        let rust = fs::read_to_string(sdk.join("src/ffi/abi.rs"))?;
        ensure!(
            major > 0
                && *header == format!("abi/ng_gateway_plugin_v{major}.h")
                && abi.contains(&format!("ng_gateway_plugin_v{major}(")),
            "Missing SDK entry"
        );
        let [y, m, p] = version.parts;
        for (label, value) in [
            ("NG_SDK_CONTRACT_MAJOR", y),
            ("NG_SDK_CONTRACT_MINOR", m),
            ("NG_SDK_CONTRACT_PATCH", p),
            ("NG_ABI_MAJOR", major),
        ] {
            ensure!(
                abi.lines()
                    .filter(|line| line.starts_with(&format!("#define {label} ")))
                    .eq([format!("#define {label} {value}")])
                    && rust
                        .lines()
                        .filter(|line| line.starts_with(&format!("pub const {label}:")))
                        .eq([format!("pub const {label}: u16 = {value};")]),
                "SDK contract mismatch: {label}"
            );
        }
        for package in PACKAGES {
            let manifest = fs::read_to_string(root.join(package).join("Cargo.toml"))?
                .parse::<DocumentMut>()?;
            let identity = manifest
                .get("package")
                .context("Missing SDK crate identity")?;
            ensure!(
                identity.get("name").and_then(|field| field.as_str()) == Some(package)
                    && identity.get("version").and_then(|field| field.as_str())
                        == Some(version.as_str()),
                "SDK package identity mismatch: {package}"
            );
        }
        Ok(Self {
            version,
            major,
            header: header.to_string(),
        })
    }

    fn graph(&self, root: &Path, graph: &Graph) -> AnyhowResult<()> {
        let resolved = graph
            .resolve
            .nodes
            .iter()
            .map(|node| (&node.id, node))
            .collect::<BTreeMap<_, _>>();
        ensure!(
            resolved.len() == graph.resolve.nodes.len(),
            "Duplicate Cargo resolution node"
        );
        let mut selected = BTreeMap::new();
        for name in PACKAGES {
            let mut packages = graph.packages.iter().filter(|p| p.name == name);
            let package = packages.next().with_context(|| format!("Missing {name}"))?;
            ensure!(
                packages.next().is_none(),
                "SDK dependency graph must contain exactly one {name}"
            );
            ensure!(
                package.version == self.version.as_str()
                    && package.source.is_none()
                    && graph.workspace_members.contains(&package.id)
                    && resolved.contains_key(&package.id)
                    && package.manifest_path == root.join(name).join("Cargo.toml"),
                "Unqualified source or version for {name}"
            );
            selected.insert(name, &package.id);
        }
        for package in &graph.packages {
            if graph.workspace_members.contains(&package.id) {
                for dep in &package.dependencies {
                    if PACKAGES.contains(&dep.name.as_str()) {
                        ensure!(
                            dep.req == format!("={}", self.version),
                            "{} must select the exact released dependency {}",
                            package.name,
                            dep.name
                        );
                        // A crates.io declaration patched to this checkout has no
                        // path in Cargo's declaration. Check the resolved ID as well.
                        let declared = match (&dep.path, dep.source.as_deref()) {
                            (Some(path), None) => path == &root.join(&dep.name),
                            (
                                None,
                                Some("registry+https://github.com/rust-lang/crates.io-index"),
                            ) => true,
                            _ => false,
                        };
                        let alias = dep.rename.as_deref().unwrap_or(&dep.name).replace('-', "_");
                        let mut edges = resolved
                            .get(&package.id)
                            .context("Unresolved SDK consumer")?
                            .deps
                            .iter()
                            .filter(|edge| edge.name == alias);
                        ensure!(
                            declared
                                && edges
                                    .next()
                                    .is_some_and(|edge| selected.get(dep.name.as_str()).copied()
                                        == Some(&edge.pkg))
                                && edges.next().is_none(),
                            "{} resolves {} outside the selected SDK source",
                            package.name,
                            dep.name
                        );
                    }
                }
            }
        }
        Ok(())
    }

    fn documentation(&self, root: &Path) -> AnyhowResult<()> {
        let readme = fs::read_to_string(root.join("ng-gateway-sdk/README.md"))?;
        let guide = fs::read_to_string(root.join("deploy/sdk-release-and-platform-validation.md"))?;
        let exact = format!("ng-gateway-sdk = \"={}\"", self.version);
        let entry = format!("ng_gateway_plugin_v{}", self.major);
        let examples: Vec<_> = readme
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("ng-gateway-sdk ="))
            .collect();
        ensure!(
            examples.len() >= 2
                && examples.iter().all(|line| *line == exact)
                && readme.contains(&self.header)
                && readme.contains(&entry)
                && guide.contains(&entry)
                && guide.contains(&format!("sdk_version={}", self.version)),
            "The SDK documentation and CLI refer to different versions or entry points"
        );
        for role in Role::ALL {
            let fixture = root.join(FIXTURES).join(role.name());
            let manifest = fixture.join("Cargo.toml");
            let source = fixture.join("src/lib.rs");
            ensure!(
                manifest.canonicalize()? == manifest
                    && manifest.is_file()
                    && source.canonicalize()? == source
                    && source.is_file(),
                "Missing or redirected {role:?} consumer"
            );
            role.manifest(
                &fs::read_to_string(&manifest)?,
                self.version.as_str(),
                false,
            )
            .with_context(|| format!("Invalid {role:?} consumer manifest"))?;
        }
        Ok(())
    }
}

pub(super) fn check(
    root: &Path,
    run: &RunContext,
    offline: bool,
) -> AnyhowResult<(Contract, Graph)> {
    let contract = Contract::read(root)?;
    contract.documentation(root)?;
    let scratch = tempfile::tempdir()?;
    let mut spec = CommandSpec::cargo(root, Duration::from_secs(90))?;
    spec.command().args([
        "metadata",
        "--locked",
        "--all-features",
        "--format-version",
        "1",
    ]);
    if offline {
        spec.command().arg("--offline");
    }
    let outcome = spec.run(run, &scratch.path().join("metadata"), &[])?;
    outcome
        .require_success()
        .context("Cannot resolve the locked SDK graph")?;
    let graph = read_json(&outcome.log.context("No SDK metadata")?.path)?;
    scratch.close()?;
    contract.graph(root, &graph)?;
    eprintln!(
        "SDK {} / ABI v{}: four packages, three consumers and release documentation verified",
        contract.version, contract.major
    );
    Ok((contract, graph))
}

#[cfg(test)]
mod tests {
    use super::{Contract, Graph, SdkVersion, PACKAGES};
    use anyhow::Result as AnyhowResult;
    use serde_json::{json, Value};
    use std::{fs, path::Path};
    use toml_edit::DocumentMut;

    #[test]
    fn published_sdk_is_a_lossless_u16_triplet() -> AnyhowResult<()> {
        assert_eq!("0.5.65535".parse::<SdkVersion>()?.parts, [0, 5, 65535]);
        for invalid in [
            "65536.0.0",
            "1.65536.0",
            "1.2.65536",
            "01.0.0",
            "1.2",
            "1.2.3-rc.1",
            "v1.2.3",
            "1.2.3+other",
            "0.0.0-boot",
        ] {
            assert!(invalid.parse::<SdkVersion>().is_err(), "{invalid}");
        }
        Ok(())
    }

    #[test]
    fn sdk_core_numbers_cannot_erase_a_distribution_suffix() -> AnyhowResult<()> {
        let root = crate::workspace_root()?;
        let selected = Contract::read(&root)?;
        let dir = tempfile::tempdir()?;
        let sdk = dir.path().join("ng-gateway-sdk");
        for relative in [&*selected.header, "src/ffi/abi.rs"] {
            fs::create_dir_all(sdk.join(relative).parent().expect("SDK source parent"))?;
            fs::copy(
                root.join("ng-gateway-sdk").join(relative),
                sdk.join(relative),
            )?;
        }
        for suffix in ["", "-rc.1", "+rebuilt", "-rc.2+vendor"] {
            for name in PACKAGES {
                let input = fs::read_to_string(root.join(name).join("Cargo.toml"))?;
                let mut document = input.parse::<DocumentMut>()?;
                document["package"]["version"] =
                    toml_edit::value(format!("{}{suffix}", selected.version));
                fs::create_dir_all(dir.path().join(name))?;
                fs::write(
                    dir.path().join(name).join("Cargo.toml"),
                    document.to_string(),
                )?;
            }
            let answer = Contract::read(dir.path());
            if suffix.is_empty() {
                answer?;
            } else {
                assert!(answer.is_err(), "Unrepresentable SDK suffix {suffix}");
            }
        }
        Ok(())
    }

    /// R040. A renamed dev edge still refers to the real public package.
    #[test]
    fn a_second_public_package_or_stale_dev_edge_blocks_staging() -> AnyhowResult<()> {
        let root = Path::new("/checkout");
        let contract = Contract {
            version: "0.5.0".parse()?,
            major: 3,
            header: "abi/ng_gateway_plugin_v3.h".into(),
        };
        let items = PACKAGES.map(|name| {
            json!({"id":name,"name":name,"version":"0.5.0","source":null,
            "manifest_path":root.join(name).join("Cargo.toml"),"dependencies":[]})
        });
        let run = |items: Vec<Value>| -> AnyhowResult<()> {
            let graph: Graph =
                serde_json::from_value(json!({"packages":items,"workspace_members":PACKAGES,
                "resolve":{"nodes":PACKAGES.map(|name|json!({"id":name,"deps":[]}))}}))?;
            contract.graph(root, &graph)
        };
        run(items.to_vec())?;
        let mut duplicate = items.to_vec();
        let mut old = items[0].clone();
        old["id"] = json!("registry-old");
        old["source"] = json!("registry");
        old["version"] = json!("0.2.0");
        duplicate.push(old);
        assert!(run(duplicate)
            .unwrap_err()
            .to_string()
            .contains("exactly one"));
        let mut changed = items.to_vec();
        changed[0]["dependencies"] =
            json!([{"name":"ng-gateway-sdk","rename":"local_sdk","kind":"dev","req":"=0.2.0"}]);
        assert!(run(changed)
            .unwrap_err()
            .to_string()
            .contains("exact released dependency"));
        Ok(())
    }
}
