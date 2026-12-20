//! Resolve each measured product from a specific Cargo event before another build can replace it.
use super::{
    staging::{catalog, Overlay, Prepared},
    Role,
};
use crate::{
    package::native::{ImageKind, Target},
    verify::{
        abi::digest,
        cargo::{self, Target as CargoTarget},
        evidence::read_json,
        execution::{storage::CargoRoots, CommandSpec, RunContext},
        native_build, receipts,
        release::capture::{build_command, terminal_record},
        terminal::TerminalState,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    env::{self, consts},
    fs::{self, File},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};
use toml_edit::{DocumentMut, Item};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(rename_all = "lowercase")]
pub(super) enum Product {
    Host,
    #[serde(rename = "image")]
    Modbus,
    Kafka,
    Thingsboard,
}

impl Product {
    fn package(self) -> &'static str {
        match self {
            Self::Host => "ng-gateway-bin",
            Self::Modbus => "ng-driver-modbus",
            Self::Kafka => "ng-plugin-kafka",
            Self::Thingsboard => "ng-plugin-thingsboard",
        }
    }
    fn target(self) -> &'static str {
        if self == Self::Host {
            self.package()
        } else {
            "lib"
        }
    }

    fn output(self) -> String {
        match self {
            Self::Host => self.package().into(),
            Self::Modbus | Self::Kafka | Self::Thingsboard => format!(
                "lib{}.{}",
                self.package().replace('-', "_"),
                consts::DLL_EXTENSION
            ),
        }
    }

    fn select(
        self,
        unit: &CargoTarget,
        events: &[Value],
        target: &Path,
        feature: Option<&str>,
    ) -> AnyhowResult<PathBuf> {
        let mut matches = events.iter().filter(|row| {
            row["reason"] == "compiler-artifact"
                && row["package_id"] == unit.package_id
                && row["target"]["src_path"] == json!(unit.source)
                && row["profile"]["test"] == false
        });
        let row = matches
            .next()
            .with_context(|| format!("Missing selected {self:?} in Cargo events"))?;
        let profile = &row["profile"];
        let product = target.join(self.output());
        let host = self == Self::Host;
        let features = if host {
            feature
                .and_then(|f| f.split_once('/'))
                .map(|(_, name)| name)
                .into_iter()
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let files = row["filenames"]
            .as_array()
            .context("No product filenames")?;
        let expected = json!(product);
        let dynamic = files
            .iter()
            .filter_map(Value::as_str)
            .filter(|file| {
                matches!(
                    Path::new(file).extension().and_then(|s| s.to_str()),
                    Some("so" | "dylib" | "dll")
                )
            })
            .count();
        ensure!(
            matches.next().is_none()
                && row["manifest_path"] == json!(unit.manifest)
                && ["name", "kind", "crate_types", "edition", "src_path"]
                    .iter()
                    .all(|&name| row["target"][name] == unit.declaration[name])
                && row["features"] == json!(features)
                && profile["opt_level"] == "s"
                && profile["debug_assertions"] == false
                && profile["overflow_checks"] == false
                && profile["debuginfo"] == 0
                && files.iter().filter(|path| **path == expected).count() == 1
                && if host {
                    row["executable"] == expected
                        && row["target"]["kind"] == json!(["bin"])
                        && dynamic == 0
                } else {
                    row["executable"].is_null()
                        && dynamic == 1
                        && row["target"]["crate_types"]
                            .as_array()
                            .is_some_and(|types| types.iter().any(|t| t == "cdylib"))
                },
            "Wrong Release profile, role or duplicate Cargo product for {self:?}"
        );
        Ok(product)
    }
}

#[derive(Serialize)]
pub(super) struct Artifact {
    pub(super) path: PathBuf,
    pub(super) sha256: String,
}

impl Artifact {
    pub(super) fn open(path: &Path) -> AnyhowResult<Self> {
        ensure!(
            path.canonicalize()? == path && path.is_file(),
            "Unexpected artifact path {}",
            path.display()
        );
        Ok(Self {
            path: path.to_owned(),
            sha256: digest(path)?,
        })
    }
    pub(super) fn verify(&self) -> AnyhowResult<()> {
        ensure!(
            self.path.canonicalize()? == self.path
                && self.path.is_file()
                && digest(&self.path)? == self.sha256,
            "Product replaced during observation"
        );
        Ok(())
    }
}

