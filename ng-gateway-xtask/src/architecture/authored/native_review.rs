//! Bind authored native boundaries to current ABI, manual review and test evidence.

use super::{Severity, SourceFinding, NATIVE_SAFETY};
use crate::{
    architecture::{dependency_graph, semantic_receipt::Span as SemanticSpan},
    verify::{
        cases::passed,
        evidence::{bounded_bytes, decode},
        terminal::{ExitPolicy, ProcessFacts, TerminalState},
    },
};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{ErrorKind as StdErrorKind, Read},
    path::{Component, Path, PathBuf},
    process::Command,
    str as std_str,
};
use syn::{Item as RustItem, TraitItemFn, Type};
use toml_edit::{DocumentMut, Item};

const REGISTRY: &str = "ng-gateway-xtask/verification/architecture/native-cases.toml";
const MAXIMUM_INPUT: u64 = 64 * 1024 * 1024;
const CURRENT_CARGO_INPUTS: [&str; 2] = ["Cargo.toml", "Cargo.lock"];

/// Source owners and behavior checks are stable. Positions and hashes are per build.
struct Boundary {
    package: String,
    file: PathBuf,
    members: BTreeMap<String, usize>,
    inputs: BTreeSet<PathBuf>,
    tests: BTreeSet<CargoCase>,
}

fn strings(field: &Item) -> AnyhowResult<Vec<String>> {
    field
        .as_array()
        .context("Expected native contract array")?
        .iter()
        .map(|value| {
            value
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .context("Expected nonempty native contract field")
        })
        .collect()
}

fn boundaries(root: &Path) -> AnyhowResult<Vec<Boundary>> {
    let bytes = checked_bytes(&checked_path(root, Path::new(REGISTRY))?)?;
    let document = std_str::from_utf8(&bytes)?.parse::<DocumentMut>()?;
    let catalogue = document
        .get("cases")
        .and_then(Item::as_table)
        .context("Missing native cases")?;
    let owners = document
        .get("boundary")
        .and_then(Item::as_array_of_tables)
        .context("Missing native owners")?;
    let mut files = BTreeSet::new();
    let mut used = BTreeSet::new();
    let mut result = Vec::new();
    for owner in owners {
        let field = |key: &str| {
            owner
                .get(key)
                .with_context(|| format!("Missing native {key}"))
        };
        let file = PathBuf::from(field("file")?.as_str().context("Native file")?);
        let package = field("package")?
            .as_str()
            .context("Native package")?
            .to_owned();
        ensure!(
            files.insert(file.clone()) && !package.is_empty(),
            "Duplicate native file or empty package"
        );
        let mut members = BTreeMap::new();
        for name in strings(field("members")?)? {
            *members.entry(name).or_default() += 1;
        }
        let inputs = strings(field("inputs")?)?
            .into_iter()
            .map(PathBuf::from)
            .collect::<BTreeSet<_>>();
        let mut tests = BTreeSet::new();
        for key in strings(field("tests")?)? {
            let definition = strings(catalogue.get(&key).context("Unregistered native test")?)?;
            let [package, target, source, case] = <[String; 4]>::try_from(definition)
                .map_err(|_| anyhow::anyhow!("Invalid native case {key}"))?;
            ensure!(
                tests.insert(CargoCase {
                    package,
                    target,
                    source: source.into(),
                    case
                }),
                "Repeated native test {key}"
            );
            used.insert(key);
        }
        ensure!(
            !inputs.is_empty() && !tests.is_empty() && !members.is_empty(),
            "Incomplete native contract for {}",
            file.display()
        );
        result.push(Boundary {
            package,
            file,
            members,
            inputs,
            tests,
        });
    }
    ensure!(
        !result.is_empty() && used.len() == catalogue.len(),
        "Unowned native checks"
    );
    Ok(result)
}

fn member_name(bytes: &[u8]) -> AnyhowResult<String> {
    let source = std_str::from_utf8(bytes)?;
    if let Ok(method) = syn::parse_str::<TraitItemFn>(source) {
        return Ok(method.sig.ident.to_string());
    }
    let name = match syn::parse_str::<RustItem>(source)? {
        RustItem::Fn(function) => function.sig.ident.to_string(),
        RustItem::Struct(structure) => structure.ident.to_string(),
        RustItem::Type(alias) => alias.ident.to_string(),
        RustItem::Impl(implementation) => {
            let (contract, _) = implementation
                .trait_
                .context("Expected unsafe trait implementation")?;
            let Type::Path(ty) = *implementation.self_ty else {
                anyhow::bail!("Unnamed native implementation")
            };
            format!(
                "{}.{}",
                contract.segments.last().context("Trait name")?.ident,
                ty.path.segments.last().context("Type name")?.ident
            )
        }
        _ => anyhow::bail!("Unsupported native owner"),
    };
    Ok(name)
}

