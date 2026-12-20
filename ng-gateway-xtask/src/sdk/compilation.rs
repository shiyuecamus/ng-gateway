//! Reconstruct the six Cargo executions from portable identities and the pinned compiler index.
use super::{
    consumers::{ConsumerInputs, Role, ADMISSION, EXTERNAL, FIXTURES},
    linux::{self, SerdePin, RUST},
    oci::{
        self,
        descriptor::{Index, Manifest},
    },
    qualification::{BudgetObservation, Qualification, Trace},
};
use crate::{
    build_artifacts::is_sha256,
    package::native::Target,
    verify::{
        abi::digest,
        cases,
        evidence::decode,
        terminal::{ExitPolicy, ProcessFacts, TerminalState},
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

pub(super) fn checksum(bytes: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    argv: Vec<String>,
    container: String,
    image: String,
    network: String,
    process: ProcessFacts,
    exit_code: i32,
    stdout_sha256: String,
    stderr_sha256: String,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Compiler {
    reference: String,
    index: String,
    manifest: String,
    config: String,
    rust: String,
    engine: String,
    execution: String,
    buildx_sha256: String,
}

impl Compiler {
    fn verify(&self, root: &Path, target: Target, index: &str, child: &str) -> AnyhowResult<()> {
        let (version, pin) = linux::toolchain(root)?;
        let list = Index::read(index, &pin)?;
        let item = list.compiler(target)?;
        item.check(oci::MANIFEST, child.len() as u64)?;
        let details = Manifest::read(child, &self.manifest)?;
        ensure!(
            item.digest == self.manifest
                && details.config.digest == self.config
                && self.index == pin
                && self.reference == format!("{RUST}@{}", self.manifest)
                && self.rust == version
                && matches!(self.engine.as_str(), "aarch64" | "x86_64")
                && is_sha256(&self.buildx_sha256)
                && self.execution
                    == if target.machine() == self.engine {
                        "native"
                    } else {
                        "emulated"
                    },
            "Unexpected compiler registry, host architecture or execution mode"
        );
        Ok(())
    }
}

/// This list is the independent readback contract for the guest, not the command builder.
fn commands(target: Target, role: Role) -> Vec<Vec<&'static str>> {
    let mut rows = vec![
        vec!["uname", "-m"],
        vec!["rustc", "-vV"],
        vec!["cargo", "generate-lockfile"],
        vec!["cargo", "fetch", "--locked", "--target", target.triple()],
        vec![
            "cargo",
            "metadata",
            "--locked",
            "--offline",
            "--no-deps",
            "--format-version",
            "1",
        ],
        vec![
            "cargo",
            "build",
            "--release",
            "--offline",
            "--locked",
            "--message-format=json-render-diagnostics",
        ],
    ];
    match role {
        Role::Budget => rows.extend([
            vec![
                "cc",
                "-std=c11",
                "-O2",
                "-Wall",
                "-Wextra",
                "-Werror",
                "/witness/budget_host.c",
                "target/release/libfoundation_sdk_budget_consumer.so",
                "-Wl,-rpath,/source/target/release",
                "-o",
                "target/budget-host",
            ],
            vec!["./target/budget-host"],
        ]),
        Role::Southward => rows.push(vec![
            "cargo",
            "test",
            "--locked",
            "--offline",
            "--release",
            "--lib",
            ADMISSION,
            "--",
            "--exact",
            "--test-threads=1",
        ]),
        Role::Northward => {}
    }
    rows
}

#[derive(Deserialize)]
struct PathPackage<'a> {
    id: &'a str,
    name: &'a str,
    version: &'a str,
    manifest_path: &'a Path,
    // A local package has an explicit null source. The field is mandatory.
    #[serde(rename = "source")]
    _local: (),
}

#[derive(Deserialize)]
struct Workspace<'a> {
    workspace_root: &'a Path,
    target_directory: &'a Path,
    #[serde(borrow)]
    workspace_members: [&'a str; 1],
    #[serde(borrow)]
    packages: [PathPackage<'a>; 1],
}

/// Cargo metadata owns the package ID. Run-specific paths are supplied by the host or guest.
pub(super) struct Unit<'a> {
    root: &'a Path,
    role: Role,
    target: Target,
    pub(super) id: &'a str,
}

impl<'a> Unit<'a> {
    pub(super) fn select(
        role: Role,
        root: &'a Path,
        target: Target,
        metadata: &'a Value,
    ) -> AnyhowResult<Self> {
        let graph = Workspace::deserialize(metadata)?;
        let [package] = graph.packages;
        ensure!(
            root.is_absolute()
                && graph.workspace_root == root
                && graph.target_directory == root.join("target")
                && graph.workspace_members == [package.id]
                && !package.id.trim().is_empty()
                && package.name == role.package()
                && package.version == "0.1.0"
                && package.manifest_path == root.join("Cargo.toml"),
            "Unexpected SDK consumer workspace, role or source"
        );
        Ok(Self {
            root,
            role,
            target,
            id: package.id,
        })
    }

    pub(super) fn product<'e>(&self, events: &'e [Value]) -> AnyhowResult<(PathBuf, &'e Value)> {
        let mut matches = events
            .iter()
            .filter(|row| row["reason"] == "compiler-artifact" && row["package_id"] == self.id);
        let original = matches.next().context("Missing consumer library event")?;
        ensure!(matches.next().is_none(), "Repeated consumer library event");
        let image = Artifact::deserialize(original)?.verify(self)?;
        Ok((image, original))
    }
}