#[derive(Serialize)]
struct Pin {
    original: PathBuf,
    local: Artifact,
    device: u64,
    inode: u64,
}

impl Pin {
    fn select(base: &Path, original: &Path, product: Product) -> AnyhowResult<Self> {
        let path = base.join(product.output());
        ensure!(
            original.is_file() && original.canonicalize()? == original,
            "Redirected Cargo output"
        );
        let mut file = File::open(original)?;
        Target::host()?.verify(
            &mut file,
            if product == Product::Host {
                ImageKind::Program
            } else {
                ImageKind::Library
            },
        )?;
        let previous = file.metadata()?;
        fs::hard_link(original, &path)?;
        let pin = Self {
            original: original.into(),
            local: Artifact::open(&path)?,
            device: previous.dev(),
            inode: previous.ino(),
        };
        pin.verify()?;
        Ok(pin)
    }

    fn verify(&self) -> AnyhowResult<()> {
        let current = self.local.path.symlink_metadata()?;
        ensure!(
            current.dev() == self.device && current.ino() == self.inode,
            "Replaced pinned Cargo artifact"
        );
        self.local.verify()
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(rename_all = "lowercase")]
pub(super) enum Graph {
    Collector,
    Mapping,
    Mqtt,
}

impl Graph {
    pub(super) fn members(self) -> &'static [Product] {
        match self {
            Self::Collector => &[Product::Host, Product::Modbus],
            Self::Mapping => &[Product::Host, Product::Modbus, Product::Kafka],
            Self::Mqtt => &[Product::Host, Product::Modbus, Product::Thingsboard],
        }
    }
}

impl From<Overlay> for Graph {
    fn from(overlay: Overlay) -> Self {
        match overlay {
            Overlay::Mapping => Self::Mapping,
            Overlay::Dirty(_) | Overlay::Fanout => Self::Mqtt,
            Overlay::Zero
            | Overlay::ZeroRepair
            | Overlay::Monitor
            | Overlay::Snapshot
            | Overlay::Native
            | Overlay::Preparation => Self::Collector,
        }
    }
}

struct Recipe<'a> {
    profile: &'static str,
    args: Vec<&'a str>,
}

impl<'a> Recipe<'a> {
    fn select(
        workspace: &Path,
        root: &Path,
        role: Role,
        feature: Option<&'a str>,
        graph: Graph,
    ) -> AnyhowResult<Self> {
        let local = root.canonicalize()? == workspace.canonicalize()?;
        ensure!(
            local == (role == Role::Candidate) && (!local || feature.is_none()),
            "Current workload builds require ordinary Release"
        );
        let mut args = vec!["build", "--locked"];
        let profile = match role {
            Role::Candidate => {
                args.extend(["--profile", "measurement"]);
                "measurement"
            }
            Role::Baseline => {
                args.push("--release");
                "release"
            }
        };
        for product in graph.members() {
            args.extend(["-p", product.package()]);
        }
        if let Some(name) = feature {
            ensure!(
                graph != Graph::Mapping && name == catalog::feature()?,
                "Unexpected observed feature"
            );
            args.extend(["--features", name]);
        }
        args.push("--message-format=json-render-diagnostics");
        Ok(Self { profile, args })
    }
}

fn profile(manifest: &str, role: Role) -> AnyhowResult<()> {
    let data = manifest.parse::<DocumentMut>()?;
    let profiles = data
        .get("profile")
        .and_then(Item::as_table)
        .context("Missing Cargo profiles")?;
    let selected = profiles
        .get("release")
        .and_then(Item::as_table)
        .context("No Release profile")?;
    let opt = |key: &str| selected.get(key).and_then(Item::as_str);
    let flag = |key: &str| selected.get(key).and_then(Item::as_bool);
    ensure!(
        opt("opt-level") == Some("s")
            && opt("panic") == Some("abort")
            && selected.get("codegen-units").and_then(Item::as_integer) == Some(1)
            && (flag("lto") == Some(true) || opt("lto") == Some("fat"))
            && (flag("strip") == Some(true) || opt("strip") == Some("symbols"))
            && flag("debug") == Some(false)
            && flag("incremental") == Some(false)
            && selected
                .get("build-override")
                .and_then(Item::as_table)
                .is_some_and(
                    |overrides| overrides.get("opt-level").and_then(Item::as_integer) == Some(3)
                        && overrides.get("codegen-units").and_then(Item::as_integer) == Some(16)
                ),
        "Unregistered measured Release settings"
    );
    if role == Role::Candidate {
        let measured = profiles
            .get("measurement")
            .and_then(Item::as_table)
            .context("No measurement profile")?;
        ensure!(
            measured.len() == 1
                && measured.get("inherits").and_then(Item::as_str) == Some("release"),
            "The measured profile must inherit Release exactly"
        );
    }
    Ok(())
}

