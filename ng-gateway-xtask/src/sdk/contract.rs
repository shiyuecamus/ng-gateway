//! Validate SDK identity and the package graph independently of registry operations.
use super::qualification::{Qualification, Trace};
use crate::verify::evidence::{decode, valid_hash};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::Command,
};
use toml_edit::DocumentMut;

const PACKAGES: [&str; 4] = [
    "ng-gateway-error",
    "ng-gateway-models",
    "ng-gateway-plugin-wire",
    "ng-gateway-sdk",
];

#[derive(Deserialize)]
struct Graph {
    packages: Vec<Package>,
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
}
#[derive(Deserialize)]
struct Package {
    name: String,
    id: String,
    version: String,
    source: Option<String>,
    manifest_path: PathBuf,
    dependencies: Vec<Dependency>,
}
#[derive(Deserialize)]
struct Dependency {
    name: String,
    req: String,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Input {
    Budget {
        trace: Trace,
    },
    Journey {
        report: Box<Qualification>,
    },
    Graph {
        metadata: Graph,
    },
    Archives {
        version: String,
        header: String,
        sources: BTreeMap<String, Option<String>>,
        members: BTreeMap<String, BTreeMap<String, String>>,
    },
}

struct Contract {
    version: String,
    header: String,
    major: u16,
}

impl Contract {
    fn read(root: &Path) -> AnyhowResult<Self> {
        let sdk = root.join("ng-gateway-sdk");
        let metadata = fs::read_to_string(sdk.join("Cargo.toml"))?.parse::<DocumentMut>()?;
        let fields = metadata.get("package").context("No SDK package")?;
        let version = fields
            .get("version")
            .and_then(|v| v.as_str())
            .context("No SDK version")?
            .to_owned();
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
        let parts = version
            .split('-')
            .next()
            .context("Missing SDK core version")?
            .split('.')
            .map(str::parse::<u16>)
            .collect::<Result<Vec<_>, _>>()?;
        let [y, m, p] = parts.as_slice() else {
            anyhow::bail!("Invalid SDK version")
        };
        for (label, value) in [
            ("NG_SDK_CONTRACT_MAJOR", *y),
            ("NG_SDK_CONTRACT_MINOR", *m),
            ("NG_SDK_CONTRACT_PATCH", *p),
            ("NG_ABI_MAJOR", major),
        ] {
            ensure!(
                abi.lines()
                    .filter(|line| line.starts_with(&format!("#define {label} ")))
                    .eq([format!("#define {label} {value}")])
                    && rust
                        .lines()
                        .any(|line| line.starts_with(&format!("pub const {label}:"))
                            && line.ends_with(&format!("= {value};"))),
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
                    && identity.get("version").and_then(|field| field.as_str()) == Some(&version),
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
            .map(|node| &node.id)
            .collect::<BTreeSet<_>>();
        for name in PACKAGES {
            let mut packages = graph.packages.iter().filter(|p| p.name == name);
            let package = packages.next().with_context(|| format!("Missing {name}"))?;
            ensure!(
                packages.next().is_none(),
                "SDK dependency graph must contain exactly one {name}"
            );
            ensure!(
                package.version == self.version
                    && package.source.is_none()
                    && graph.workspace_members.contains(&package.id)
                    && resolved.contains(&package.id)
                    && package.manifest_path == root.join(name).join("Cargo.toml"),
                "Unqualified source or version for {name}"
            );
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
        for role in ["southward", "northward", "budget"] {
            let fixture = root
                .join("ng-gateway-xtask/tests/fixtures/policy/AR005/sdk_installation")
                .join(role);
            let manifest =
                fs::read_to_string(fixture.join("Cargo.toml"))?.parse::<DocumentMut>()?;
            ensure!(
                manifest
                    .get("dependencies")
                    .and_then(|d| d.get("ng-gateway-sdk"))
                    .and_then(|d| d.as_str())
                    == Some(format!("={}", self.version).as_str()),
                "Stale {role} consumer manifest"
            );
        }
        Ok(())
    }
}

pub(crate) fn identity(root: &Path) -> AnyhowResult<Value> {
    let sdk = Contract::read(root)?;
    Ok(json!({"version":sdk.version,"abi":sdk.major,"header":sdk.header,"packages":PACKAGES}))
}

pub(super) fn check(root: &Path) -> AnyhowResult<()> {
    let contract = Contract::read(root)?;
    let result = Command::new("cargo")
        .current_dir(root)
        .args([
            "metadata",
            "--locked",
            "--all-features",
            "--format-version",
            "1",
        ])
        .output()?;
    ensure!(
        result.status.success(),
        "Cannot resolve the locked SDK graph: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    contract.graph(root, &serde_json::from_slice(&result.stdout)?)?;
    contract.documentation(root)?;
    eprintln!(
        "SDK {} / ABI v{}: four packages, three consumers and release documentation verified",
        contract.version, contract.major
    );
    Ok(())
}

pub(super) fn validate_input(root: &Path) -> AnyhowResult<()> {
    let contract = Contract::read(root)?;
    let input: Input = decode(io::stdin().lock().take(64 * 1024 * 1024))?;
    match input {
        Input::Graph { metadata } => contract.graph(root, &metadata),
        Input::Budget { trace } => trace.verify(&fs::read_to_string(
            root.join("ng-gateway-sdk").join(&contract.header),
        )?),
        Input::Journey { report } => {
            let header = fs::read_to_string(root.join("ng-gateway-sdk").join(&contract.header))?;
            let witness =
                fs::read(root.join("ng-gateway-xtask/tests/fixtures/peers/budget_host.c"))?;
            report.verify(
                &header,
                &hex::encode(Sha256::digest(header.as_bytes())),
                &hex::encode(Sha256::digest(witness)),
            )
        }
        Input::Archives {
            version,
            header,
            sources,
            members,
        } => {
            ensure!(
                version == contract.version
                    && header == contract.header
                    && members.len() == PACKAGES.len(),
                "Unexpected SDK staging graph"
            );
            for name in PACKAGES {
                let entries = members.get(name).context("Missing SDK archive")?;
                ensure!(
                    entries.contains_key("src/lib.rs")
                        && entries.contains_key("Cargo.toml.orig")
                        && (name != "ng-gateway-sdk"
                            || (entries.contains_key(&header)
                                && entries.contains_key("boot-contract"))),
                    "Missing original sources in {name}"
                );
                for (file, sha) in entries {
                    let authored = if file == "Cargo.toml.orig" {
                        "Cargo.toml"
                    } else {
                        file
                    };
                    let path = format!("{name}/{authored}");
                    if name == "ng-gateway-sdk" && file.ends_with(".h") {
                        ensure!(file == &header, "Unexpected SDK ABI header");
                    }
                    if file.ends_with(".rs")
                        || file == "Cargo.toml.orig"
                        || file != "Cargo.toml" && sources.contains_key(&path)
                    {
                        ensure!(
                            sources.get(&path).and_then(Option::as_ref) == Some(sha),
                            "Staged SDK source differs from current {path}"
                        );
                    }
                }
                // A removed tracked file is explicitly recorded with no digest.
                // Such a path must never be present in an archive of the current candidate.
                let prefix = format!("{name}/src/");
                for path in sources
                    .iter()
                    .filter(|(_, digest)| digest.is_some())
                    .filter_map(|(path, _)| path.strip_prefix(&prefix))
                    .filter(|p| p.ends_with(".rs"))
                {
                    ensure!(
                        entries.contains_key(&format!("src/{path}")),
                        "Missing packaged source in {name}: {path}"
                    );
                }
            }
            Ok(())
        }
    }
}

fn oci(value: &Value) -> bool {
    value
        .as_str()
        .and_then(|s| s.strip_prefix("sha256:"))
        .is_some_and(|sha| valid_hash(&json!(sha)))
}

pub(crate) fn consumers(
    rows: &Value,
    index: &Value,
    children: &Value,
    inputs: Option<&Value>,
) -> AnyhowResult<Value> {
    let mut required = BTreeSet::new();
    for platform in ["linux/amd64", "linux/arm64"] {
        for role in ["northward", "southward", "budget"] {
            required.insert((platform, role));
        }
        ensure!(oci(&children[platform]), "Missing {platform} OCI manifest");
    }
    ensure!(
        oci(index)
            && children["linux/amd64"] != children["linux/arm64"]
            && children.as_object().is_some_and(|c| c.len() == 2),
        "Invalid SDK index"
    );
    let mut hosts = BTreeMap::new();
    for row in rows.as_array().context("Missing SDK consumers")? {
        let platform = row["platform"].as_str().context("Missing platform")?;
        let role = row["role"].as_str().context("Missing role")?;
        ensure!(
            required.remove(&(platform, role)),
            "Repeated or unknown SDK consumer {platform}/{role}"
        );
        let serde = &row["resolved_serde"];
        ensure!(
            row["anonymous"] == true
                && row["empty_cache"] == true
                && row["outside_workspace"] == true
                && row["index_digest"] == *index
                && row["manifest_digest"] == children[platform]
                && inputs.is_none_or(|i| i[role] == row["consumer_inputs"])
                && valid_hash(&serde["checksum"])
                && serde["source"] == "registry+https://github.com/rust-lang/crates.io-index"
                && serde["version"].as_str().is_some_and(|s| !s.is_empty())
                && valid_hash(&row["consumer_lock_sha256"]),
            "Invalid SDK build {platform}/{role}"
        );
        let cases: &[&str] = if role == "budget" {
            ensure!(
                row.get("host_run_id").is_none() && valid_hash(&row["budget_host_sha256"]),
                "Missing independent budget host"
            );
            &["build", "cross_image_storage"]
        } else {
            let host = &row["host_run_id"];
            ensure!(
                valid_hash(host)
                    && hosts
                        .insert(platform, host)
                        .is_none_or(|previous| previous == host),
                "Mismatched reference host {platform}"
            );
            &[
                "build",
                "install",
                "business",
                "same_database_restart",
                "rollback",
            ]
        };
        let actual = row["cases"]
            .as_object()
            .context("Missing consumer outcomes")?;
        ensure!(
            actual.len() == cases.len()
                && cases.iter().all(|&case| actual
                    .get(case)
                    .is_some_and(|r| r["exit_code"] == 0 && valid_hash(&r["result_sha256"]))),
            "Incomplete SDK journey {platform}/{role}"
        );
    }
    ensure!(required.is_empty(), "Missing SDK consumers: {required:?}");
    Ok(Value::Null)
}

pub(crate) fn staged(root: &Path, data: &Value) -> AnyhowResult<()> {
    let contract = Contract::read(root)?;
    ensure!(
        data["scope"] == "local_staging"
            && data["sdk"] == contract.version
            && data["abi"] == contract.major
            && valid_hash(&data["local_archive_sha256"])
            && valid_hash(&data["journey_evidence"]["sha256"])
            && valid_hash(&data["source_sha256"])
            && valid_hash(&data["modbus_peer_sha256"]),
        "Unqualified staged SDK identity"
    );
    let mut required = BTreeSet::from(PACKAGES);
    for package in data["crates"].as_array().context("No crates")? {
        ensure!(
            required.remove(package["name"].as_str().context("No package name")?)
                && package["version"] == contract.version
                && valid_hash(&package["sha256"]),
            "Incorrect staged archive set"
        );
    }
    ensure!(required.is_empty(), "Missing crates");
    consumers(
        &data["consumers"],
        &data["image"]["index_digest"],
        &data["image"]["manifests"],
        None,
    )?;
    Ok(())
}