impl Artifact {
    fn verify(&self, unit: &Unit<'_>) -> AnyhowResult<PathBuf> {
        let name = unit.role.package().replace('-', "_");
        let library = if unit.target.linux() { "so" } else { "dylib" };
        let image = unit
            .root
            .join("target/release")
            .join(format!("lib{name}.{library}"));
        ensure!(
            self.reason == "compiler-artifact"
                && self.package_id == unit.id
                && Path::new(&self.manifest_path) == unit.root.join("Cargo.toml")
                && self.target.name == name
                && Path::new(&self.target.src_path) == unit.root.join("src/lib.rs")
                && self.target.kind == ["cdylib"]
                && self.target.crate_types == ["cdylib"]
                && !self.profile.test
                && !self.profile.debug_assertions
                && !self.fresh
                && matches!(self.filenames.as_slice(),[output] if image.as_os_str()==output.as_str()),
            "Unexpected external consumer artifact"
        );
        Ok(image)
    }
}

// Cargo artifact objects include target- and compiler-specific extensions.
#[derive(Deserialize)]
struct Artifact {
    reason: String,
    package_id: String,
    manifest_path: String,
    target: CrateTarget,
    profile: Profile,
    fresh: bool,
    filenames: Vec<String>,
}

#[derive(Deserialize)]
struct CrateTarget {
    name: String,
    src_path: String,
    kind: Vec<String>,
    crate_types: Vec<String>,
}

#[derive(Deserialize)]
struct Profile {
    test: bool,
    debug_assertions: bool,
}

// Role-specific fields are omitted by the producer for other consumers.
// A present null is never a valid command, digest or observation.
fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    decoder: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(decoder).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Build {
    pub(super) inputs: ConsumerInputs,
    pub(super) staged: bool,
    pub(super) serde: SerdePin,
    pub(super) lock_sha256: String,
    pub(super) module_sha256: String,
    compiler: Compiler,
    cargo_lock: String,
    artifact: Artifact,
    cargo_events_sha256: String,
    machine: String,
    toolchain: String,
    pub(super) empty_cache: bool,
    commands: Vec<Command>,
    #[serde(default, deserialize_with = "present")]
    pub(super) budget: Option<BudgetObservation>,
    #[serde(default, deserialize_with = "present")]
    admission_sha256: Option<String>,
    #[serde(default, deserialize_with = "present")]
    admission: Option<String>,
    #[serde(default, deserialize_with = "present")]
    callback: Option<String>,
}

fn source(root: &Path, version: &str, role: Role, staged: bool) -> AnyhowResult<ConsumerInputs> {
    let fixture = root.join(FIXTURES).join(role.name());
    let manifest = fixture.join("Cargo.toml");
    let library = fixture.join("src/lib.rs");
    ensure!(
        manifest.canonicalize()? == manifest && library.canonicalize()? == library,
        "Foreign release inputs"
    );
    let raw = fs::read_to_string(&manifest)?;
    let compiled = role.manifest(&raw, version, staged)?;
    let lib = digest(&library)?;
    let files = |manifest: String| {
        BTreeMap::from([
            ("Cargo.toml".to_owned(), manifest),
            ("src/lib.rs".to_owned(), lib.clone()),
        ])
    };
    Ok(ConsumerInputs {
        release: files(checksum(raw)),
        compiled: files(checksum(compiled)),
    })
}

impl Build {
    pub(super) fn verify_role(&self, role: Role) -> AnyhowResult<()> {
        ensure!(
            role != Role::Southward || self.admission_sha256.as_deref().is_some_and(is_sha256),
            "Missing southward plan boundary test"
        );
        ensure!(
            (role == Role::Southward) == self.admission.is_some()
                && (role == Role::Southward) == self.admission_sha256.is_some()
                && (role == Role::Budget) == self.budget.is_some()
                && (role == Role::Budget) == self.callback.is_some(),
            "Cross-role SDK receipt"
        );
        Ok(())
    }