pub(super) struct Assembly {
    pub(super) role: Role,
    pins: BTreeMap<Product, Pin>,
    compiler: Artifact,
    terminal: Artifact,
    metadata: Artifact,
}

impl Assembly {
    pub(super) fn get(&self, product: Product) -> AnyhowResult<&Artifact> {
        Ok(&self
            .pins
            .get(&product)
            .context("Unselected Gateway product")?
            .local)
    }

    pub(super) fn sdk_identity(&self, root: &Path) -> AnyhowResult<String> {
        self.verify()?;
        native_build::measurement_identity(root, &cargo::events(&self.compiler.path)?)
    }

    pub(super) fn hashes(&self) -> AnyhowResult<Value> {
        serde_json::to_value(
            self.pins
                .iter()
                .map(|(k, p)| (*k, &p.local.sha256))
                .collect::<BTreeMap<_, _>>(),
        )
        .map_err(Into::into)
    }

    pub(super) fn proof(&self) -> AnyhowResult<Value> {
        self.verify()?;
        Ok(
            json!({"role":self.role,"products":self.hashes()?,"events_sha256":self.compiler.sha256,
            "terminal_sha256":self.terminal.sha256,"metadata_sha256":self.metadata.sha256}),
        )
    }

    pub(super) fn verify(&self) -> AnyhowResult<()> {
        self.compiler.verify()?;
        self.terminal.verify()?;
        self.metadata.verify()?;
        for pin in self.pins.values() {
            pin.verify()?
        }
        Ok(())
    }