/// One registered native or independent rule witness, identified before compilation.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(deny_unknown_fields)]
pub(crate) struct CargoCase {
    pub(crate) package: String,
    pub(crate) target: String,
    pub(crate) source: PathBuf,
    pub(crate) case: String,
}

pub(super) fn by_owner(root: &Path) -> AnyhowResult<BTreeMap<PathBuf, BTreeSet<CargoCase>>> {
    Ok(boundaries(root)?
        .into_iter()
        .map(|owner| (owner.file, owner.tests))
        .collect())
}

pub(crate) fn declarations(root: &Path) -> AnyhowResult<BTreeSet<CargoCase>> {
    let cases: BTreeSet<_> = by_owner(root)?.into_values().flatten().collect();
    ensure!(!cases.is_empty(), "No native behavior cases");
    Ok(cases)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CurrentTests {
    schema_version: u8,
    cargo_events: Artifact,
    cases: Vec<CurrentTest>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CurrentTest {
    declaration: CargoCase,
    witness: TestWitness,
}

#[derive(Deserialize)]
struct CargoArtifact {
    manifest_path: PathBuf,
    executable: PathBuf,
    target: CargoTarget,
}

#[derive(Deserialize)]
struct CargoTarget {
    name: String,
    kind: Vec<String>,
    src_path: PathBuf,
}

#[derive(Clone, Copy, Deserialize, Ord, PartialOrd, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Span {
    start: usize,
    end: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::architecture) struct Artifact {
    pub(super) path: PathBuf,
    pub(super) sha256: String,
    #[serde(default)]
    pub(super) bytes: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::architecture) struct TestWitness {
    pub(super) case: String,
    pub(in crate::architecture) terminal: Artifact,
    pub(in crate::architecture) executable: Artifact,
    pub(in crate::architecture) build: Artifact,
}

#[derive(Deserialize)]
struct Terminal {
    state: TerminalState,
    #[serde(flatten)]
    facts: ProcessFacts,
    cwd: PathBuf,
    target: PathBuf,
    argv: Vec<String>,
    log: Artifact,
    #[serde(default)]
    native_images: Vec<Artifact>,
}

#[derive(Deserialize)]
struct Build {
    schema_version: u8,
    suite: String,
    root: PathBuf,
    target: PathBuf,
    profile: String,
    feature_selection: String,
    toolchain: String,
    cargo_lock_sha256: String,
    cargo_events_sha256: Option<String>,
    inputs_sha256: BTreeMap<PathBuf, Option<String>>,
    executables_sha256: BTreeMap<PathBuf, String>,
    #[serde(default)]
    native_images_sha256: BTreeMap<PathBuf, String>,
}

#[derive(Default, Serialize)]
pub(super) struct Summary {
    accepted: Vec<Accepted>,
    pub(super) rejected: Vec<Rejected>,
    unreviewed_sites: usize,
}

impl Summary {
    /// Compare only the exact positions and attributed sites with the authored inventory.
    pub(super) fn accepted_sites(&self) -> impl Iterator<Item = (&Path, usize, usize, usize)> {
        self.accepted.iter().map(|item| {
            (
                item.file.as_path(),
                item.item.start,
                item.item.end,
                item.sites,
            )
        })
    }
}

#[derive(Serialize)]
struct Accepted {
    file: PathBuf,
    item: Span,
    owner: String,
    cases: Vec<String>,
    sites: usize,
}

#[derive(Serialize)]
pub(super) struct Rejected {
    file: PathBuf,
    item: Span,
    reason: String,
}

/// Share only the authenticated build catalogue. Each approval still checks its own
/// program, process, terminal, input files and required behaviors.
pub(in crate::architecture) struct Witnesses {
    pub(in crate::architecture) tests: BTreeMap<CargoCase, TestWitness>,
    pub(in crate::architecture) compiler: String,
    originals: Option<(Artifact, Artifact)>,
}

impl Witnesses {
    /// No witness may cross a replacement of the catalogue or its original event stream.
    pub(super) fn verify_current(&self, root: &Path) -> AnyhowResult<()> {
        if let Some((catalogue, events)) = &self.originals {
            catalogue.verified_path(root)?;
            events.verified_path(root)?;
        }
        Ok(())
    }
}

pub(super) fn apply(
    root: &Path,
    findings: &mut [SourceFinding<'_>],
    pending_macro_items: &BTreeSet<(&Path, SemanticSpan)>,
    observations: &Witnesses,
) -> AnyhowResult<Summary> {
    let mut summary = Summary {
        unreviewed_sites: findings
            .iter()
            .filter(|x| x.finding.rule_id == NATIVE_SAFETY)
            .count(),
        ..Summary::default()
    };
    let path = root.join(REGISTRY);
    match path.symlink_metadata() {
        Ok(stat) => ensure!(
            stat.is_file(),
            "Native review registry is not a regular file"
        ),
        Err(error) if error.kind() == StdErrorKind::NotFound => return Ok(summary),
        Err(error) => return Err(error).context("Read native review registry metadata"),
    }
    let contracts = boundaries(root)?;
    let mut items: BTreeMap<(&Path, Span), Vec<usize>> = BTreeMap::new();
    for (index, finding) in findings.iter().enumerate() {
        if let Some(item) = finding.finding.native_item {
            let span = Span {
                start: item.byte_start,
                end: item.byte_end,
            };
            items.entry((&finding.file, span)).or_default().push(index);
        }
    }
    let mut verified = Vec::new();
    for mut contract in contracts {
        let file = &contract.file;
        let source = checked_bytes(&checked_path(root, file)?)?;
        let mut selected = Vec::new();
        for ((path, item), indices) in &items {
            if *path != file {
                continue;
            }
            let bytes = source
                .get(item.start..item.end)
                .context("Native item outside its authored file")?;
            let name = member_name(bytes)
                .with_context(|| format!("Inspect {} at {}", file.display(), item.start))?;
            let key = format!("{name}/{}", indices.len());
            let Some(count) = contract.members.get_mut(&key) else {
                continue;
            };
            ensure!(
                *count > 0,
                "Ambiguous native declaration {key} in {}",
                file.display()
            );
            *count -= 1;
            selected.push((*item, indices, name));
        }
        // The first pass obtains the test macro inventory. Unresolved items are never
        // admitted and must stay visible until their compiled expansions arrive.
        let unresolved: Vec<_> = contract
            .members
            .iter()
            .filter(|(_, count)| **count != 0)
            .collect();
        if !unresolved.is_empty() {
            summary.rejected.push(Rejected {
                file: file.clone(),
                item: Span { start: 0, end: 0 },
                reason: format!("Missing or changed native owners: {unresolved:?}"),
            });
        }
        let verification =
            contract.verify(root, &observations.compiler, &source, &observations.tests);
        for (item, indices, name) in selected {
            let check = (|| {
                ensure!(
                    indices
                        .iter()
                        .all(|&i| findings[i].package == contract.package),
                    "Native package mismatch"
                );
                ensure!(
                    !pending_macro_items.contains(&(
                        file.as_path(),
                        SemanticSpan {
                            start: item.start,
                            end: item.end
                        }
                    )),
                    "Native owner has an unresolved native macro candidate"
                );
                if let Err(cause) = &verification {
                    anyhow::bail!("{cause:#}");
                }
                Ok::<_, AnyhowError>(())
            })();
            match check {
                Ok(()) => {
                    verified.extend(indices.iter().copied());
                    summary.accepted.push(Accepted {
                        file: file.clone(),
                        item,
                        owner: name,
                        cases: contract
                            .tests
                            .iter()
                            .map(|case| case.case.clone())
                            .collect(),
                        sites: indices.len(),
                    });
                }
                Err(error) => summary.rejected.push(Rejected {
                    file: file.clone(),
                    item,
                    reason: format!("{error:#}"),
                }),
            }
        }
    }
    summary.unreviewed_sites -= verified.len();
    for index in verified {
        findings[index].finding.severity = Severity::Verified;
        findings[index].finding.reason =
            "Current native boundary, ABI inputs and exact test receipts";
    }
    Ok(summary)
}

pub(in crate::architecture) fn current_tests(
    root: &Path,
    catalogue: Option<&Path>,
) -> AnyhowResult<Witnesses> {
    let Some(path) = catalogue else {
        return Ok(Witnesses {
            tests: BTreeMap::new(),
            compiler: String::new(),
            originals: None,
        });
    };
    let relative = path
        .strip_prefix(root)
        .context("Current native tests must use this checkout")?;
    match path.symlink_metadata() {
        Err(error) if error.kind() == StdErrorKind::NotFound => {
            return Err(error).context("Missing current native test catalogue")
        }
        result => result.context("Read the current native test catalogue")?,
    };
    let bytes = bounded_bytes(&checked_path(root, relative)?, MAXIMUM_INPUT)?;
    let original = Artifact {
        path: relative.into(),
        sha256: hex::encode(Sha256::digest(&bytes)),
        bytes: Some(bytes.len() as u64),
    };
    let run: CurrentTests =
        serde_json::from_slice(&bytes).context("Decode native review or witness")?;
    ensure!(
        run.schema_version == 1,
        "Unsupported current native test catalogue version"
    );
    ensure!(!run.cases.is_empty(), "Empty current native test catalogue");
    let manifest = checked_bytes(&checked_path(root, Path::new("Cargo.toml"))?)?;
    let manifest = std_str::from_utf8(&manifest)?.parse::<DocumentMut>()?;
    let release = manifest
        .get("profile")
        .and_then(|profile| profile.get("release"))
        .context("Current native tests have no workspace Release profile")?;
    ensure!(
        release.get("panic").and_then(Item::as_str) == Some("abort")
            && release.get("opt-level").and_then(Item::as_str) == Some("s")
            && release.get("codegen-units").and_then(Item::as_integer) == Some(1)
            && release
                .get("lto")
                .is_some_and(|lto| { lto.as_bool() == Some(true) || lto.as_str() == Some("fat") }),
        "Current native tests use a different workspace Release configuration"
    );
    let raw = bounded_bytes(&checked_path(root, &run.cargo_events.path)?, MAXIMUM_INPUT)?;
    ensure!(
        run.cargo_events.bytes.is_none_or(|n| n == raw.len() as u64),
        "Changed compiler events length"
    );
    expect_digest(&raw, &run.cargo_events.sha256)?;
    let mut products = BTreeMap::new();
    let mut finished = false;
    for line in std_str::from_utf8(&raw)?.lines() {
        ensure!(!finished, "Unexpected output after Cargo build completion");
        let event: Value = decode(line.as_bytes())?;
        if event["reason"] == "build-finished" {
            ensure!(event["success"] == true, "The current Cargo build failed");
            finished = true;
        } else if event["reason"] == "compiler-artifact"
            && event["profile"]["test"] == true
            && event["executable"].is_string()
        {
            let artifact: CargoArtifact = serde_json::from_value(event)?;
            ensure!(
                products
                    .insert(artifact.executable.clone(), artifact)
                    .is_none(),
                "Repeated native test executable"
            );
        }
    }
    ensure!(
        finished,
        "The current Cargo events lack a successful terminal"
    );
    let mut verified = BTreeMap::new();
    for CurrentTest {
        declaration,
        witness,
    } in run.cases
    {
        let executable = root.join(&witness.executable.path);
        let product = products
            .get(&executable)
            .context("The current witness is absent from its Cargo test build")?;
        let relative_manifest = product
            .manifest_path
            .strip_prefix(root)
            .context("The current Cargo manifest escaped the checkout")?;
        let manifest = checked_bytes(&checked_path(root, relative_manifest)?)?;
        let package = std_str::from_utf8(&manifest)?.parse::<DocumentMut>()?;
        let target = if product
            .target
            .kind
            .iter()
            .any(|kind| matches!(kind.as_str(), "test" | "bin" | "example" | "bench"))
        {
            product.target.name.as_str()
        } else {
            "lib"
        };
        let build: Build = checked_json(&witness.build.verified_path(root)?)?;
        ensure!(
            package["package"]["name"].as_str() == Some(declaration.package.as_str())
                && target == declaration.target
                && product.target.src_path == checked_path(root, &declaration.source)?
                && witness.case == declaration.case
                && build.cargo_events_sha256.as_deref() == Some(run.cargo_events.sha256.as_str()),
            "The current witness does not match its exact Cargo declaration"
        );
        ensure!(
            verified.insert(declaration, witness).is_none(),
            "The current native case appears twice"
        );
    }
    Ok(Witnesses {
        tests: verified,
        compiler: current_compiler(root)?,
        originals: Some((original, run.cargo_events)),
    })
}

pub(in crate::architecture) fn current_compiler(root: &Path) -> AnyhowResult<String> {
    let output = Command::new("rustc")
        .arg("-vV")
        .current_dir(root)
        .output()?;
    ensure!(output.status.success(), "Read the native review compiler");
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

impl Boundary {
    fn verify(
        &self,
        root: &Path,
        compiler: &str,
        source: &[u8],
        witnesses: &BTreeMap<CargoCase, TestWitness>,
    ) -> AnyhowResult<()> {
        ensure!(
            !dependency_graph::is_pure_layer(&self.package),
            "Pure layer cannot admit a native boundary"
        );
        for test in &self.tests {
            ensure!(
                witnesses.contains_key(test),
                "Current exact test still required: {}/{} {}",
                test.package,
                test.target,
                test.case
            );
        }
        let mut identities =
            BTreeMap::from([(self.file.as_path(), hex::encode(Sha256::digest(source)))]);
        for path in &self.inputs {
            ensure!(
                !CURRENT_CARGO_INPUTS
                    .iter()
                    .any(|input| path == Path::new(input)),
                "Cargo identity belongs to the build"
            );
            let bytes = checked_bytes(&checked_path(root, path)?)?;
            identities.insert(path.as_path(), hex::encode(Sha256::digest(bytes)));
        }
        let inputs = identities
            .iter()
            .map(|(path, sha)| (*path, sha.as_str()))
            .collect();
        for test in &self.tests {
            witnesses
                .get(test)
                .context("Missing native case")?
                .verify(root, compiler, &inputs)
                .context("ABI evidence changed or native test is invalid")?;
        }
        Ok(())
    }
}

impl TestWitness {
    pub(in crate::architecture) fn verify(
        &self,
        root: &Path,
        compiler: &str,
        inputs: &BTreeMap<&Path, &str>,
    ) -> AnyhowResult<()> {
        ensure!(
            !self.case.trim().is_empty() && !self.case.contains(['\r', '\n']),
            "Invalid test case"
        );
        let executable = self.executable.verified_path(root)?;
        let terminal_path = self.terminal.verified_path(root)?;
        let terminal: Terminal = checked_json(&terminal_path)?;
        ensure!(
            terminal.state == TerminalState::Passed
                && terminal.facts.verdict(ExitPolicy::Command)? == TerminalState::Passed
                && terminal.cwd == root,
            "Witness did not complete successfully in this workspace"
        );
        let mut expected = vec![
            executable.to_str().context("Non-UTF8 native test")?,
            self.case.as_str(),
            "--exact",
            "--test-threads=1",
        ];
        if !terminal.native_images.is_empty() {
            expected.extend(["--ignored", "--show-output"]);
        }
        ensure!(
            terminal.argv == expected,
            "Witness ran another executable or test"
        );
        let output = terminal.log.verified_log(root)?;
        ensure!(
            passed(std_str::from_utf8(&output)?, &self.case),
            "Witness did not report passing the exact named test"
        );
        if self.case == "southward::ingress::tests::native_driver::actual_core_southward_collector_owns_native_channel_and_transported_value" {
            ensure!(std_str::from_utf8(&output)?.lines().any(|line| line.trim_start().starts_with("OBSERVED_CORE_MODBUS_C_ABI\t")),
                    "Native Modbus witness lacks the original transported value");
        }
        let build_path = self.build.verified_path(root)?;
        let native_release = build_path.with_file_name("artifacts").join("release");
        let build: Build = checked_json(&build_path)?;
        ensure!(
            build.schema_version == 1
                && build.suite == "foundation"
                && build.root == root
                && build.target == terminal.target
                && executable.starts_with(build.target.join("release"))
                && build.profile == "release"
                && build.feature_selection == "all-features"
                && build.toolchain == compiler,
            "Witness build uses another workspace, target, profile or compiler"
        );
        ensure!(
            build.executables_sha256.get(&executable) == Some(&self.executable.sha256),
            "Witness executable differs from its build manifest"
        );
        ensure!(
            terminal.argv.iter().any(|argument| argument == "--ignored")
                != terminal.native_images.is_empty(),
            "An explicitly enabled native witness must bind its loaded images"
        );
        let mut observed = BTreeSet::new();
        for image in terminal.native_images {
            let path = image.verified_path(root)?;
            ensure!(
                path.parent() == Some(native_release.as_path())
                    && build.native_images_sha256.get(&path) == Some(&image.sha256)
                    && observed.insert(path),
                "Witness native image differs from its build manifest"
            );
        }
        for path in CURRENT_CARGO_INPUTS
            .into_iter()
            .chain(["rust-toolchain.toml"])
        {
            let path = Path::new(path);
            let identity = build
                .inputs_sha256
                .get(path)
                .and_then(Option::as_deref)
                .with_context(|| format!("Witness build omits {}", path.display()))?;
            ensure!(
                path != Path::new("Cargo.lock") || build.cargo_lock_sha256 == identity,
                "Witness build lock metadata is inconsistent"
            );
            expect_digest(&checked_bytes(&checked_path(root, path)?)?, identity)
                .with_context(|| format!("Witness build input changed: {}", path.display()))?;
        }
        for (input, digest) in inputs {
            ensure!(
                build.inputs_sha256.get(*input).and_then(Option::as_deref) == Some(*digest),
                "Witness build uses different authored or ABI bytes for {}",
                input.display()
            );
        }
        Ok(())
    }
}

impl Artifact {
    pub(in crate::architecture) fn verified_path(&self, root: &Path) -> AnyhowResult<PathBuf> {
        let path = checked_path(root, &self.path)?;
        let mut file = File::open(&path)?;
        if let Some(bytes) = self.bytes {
            ensure!(file.metadata()?.len() == bytes, "Changed artifact length");
        }
        let mut state = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            state.update(&buffer[..read]);
        }
        let hash = hex::encode(state.finalize());
        ensure!(
            hash == self.sha256,
            "Artifact changed: {}",
            self.path.display()
        );
        Ok(path)
    }

    pub(super) fn verified_log(&self, root: &Path) -> AnyhowResult<Vec<u8>> {
        let relative = self
            .path
            .strip_prefix(root)
            .context("Witness log is outside the workspace")?;
        let output = checked_bytes(&checked_path(root, relative)?)?;
        ensure!(
            self.bytes.is_none_or(|bytes| output.len() as u64 == bytes),
            "Changed witness length"
        );
        expect_digest(&output, &self.sha256)?;
        Ok(output)
    }
}

fn checked_path(root: &Path, relative: &Path) -> AnyhowResult<PathBuf> {
    ensure!(
        !relative.as_os_str().is_empty()
            && relative
                .components()
                .all(|component| matches!(component, Component::Normal(_))),
        "Review path must be a relative workspace file"
    );
    let path = root.join(relative);
    ensure!(
        path.canonicalize()? == path && path.symlink_metadata()?.is_file(),
        "Review references an aliased or nonregular file"
    );
    Ok(path)
}

fn checked_bytes(path: &Path) -> AnyhowResult<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAXIMUM_INPUT + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        u64::try_from(bytes.len())? <= MAXIMUM_INPUT,
        "Review input exceeds the verifier limit"
    );
    Ok(bytes)
}

