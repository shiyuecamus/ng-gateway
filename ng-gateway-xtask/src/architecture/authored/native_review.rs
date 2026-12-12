//! Bind authored native boundaries to current ABI, manual review and test evidence.

use super::{SourceFinding, NATIVE_SAFETY};
use crate::architecture::{dependency_graph, semantic_receipt::Span as SemanticSpan};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::File,
    io::{ErrorKind as StdErrorKind, Read},
    path::{Component, Path, PathBuf},
    process::Command,
    str as std_str,
};
use toml_edit::{DocumentMut, Item};

const REGISTRY: &str = "ng-gateway-xtask/verification/architecture/native-boundary-reviews.json";
const MAXIMUM_INPUT: u64 = 64 * 1024 * 1024;
const CURRENT_CARGO_INPUTS: [&str; 2] = ["Cargo.toml", "Cargo.lock"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registry {
    schema_version: u8,
    reviews: Vec<Review>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Review {
    package: String,
    file: PathBuf,
    source_sha256: String,
    item: Span,
    item_sha256: String,
    sites: Vec<Span>,
    protocol: String,
    responsible_owner: String,
    reviewed_by: String,
    representation: String,
    retirement: String,
    unwind: String,
    abi_inputs: Vec<Artifact>,
    tests: Vec<CargoCase>,
}

#[derive(Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(deny_unknown_fields)]
pub(super) struct CargoCase {
    package: String,
    target: String,
    source: PathBuf,
    pub(super) case: String,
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
pub(super) struct Artifact {
    pub(super) path: PathBuf,
    pub(super) sha256: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TestWitness {
    pub(super) case: String,
    pub(super) terminal: Artifact,
    pub(super) executable: Artifact,
    pub(super) build: Artifact,
}

#[derive(Deserialize)]
struct Terminal {
    state: String,
    exit_code: Option<i32>,
    cwd: PathBuf,
    target: PathBuf,
    argv: Vec<String>,
    log: Artifact,
    #[serde(default)]
    native_images: Vec<Artifact>,
    image_allocations: Option<Artifact>,
}

#[derive(Deserialize)]
struct Build {
    schema_version: u8,
    phase: String,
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
    rejected: Vec<Rejected>,
    unreviewed_sites: usize,
}

#[derive(Serialize)]
struct Accepted {
    file: PathBuf,
    item: Span,
    reviewer: String,
    cases: Vec<String>,
    sites: usize,
}

#[derive(Serialize)]
struct Rejected {
    file: PathBuf,
    item: Span,
    reason: String,
}

pub(super) fn apply(
    root: &Path,
    findings: &mut [SourceFinding<'_>],
    pending_macro_items: &BTreeSet<(&Path, SemanticSpan)>,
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
    let registry: Registry = checked_json(&checked_path(root, Path::new(REGISTRY))?)?;
    ensure!(
        registry.schema_version == 2,
        "Unsupported native review registry version"
    );
    let witnesses = current_tests(root)?;
    let compiler = current_compiler(root)?;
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
    let mut keys = BTreeMap::new();
    for review in &registry.reviews {
        *keys
            .entry((review.file.as_path(), review.item))
            .or_insert(0usize) += 1;
    }
    // Store every validated index until the immutable file keys are no longer borrowed.
    let mut verified = Vec::new();
    for review in &registry.reviews {
        let key = (review.file.as_path(), review.item);
        let checked = (|| {
            ensure!(keys[&key] == 1, "Review repeats the authored boundary");
            let macro_item = SemanticSpan {
                start: review.item.start,
                end: review.item.end,
            };
            ensure!(
                !pending_macro_items.contains(&(review.file.as_path(), macro_item)),
                "Review item has an unresolved native macro candidate"
            );
            let observed = items
                .get(&key)
                .context("Review has no current authored item")?;
            review.verify(root, &compiler, findings, observed, &witnesses)?;
            Ok::<_, AnyhowError>(observed)
        })();
        match checked {
            Ok(indices) => {
                verified.extend(indices.iter().copied());
                summary.accepted.push(Accepted {
                    file: review.file.clone(),
                    item: review.item,
                    reviewer: review.reviewed_by.clone(),
                    cases: review.tests.iter().map(|test| test.case.clone()).collect(),
                    sites: indices.len(),
                });
            }
            Err(error) => summary.rejected.push(Rejected {
                file: review.file.clone(),
                item: review.item,
                reason: format!("{error:#}"),
            }),
        }
    }
    summary.unreviewed_sites -= verified.len();
    for index in verified {
        findings[index].finding.severity = "verified";
        findings[index].finding.reason = "Current manual native review and exact test receipts";
    }
    Ok(summary)
}

pub(super) fn current_tests(root: &Path) -> AnyhowResult<BTreeMap<CargoCase, TestWitness>> {
    let default = root.join("target/phase-01/current/native-tests.json");
    let path = env::var_os("NG_GATEWAY_P01_CURRENT_NATIVE_TESTS").map_or(default, PathBuf::from);
    let relative = path
        .strip_prefix(root)
        .context("Current native tests must use this checkout")?;
    match path.symlink_metadata() {
        Err(error) if error.kind() == StdErrorKind::NotFound => return Ok(BTreeMap::new()),
        result => result.context("Read the current native test catalogue")?,
    };
    let run: CurrentTests = checked_json(&checked_path(root, relative)?)?;
    ensure!(
        run.schema_version == 1,
        "Unsupported current native test catalogue version"
    );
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
    let raw = checked_bytes(&run.cargo_events.verified_path(root)?)?;
    let mut products = BTreeMap::new();
    let mut finished = false;
    for line in std_str::from_utf8(&raw)?.lines() {
        ensure!(!finished, "Unexpected output after Cargo build completion");
        let event: Value = serde_json::from_str(line)?;
        if event["reason"] == "build-finished" {
            ensure!(event["success"] == true, "The current Cargo build failed");
            finished = true;
        } else if event["reason"] == "compiler-artifact"
            && event["profile"]["test"] == true
            && event["executable"].is_string()
        {
            let artifact: CargoArtifact = serde_json::from_value(event)?;
            products.insert(artifact.executable.clone(), artifact);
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
    Ok(verified)
}

pub(super) fn current_compiler(root: &Path) -> AnyhowResult<String> {
    let output = Command::new("rustc")
        .arg("-vV")
        .current_dir(root)
        .output()?;
    ensure!(output.status.success(), "Read the native review compiler");
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

impl Review {
    fn verify(
        &self,
        root: &Path,
        compiler: &str,
        findings: &[SourceFinding<'_>],
        observed: &[usize],
        witnesses: &BTreeMap<CargoCase, TestWitness>,
    ) -> AnyhowResult<()> {
        ensure!(
            [
                self.protocol.as_str(),
                self.responsible_owner.as_str(),
                self.reviewed_by.as_str(),
                self.representation.as_str(),
                self.retirement.as_str(),
                self.unwind.as_str(),
            ]
            .iter()
            .all(|field| !field.trim().is_empty()),
            "Review lacks a protocol, owner, reviewer or safety reasoning"
        );
        ensure!(
            !self.abi_inputs.is_empty() && !self.tests.is_empty(),
            "Review lacks ABI or behavior evidence"
        );
        ensure!(
            observed
                .iter()
                .all(|&index| findings[index].package == self.package),
            "Review names another Cargo package"
        );
        ensure!(
            !dependency_graph::is_pure_layer(&self.package),
            "Pure layer cannot admit a native boundary"
        );
        let published: BTreeSet<_> = self.sites.iter().copied().collect();
        let actual: BTreeSet<_> = observed
            .iter()
            .map(|&index| {
                let finding = &findings[index].finding;
                Span {
                    start: finding.byte_start,
                    end: finding.byte_end,
                }
            })
            .collect();
        ensure!(
            published.len() == self.sites.len() && actual == published,
            "Review must cover the complete item's unsafe sites exactly once"
        );
        let source = checked_bytes(&checked_path(root, &self.file)?)?;
        expect_digest(&source, &self.source_sha256).context("Authored file changed")?;
        let item = source
            .get(self.item.start..self.item.end)
            .context("Review item is outside its authored file")?;
        expect_digest(item, &self.item_sha256).context("Reviewed item changed")?;

        let mut inputs = BTreeMap::new();
        inputs.insert(self.file.as_path(), self.source_sha256.as_str());
        for artifact in &self.abi_inputs {
            ensure!(
                CURRENT_CARGO_INPUTS
                    .iter()
                    .all(|path| artifact.path != Path::new(path)),
                "Root Cargo inputs belong to the current build, outside static ABI review inputs"
            );
            artifact
                .verified_path(root)
                .context("ABI evidence changed")?;
            ensure!(
                inputs.insert(&artifact.path, &artifact.sha256).is_none(),
                "ABI input appears twice"
            );
        }
        for test in &self.tests {
            witnesses
                .get(test)
                .with_context(|| {
                    format!(
                        "Current exact test still required: {}/{} {}",
                        test.package, test.target, test.case
                    )
                })?
                .verify(root, compiler, &inputs)?;
        }
        Ok(())
    }
}

impl TestWitness {
    pub(super) fn verify(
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
            terminal.state == "PASSED" && terminal.exit_code == Some(0) && terminal.cwd == root,
            "Witness did not complete successfully in this workspace"
        );
        ensure!(
            terminal
                .argv
                .first()
                .is_some_and(|argument| Path::new(argument) == executable)
                && terminal.argv.windows(2).any(|arguments| {
                    arguments == ["--exact", &self.case] || arguments == [&self.case, "--exact"]
                }),
            "Witness ran another executable or test"
        );
        let output = terminal.log.verified_log(root)?;
        ensure!(
            exact_case_passed(std_str::from_utf8(&output)?, &self.case),
            "Witness did not report passing the exact named test"
        );
        if self.case == "southward::ingress::tests::native_driver::actual_core_southward_collector_owns_native_channel_and_transported_value" {
            let path = terminal
                .image_allocations
                .as_ref()
                .context("Witness omitted the original dynamic image allocator trace")?
                .verified_path(root)?;
            ensure!(
                path.parent() == terminal_path.parent()
                    && path.file_name().is_some_and(|name| name == "preparation-image.tsv")
                    && std_str::from_utf8(&output)?.lines()
                        .any(|line| line.trim_start().starts_with("OBSERVED_NATIVE_IMAGE_ALLOCATIONS\t")),
                "Witness allocator trace is outside its native Modbus execution"
            );
        }
        let build_path = self.build.verified_path(root)?;
        let native_release = build_path.with_file_name("artifacts").join("release");
        let build: Build = checked_json(&build_path)?;
        ensure!(
            build.schema_version == 1
                && build.phase == "P01"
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

fn exact_case_passed(output: &str, name: &str) -> bool {
    let lines: Vec<_> = output.lines().collect();
    let label = format!("test {name} ... ");
    let panic_label = format!("test {name} - should panic ... ");
    let starts: Vec<_> = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| (*line == "running 1 test").then_some(index))
        .collect();
    let completed: Vec<_> = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| {
            line.starts_with("test result: ok. 1 passed; 0 failed; 0 ignored; ")
                .then_some(index)
        })
        .collect();
    let named: Vec<_> = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| {
            line.strip_prefix(&label)
                .or_else(|| line.strip_prefix(&panic_label))
                .map(|status| (index, status))
        })
        .collect();
    let ([start], [(position, status)], [end]) =
        (starts.as_slice(), named.as_slice(), completed.as_slice())
    else {
        return false;
    };
    if !(start < position && position < end) {
        return false;
    }
    if *status == "ok" {
        return true;
    }
    // Native writers can emit a line between libtest's exact label and standalone result.
    let intervening = &lines[*position + 1..*end];
    !status.starts_with("FAILED")
        && !status.starts_with("ignored")
        && !intervening
            .iter()
            .any(|line| *line == "FAILED" || line.starts_with("ignored"))
        && intervening.iter().filter(|line| **line == "ok").count() == 1
}

impl Artifact {
    pub(super) fn verified_path(&self, root: &Path) -> AnyhowResult<PathBuf> {
        let path = checked_path(root, &self.path)?;
        let mut file = File::open(&path)?;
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
    use super::{apply, current_compiler, exact_case_passed, Span, REGISTRY};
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
            assert_eq!(exact_case_passed(&log, name), expected, "{log}");
            assert!(!exact_case_passed(&log, "some_other_case"));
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
                "schema_version": 1, "phase": "P01", "root": root, "target": target,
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
        let sites: Vec<_> = findings
            .iter()
            .filter(|row| row.finding.native_item == Some(item))
            .map(|row| Span {
                start: row.finding.byte_start,
                end: row.finding.byte_end,
            })
            .collect();
        let item_bytes = source
            .get(item.byte_start..item.byte_end)
            .context("fixture item escaped the source")?;
        let records = root.join(REGISTRY);
        fs::create_dir_all(records.parent().context("missing registry parent")?)?;
        let case = json!({
            "package": "ng-gateway-native", "target": "lib", "source": "native.rs",
            "case": "observe_valid_pointer"
        });
        fs::write(
            records,
            serde_json::to_vec(&json!({
                "schema_version": 2, "reviews": [{
                    "package": "ng-gateway-native", "file": "native.rs", "source_sha256": source_sha,
                    "item": {"start": item.byte_start, "end": item.byte_end},
                    "item_sha256": hex::encode(Sha256::digest(item_bytes.as_bytes())), "sites": sites,
                    "protocol": "C fixture", "responsible_owner": "fixture caller",
                    "reviewed_by": "synthetic review challenge", "representation": "Borrowed single u8",
                    "retirement": "Borrow lasts through the call", "unwind": "No operation can unwind",
                    "abi_inputs": [{"path": "native.h", "sha256": abi_sha}],
                    "tests": [case],
                }]
            }))?,
        )?;
        let pending = BTreeSet::from([(
            Path::new("native.rs"),
            SemanticSpan {
                start: item.byte_start,
                end: item.byte_end,
            },
        )]);
        let waiting = apply(&root, &mut findings, &pending)?;
        assert!(waiting.accepted.is_empty());
        assert_eq!(waiting.unreviewed_sites, 3);
        assert!(waiting.rejected[0]
            .reason
            .contains("unresolved native macro"));

        let missing = apply(&root, &mut observations()?, &BTreeSet::new())?;
        assert!(missing.accepted.is_empty());
        assert!(missing.rejected[0].reason.contains("Current exact test"));
        let current = root.join("target/phase-01/current");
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
        let verified = apply(&root, &mut findings, &BTreeSet::new())?;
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
        let stale_build = apply(&root, &mut observations()?, &BTreeSet::new())?;
        assert!(stale_build.accepted.is_empty());
        assert!(stale_build.rejected[0]
            .reason
            .contains("Witness build input changed: Cargo.lock"));
        fs::write(root.join("Cargo.lock"), "version = 4\n")?;

        fs::write(abi, "unsigned long observe(const unsigned char *);\n")?;
        let stale = apply(&root, &mut observations()?, &BTreeSet::new())?;
        assert!(stale.accepted.is_empty());
        assert_eq!(stale.rejected.len(), 1);
        assert_eq!(stale.unreviewed_sites, 3);
        assert!(stale.rejected[0].reason.contains("ABI evidence changed"));
        Ok(())
    }
}