    fn commands(
        &self,
        target: Target,
        role: Role,
        connected: &str,
        used: &mut BTreeSet<String>,
    ) -> AnyhowResult<()> {
        let expected = commands(target, role);
        ensure!(
            self.commands.len() == expected.len()
                && self.empty_cache
                && self.machine == target.machine()
                && self
                    .toolchain
                    .starts_with(&format!("rustc {} ", self.compiler.rust))
                && self
                    .toolchain
                    .lines()
                    .filter(|line| line.starts_with("host: "))
                    .eq([format!("host: {}", target.triple())]),
            "Incomplete SDK commands, warm cache or incorrect toolchain"
        );
        for (expected, row) in expected.iter().zip(&self.commands) {
            let network = if matches!(
                expected.as_slice(),
                ["cargo", "generate-lockfile"] | ["cargo", "fetch", ..]
            ) {
                connected
            } else {
                "none"
            };
            ensure!(
                row.argv == *expected
                    && row.network == network
                    && row.image == self.compiler.config
                    && row.exit_code == 0
                    && row.process.verdict(ExitPolicy::Command)? == TerminalState::Passed
                    && is_sha256(&row.container)
                    && used.insert(row.container.clone())
                    && is_sha256(&row.stdout_sha256)
                    && is_sha256(&row.stderr_sha256),
                "Unbound SDK Docker command {expected:?}"
            );
            let output = &row.stdout_sha256;
            match expected.as_slice() {
                ["uname", "-m"] => ensure!(
                    *output == checksum(format!("{}\n", self.machine)),
                    "Unbound uname"
                ),
                ["rustc", "-vV"] => ensure!(
                    *output == checksum(format!("{}\n", self.toolchain)),
                    "Unbound rustc"
                ),
                ["cargo", "build", ..] => ensure!(
                    *output == self.cargo_events_sha256,
                    "Different Cargo event stream"
                ),
                ["cargo", "test", ..] => {
                    let text = self
                        .admission
                        .as_ref()
                        .context("Missing admission output")?;
                    ensure!(
                        self.admission_sha256.as_ref() == Some(output)
                            && checksum(text) == *output
                            && cases::passed(text, ADMISSION),
                        "Missing exact SDK consumer admission result"
                    );
                }
                ["./target/budget-host"] => {
                    let text = self.callback.as_ref().context("Missing callback output")?;
                    ensure!(
                        checksum(text) == *output
                            && decode::<Trace>(text.as_bytes())?
                                == self
                                    .budget
                                    .as_ref()
                                    .context("Missing budget observation")?
                                    .trace,
                        "Altered C host output"
                    );
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Exact rustc image and lock evidence for one immutable SDK package set.
pub(super) struct Sources<'a> {
    pub(super) root: &'a Path,
    pub(super) version: &'a str,
    pub(super) checksums: &'a BTreeMap<String, String>,
    pub(super) compiler_index: &'a str,
    pub(super) compiler_manifests: &'a BTreeMap<String, String>,
}

impl Sources<'_> {
    pub(super) fn verify(
        &self,
        qualification: &Qualification,
        registries: &BTreeMap<String, String>,
    ) -> AnyhowResult<()> {
        ensure!(
            self.compiler_manifests.len() == 2 && registries.len() == 2,
            "Missing compiler or registry identity"
        );
        let mut used = BTreeSet::new();
        let mut engine = None;
        let mut compilers = BTreeSet::new();
        for target in Target::LINUX {
            let arch = target.architecture()?;
            let manifest = self
                .compiler_manifests
                .get(arch)
                .context("No raw compiler descriptor")?;
            let index = registries.get(arch).context("Missing consumer source")?;
            let staged = index != EXTERNAL;
            let connected = if index.starts_with("sparse+http://127.0.0.1:") {
                "host"
            } else {
                "bridge"
            };
            let mut selected = None;
            for role in Role::ALL {
                let build = qualification.build(target, role)?;
                if let Some(compiler) = selected {
                    ensure!(
                        compiler == &build.compiler,
                        "Consumer compiler changed within the same platform"
                    );
                } else {
                    build
                        .compiler
                        .verify(self.root, target, self.compiler_index, manifest)?;
                    ensure!(
                        compilers.insert(build.compiler.config.clone()),
                        "Reused runtime compiler"
                    );
                    let original = (&build.compiler.engine, &build.compiler.buildx_sha256);
                    ensure!(
                        engine.as_ref().is_none_or(
                            |(machine, hash)| machine == original.0 && hash == original.1
                        ),
                        "Changed Docker engine or Buildx executable"
                    );
                    engine = Some((original.0.clone(), original.1.clone()));
                }
                build.artifact.verify(&Unit {
                    root: Path::new("/source"),
                    role,
                    target,
                    id: &format!("path+file:///source#{}@0.1.0", role.package()),
                })?;
                ensure!(is_sha256(&build.module_sha256), "Invalid SDK module hash");
                build.commands(target, role, connected, &mut used)?;
                ensure!(
                    build.staged == staged
                        && build.cargo_lock.len() <= 1024 * 1024
                        && checksum(&build.cargo_lock) == build.lock_sha256
                        && build.inputs == source(self.root, self.version, role, staged)?
                        && build.serde == linux::serde_pin(&build.cargo_lock)?,
                    "Changed SDK source, serde graph or consumer lock"
                );
                role.verify_lock(self.version, self.checksums, index, &build.cargo_lock)?;
                selected = Some(&build.compiler);
            }
        }
        Ok(())
    }
}