    pub(super) fn capture(
        workspace: &Path,
        cache: &Path,
        base: &Path,
        graph: Graph,
        frozen: Option<&Prepared>,
        run: &RunContext,
    ) -> AnyhowResult<Self> {
        let (root, role, feature) = match frozen {
            None => (workspace, Role::Candidate, None),
            Some(staged) => {
                staged.verify()?;
                ensure!(
                    Graph::from(staged.overlay) == graph && cache != workspace.join("target"),
                    "Foreign comparison cache or product selection"
                );
                (
                    staged.dir.as_path(),
                    Role::Baseline,
                    staged.feature.as_deref(),
                )
            }
        };
        profile(&fs::read_to_string(root.join("Cargo.toml"))?, role)?;
        let Recipe { profile, args } = Recipe::select(workspace, root, role, feature, graph)?;
        let products = graph.members();
        ensure!(
            env::var_os("CARGO_ENCODED_RUSTFLAGS").is_none() && env::var_os("RUSTFLAGS").is_none(),
            "Unexpected external measurement flags"
        );
        fs::create_dir(base)?;
        let target = base.join("products");
        fs::create_dir(&target)?;
        let roots = CargoRoots::select(target, cache.into())?;
        let mut metadata = CommandSpec::cargo(root, Duration::from_secs(90))?;
        roots.configure(&mut metadata);
        metadata
            .command()
            .args(["metadata", "--locked", "--format-version", "1", "--no-deps"]);
        let result = metadata.run(run, &base.join("metadata"), &[])?;
        result.require_success()?;
        let meta = Artifact::open(
            &result
                .log
                .context("Missing selected Gateway metadata")?
                .path,
        )?;
        let units = cargo::targets(
            root,
            &meta.path,
            products
                .iter()
                .map(|key| (key.package().to_owned(), key.target().to_owned()))
                .collect(),
        )?;
        let mut spec = build_command(root, Duration::from_secs(1800))?;
        roots.configure(&mut spec);
        if role == Role::Candidate {
            spec.command().env("RUSTFLAGS", "--cfg ng_measurement");
        }
        spec.command().args(&args);
        let observed = spec.run(run, &base.join("cargo"), &[])?;
        let mut record = terminal_record(&observed, &roots)?;
        let terminal = base.join("terminal.json");
        if let Err(e) = observed.require_success() {
            if let Err(other) = receipts::terminal(&terminal, &record) {
                return Err(e).context(format!("Compiler terminal publication: {other:#}"));
            }
            return Err(e);
        }
        ensure!(
            record["cwd"] == json!(root)
                && record["argv"] == json!([&["cargo"][..], args.as_slice()].concat()),
            "Unexpected observed build command"
        );
        let log = observed.log.context("No observed build events")?;
        let compiler = Artifact::open(&log.path)?;
        ensure!(
            compiler.sha256 == log.sha256,
            "Changed observed compiler events"
        );
        let events = cargo::events(&compiler.path)?;
        let mut pins = BTreeMap::new();
        let mut identities = BTreeSet::new();
        for &product in products {
            let unit = units
                .iter()
                .find(|entry| entry.package == product.package())
                .context("Missing selected Gateway target")?;
            let output = product.select(unit, &events, &roots.products.join(profile), feature)?;
            let pin = Pin::select(base, &output, product)?;
            ensure!(
                identities.insert((pin.device, pin.inode)),
                "Duplicate measured file identity"
            );
            pins.insert(product, pin);
        }
        record["selected_products"] = json!(pins);
        record["profile"] = json!(profile);
        record["role"] = json!(role);
        record["feature"] = json!(feature);
        if let Some(original) = frozen {
            original.verify()?;
        }
        receipts::terminal(&terminal, &record)?;
        ensure!(
            read_json::<Value>(&terminal)? == record,
            "Changed Cargo input record"
        );
        let selected = Self {
            role,
            pins,
            compiler,
            terminal: Artifact::open(&terminal)?,
            metadata: meta,
        };
        selected.verify()?;
        Ok(selected)
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/gateway_assembly.rs"]
mod tests;

impl Assembly {
    /// Re-select the actual producer's private pins and metadata without consulting a top-level alias.
    pub(super) fn retained(
        workspace: &Path,
        base: &Path,
        graph: Graph,
        prepared: Option<&Prepared>,
    ) -> AnyhowResult<Self> {
        let (root, role, feature) = if let Some(source) = prepared {
            source.verify()?;
            ensure!(
                graph == Graph::from(source.overlay),
                "Unexpected retained build graph"
            );
            (
                source.dir.as_path(),
                Role::Baseline,
                source.feature.as_deref(),
            )
        } else {
            (workspace, Role::Candidate, None)
        };
        let recipe = Recipe::select(workspace, root, role, feature, graph)?;
        let metadata = Artifact::open(&base.join("metadata.stdout"))?;
        let compiler = Artifact::open(&base.join("cargo.stdout"))?;
        let terminal = Artifact::open(&base.join("terminal.json"))?;
        let status: Value = read_json(&terminal.path)?;
        let products = base.join("products");
        ensure!(
            TerminalState::read_command(&status)? == TerminalState::Passed
                && status["cwd"] == json!(root)
                && status["target"] == json!(products)
                && Role::deserialize(&status["role"])? == role
                && status["profile"] == recipe.profile
                && status["feature"] == json!(feature)
                && status["argv"] == json!([&["cargo"][..], recipe.args.as_slice()].concat())
                && status["log"]["path"] == json!(compiler.path)
                && status["log"]["sha256"] == compiler.sha256
                && status["stderr"]["sha256"] == digest(&base.join("cargo.stderr"))?,
            "Original assembly has no matching successful build"
        );
        let units = cargo::targets(
            root,
            &metadata.path,
            graph
                .members()
                .iter()
                .map(|p| (p.package().to_owned(), p.target().to_owned()))
                .collect(),
        )?;
        let events = cargo::events(&compiler.path)?;
        let mut pins = BTreeMap::new();
        let mut identities = BTreeSet::new();
        for &key in graph.members() {
            let unit = units
                .iter()
                .find(|u| u.package == key.package())
                .context("Missing retained measurement owner")?;
            let original = key.select(unit, &events, &products.join(recipe.profile), feature)?;
            let local = Artifact::open(&base.join(key.output()))?;
            let current = local.path.metadata()?;
            let pin = Pin {
                device: current.dev(),
                inode: current.ino(),
                local,
                original,
            };
            ensure!(
                identities.insert((pin.device, pin.inode)),
                "Repeated retained build product"
            );
            pins.insert(key, pin);
        }
        ensure!(
            status["selected_products"] == json!(pins),
            "Replaced private measurement artifact"
        );
        let retained = Self {
            role,
            pins,
            compiler,
            terminal,
            metadata,
        };
        retained.verify()?;
        Ok(retained)
    }
}