fn checked_json<T: DeserializeOwned>(path: &Path) -> AnyhowResult<T> {
    serde_json::from_slice(&checked_bytes(path)?).context("Decode native review or witness")
}

fn expect_digest(bytes: &[u8], digest: &str) -> AnyhowResult<()> {
    ensure!(
        hex::encode(Sha256::digest(bytes)) == digest,
        "Checksum differs"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{apply, current_compiler, current_tests, passed, REGISTRY};
    use crate::architecture::{
        authored::{inspect_imports, SourceFinding},
        semantic_receipt::Span as SemanticSpan,
    };
    use anyhow::{ensure, Context, Result as AnyhowResult};
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::{
        collections::{BTreeMap, BTreeSet},
        fs,
        path::{Path, PathBuf},
        process::Command,
    };
    use tempfile::TempDir;

    #[test]
    fn verifies_named_test_output() {
        let name = "native_callback";
        let header = "running 1 test\ntest native_callback ... ";
        let summary =
            "\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;";
        for (status, expected) in [
            ("ok", true),
            ("native sink closed\nok", true),
            ("native sink closed\nFAILED\nok", false),
            ("FAILED\nok", false),
            ("native sink closed\nok\nok", false),
        ] {
            let log = format!("{header}{status}{summary}");
            assert_eq!(passed(&log, name), expected, "{log}");
            assert!(!passed(&log, "some_other_case"));
        }
    }

    /// A real compiled case binds both sites of its native item, and ABI drift revokes that review.
    #[test]
    fn rejects_stale_native_review() -> AnyhowResult<()> {
        let folder = TempDir::new()?;
        let root = folder.path().canonicalize()?;
        let source_path = root.join("native.rs");
        let source = r#"
use std::{
    io::{self, Result as StdResult, Write},
    ptr,
};

unsafe extern "C" fn observe(value: *const u8) -> u8 {
    unsafe { value.read() }
}

fn unreviewed_identity(value: &u8) -> u8 {
    unsafe { ptr::from_ref(value).read() }
}

#[test]
fn observe_valid_pointer() -> StdResult<()> {
    io::stdout().write_all(b"native witness inspected one borrowed value\n")?;
    let value = 17;
    assert_eq!(unsafe { observe(&value) }, unreviewed_identity(&value));
    Ok(())
}
"#;
        fs::write(&source_path, source)?;
        fs::write(
            root.join("Cargo.toml"),
            concat!(
                "[package]\nname = \"ng-gateway-native\"\nversion = \"0.0.0\"\n",
                "[lib]\npath = \"native.rs\"\n",
                "[profile.release]\npanic = \"abort\"\nopt-level = \"s\"\n",
                "codegen-units = 1\nlto = true\n",
            ),
        )?;
        let abi = root.join("native.h");
        fs::write(&abi, "unsigned char observe(const unsigned char *);\n")?;
        fs::write(root.join("Cargo.lock"), "version = 4\n")?;
        fs::write(
            root.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.99.1\"\n",
        )?;
        let target = root.join("cargo-target");
        fs::create_dir_all(target.join("release"))?;
        let executable_path = "cargo-target/release/witness";
        let executable = root.join(executable_path);
        let compiled = Command::new("rustc")
            .current_dir(&root)
            .args(["--test", "--edition=2021", "-O", "native.rs", "-o"])
            .arg(&executable)
            .output()?;
        ensure!(
            compiled.status.success(),
            "Compile native witness: {}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        let witnessed = Command::new(&executable)
            .current_dir(&root)
            .args(["observe_valid_pointer", "--exact", "--test-threads=1"])
            .output()?;
        ensure!(witnessed.status.success(), "Run named native witness");
        let fingerprint = |path: &str| -> AnyhowResult<String> {
            Ok(hex::encode(Sha256::digest(fs::read(root.join(path))?)))
        };
        fs::write(root.join("case.log"), witnessed.stdout)?;
        fs::write(
            root.join("case.json"),
            serde_json::to_vec(&json!({
                "termination_signal":null,"external_signal":null,"runner_error":null,"cleanup_error":null,"environment_stop":null,
                "term_sent":false,"kill_sent":false,"unretired_group_members_after_leader_exit":[],
                "state": "PASSED", "exit_code": witnessed.status.code(), "cwd": root, "target": target,
                "argv": [executable.to_str().context("non-UTF-8 fixture path")?, "observe_valid_pointer", "--exact", "--test-threads=1"],
                "log": {"path": root.join("case.log"), "sha256": fingerprint("case.log")?},
            }))?,
        )?;
        let source_sha = fingerprint("native.rs")?;
        let abi_sha = fingerprint("native.h")?;
        let exe_sha = fingerprint(executable_path)?;
        let lock_sha = fingerprint("Cargo.lock")?;
        let events = root.join("cargo-artifacts.stdout");
        fs::write(
            &events,
            format!(
                "{}\n{}\n",
                json!({
                    "reason": "compiler-artifact", "executable": executable,
                    "manifest_path": root.join("Cargo.toml"), "profile": {"test": true},
                    "target": {"name": "ng_gateway_native", "kind": ["lib"], "src_path": source_path},
                }),
                json!({"reason": "build-finished", "success": true})
            ),
        )?;
        let cargo_events_sha = fingerprint("cargo-artifacts.stdout")?;
        let executables = BTreeMap::from([(executable, exe_sha.clone())]);
        fs::write(
            root.join("build.json"),
            serde_json::to_vec(&json!({
                "schema_version": 1, "suite": "foundation", "root": root, "target": target,
                "profile": "release", "feature_selection": "all-features",
                "toolchain": current_compiler(&root)?, "cargo_lock_sha256": lock_sha,
                "cargo_events_sha256": cargo_events_sha,
                "executables_sha256": executables,
                "inputs_sha256": {
                    "native.rs": source_sha, "native.h": abi_sha,
                    "Cargo.toml": fingerprint("Cargo.toml")?,
                    "Cargo.lock": lock_sha,
                    "rust-toolchain.toml": fingerprint("rust-toolchain.toml")?,
                    "retired.rs": null,
                }
            }))?,
        )?;
        let observations = || -> AnyhowResult<Vec<_>> {
            Ok(inspect_imports(source)?
                .into_iter()
                .map(|finding| SourceFinding {
                    package: "ng-gateway-native",
                    file: PathBuf::from("native.rs"),
                    finding,
                })
                .collect())
        };
        let mut findings = observations()?;
        let item = findings
            .iter()
            .find_map(|row| row.finding.native_item)
            .context("missing native item")?;
        let records = root.join(REGISTRY);
        fs::create_dir_all(records.parent().context("missing registry parent")?)?;
        let case = json!({
            "package": "ng-gateway-native", "target": "lib", "source": "native.rs",
            "case": "observe_valid_pointer"
        });
        fs::write(
            records,
            r#"[cases]
observe = ["ng-gateway-native","lib","native.rs","observe_valid_pointer"]
[[boundary]]
file = "native.rs"
package = "ng-gateway-native"
members = ["observe/2"]
inputs = ["native.h"]
tests = ["observe"]
"#,
        )?;
        let pending = BTreeSet::from([(
            Path::new("native.rs"),
            SemanticSpan {
                start: item.byte_start,
                end: item.byte_end,
            },
        )]);
        let empty = current_tests(&root, None)?;
        let waiting = apply(&root, &mut findings, &pending, &empty)?;
        assert!(waiting.accepted.is_empty());
        assert_eq!(waiting.unreviewed_sites, 3);
        assert!(waiting.rejected[0]
            .reason
            .contains("unresolved native macro"));

        let missing = apply(&root, &mut observations()?, &BTreeSet::new(), &empty)?;
        assert!(missing.accepted.is_empty());
        assert!(missing.rejected[0].reason.contains("Current exact test"));
        let current = root.join("target/foundation/current");
        fs::create_dir_all(&current)?;
        fs::write(
            current.join("native-tests.json"),
            serde_json::to_vec(&json!({
                "schema_version": 1,
                "cargo_events": {"path": "cargo-artifacts.stdout", "sha256": cargo_events_sha},
                "cases": [{"declaration": case, "witness": {
                    "case": "observe_valid_pointer",
                    "terminal": {"path": "case.json", "sha256": fingerprint("case.json")?},
                    "executable": {"path": executable_path, "sha256": exe_sha},
                    "build": {"path": "build.json", "sha256": fingerprint("build.json")?},
                }}],
            }))?,
        )?;
        let catalogue = current.join("native-tests.json");
        let selected = current_tests(&root, Some(&catalogue))?;
        let verified = apply(&root, &mut findings, &BTreeSet::new(), &selected)?;
        assert_eq!(
            verified.accepted.len(),
            1,
            "{:?}",
            verified
                .rejected
                .iter()
                .map(|rejection| &rejection.reason)
                .collect::<Vec<_>>()
        );
        assert_eq!(verified.accepted[0].sites, 2);
        assert_eq!(verified.unreviewed_sites, 1);

        fs::write(
            root.join("Cargo.lock"),
            "version = 4\n# Changed after compilation\n",
        )?;
        let stale_build = apply(&root, &mut observations()?, &BTreeSet::new(), &selected)?;
        assert!(stale_build.accepted.is_empty());
        assert!(stale_build.rejected[0]
            .reason
            .contains("Witness build input changed: Cargo.lock"));
        fs::write(root.join("Cargo.lock"), "version = 4\n")?;

        fs::write(abi, "unsigned long observe(const unsigned char *);\n")?;
        let stale = apply(&root, &mut observations()?, &BTreeSet::new(), &selected)?;
        assert!(stale.accepted.is_empty());
        assert_eq!(stale.rejected.len(), 1);
        assert_eq!(stale.unreviewed_sites, 3);
        assert!(stale.rejected[0].reason.contains("ABI evidence changed"));
        selected.verify_current(&root)?;
        fs::write(catalogue, b"{}")?;
        assert!(
            selected.verify_current(&root).is_err(),
            "Substituted current catalogue"
        );
        Ok(())
    }
}
