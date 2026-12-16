//! Current, exact libtest witnesses for native ownership and independently registered rules.
use super::{
    abi::digest,
    cargo::{self, Target},
    cases, coordinates,
    execution::{CommandSpec, RunContext},
    peers, receipts,
    release::capture::ReleaseSet,
    system::{DRIVERS, PLUGINS},
    terminal::{self, TerminalState},
};
use crate::architecture::authored::{
    coverage,
    native_review::{self, CargoCase},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use rustix::process::geteuid;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

const IDENTITY: &str = "each_role_accepts_identity";
pub(super) const COLLECTOR:&str="southward::ingress::tests::native_driver::actual_core_southward_collector_owns_native_channel_and_transported_value";
pub(super) const SIGNED:&str="southward::ingress::tests::native_driver::native_material::actual_iec61850_prepared_material_survives_same_image_installation";
const ACK_DRIVER:&str="northward::extension::tests::native_instance::actual_native_thingsboard_delivery_waits_for_original_puback";
pub(super) const ACK_CORE:&str="northward::extension::tests::native_instance::actual_core_northward_app_records_only_the_native_puback_and_joins_shutdown";
const ALL: &str = "all_product_images_admit_their_exact_c_factory_and_manifest";
const BUDGET: &str = "separately_linked_budget_keeps_original_charge_and_refuses_closed_admission";
const OPCUA: &str = "ng-gateway-northward/opcua-server";
const THINGSBOARD: &str = "ng-gateway-northward/thingsboard";

/// Keep the catalogue local to this Release and export only portable coordinate facts.
pub(super) struct Catalogue {
    pub(super) path: PathBuf,
    pub(super) summary: Value,
}

pub(crate) fn reference(root: &Path, file: &Path) -> AnyhowResult<Value> {
    ensure!(
        file.canonicalize()? == file && file.is_file(),
        "Redirected witness {}",
        file.display()
    );
    Ok(json!({"path":file.strip_prefix(root)?,"sha256":digest(file)?}))
}

/// The fixture may leave exactly one empty, unlocked coordination file, and nothing else.
fn retire_identity(runtime: &Path) -> AnyhowResult<()> {
    let entries = |dir: &Path| -> AnyhowResult<Vec<PathBuf>> {
        Ok(fs::read_dir(dir)?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<Result<_, _>>()?)
    };
    let contents = entries(runtime)?;
    if contents.is_empty() {
        return Ok(());
    }
    let cache = runtime.join(format!("ng-gateway-native-images-{}", geteuid().as_raw()));
    let lock = cache.join("coordination.lock");
    ensure!(
        contents == [cache.as_path()]
            && cache.symlink_metadata()?.is_dir()
            && entries(&cache)? == [lock.as_path()],
        "Unexpected native fixture residue"
    );
    let marker = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&lock)?;
    ensure!(
        marker.metadata()?.is_file() && marker.metadata()?.len() == 0,
        "Invalid fixture coordination file"
    );
    marker.try_lock().context("Native fixture still in use")?;
    fs::remove_file(lock)?;
    fs::remove_dir(cache)?;
    ensure!(
        entries(runtime)?.is_empty(),
        "Native fixture did not retire"
    );
    Ok(())
}

struct Images<'a> {
    paths: BTreeMap<String, PathBuf>,
    release: &'a ReleaseSet,
}

impl<'a> Images<'a> {
    fn load(root: &Path, release: &'a ReleaseSet) -> AnyhowResult<Self> {
        let path = release.directory.join("native-cargo-artifacts.stdout");
        let expected = &release.manifest["native_cargo_events_sha256"];
        ensure!(
            *expected == digest(&path)?,
            "Native compiler stream replaced"
        );
        let images = cargo::libraries(
            root,
            &cargo::events(&path)?,
            &release.roots.products,
            &release.manifest["native_images_sha256"],
        )?;
        let paths: BTreeMap<String, PathBuf> = serde_json::from_value(images)?;
        let required = DRIVERS
            .iter()
            .map(|n| format!("ng-gateway-southward/{n}"))
            .chain(
                PLUGINS
                    .iter()
                    .map(|n| format!("ng-gateway-northward/{}", n.replace('_', "-"))),
            )
            .collect::<BTreeSet<_>>();
        ensure!(
            paths.keys().eq(required.iter()) && *expected == digest(&path)?,
            "Wrong current native product set"
        );
        Ok(Self { paths, release })
    }

    fn select(&self, name: &str, spec: &mut CommandSpec) -> AnyhowResult<Vec<PathBuf>> {
        let mut files = Vec::new();
        if name == ALL {
            let mut roles = Vec::new();
            for (package, file) in &self.paths {
                let direction = if package.starts_with("ng-gateway-southward/") {
                    "southward"
                } else {
                    "northward"
                };
                let library = file
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(|s| s.strip_prefix("lib"))
                    .context("Unexpected library stem")?;
                roles.push((direction, library, file));
                files.push(file.clone());
            }
            spec.command()
                .env("NG_TEST_ALL_NATIVE_IMAGES", serde_json::to_string(&roles)?);
        } else if name == BUDGET {
            let proof = &self.release.manifest["portable_budget"];
            let file = PathBuf::from(
                proof["image"]
                    .as_str()
                    .context("No portable budget image")?,
            );
            ensure!(
                proof["image_sha256"] == digest(&file)?,
                "Changed budget consumer image"
            );
            spec.command().env("NG_TEST_PORTABLE_BUDGET_IMAGE", &file);
            files.push(file);
        } else {
            let roles:&[(&str,&str)]=match name{
                COLLECTOR|"southward::ingress::tests::native_driver::actual_modbus_lifecycle_joins_independent_tcp_peer"
                |"southward::ingress::tests::native_driver::control_execution::actual_core_modbus_control_records_its_grant_before_the_write"
                |"modbus_conversion_retains_original_models_and_rejects_invalid_configuration"=>&[("NG_TEST_MODBUS_IMAGE","ng-gateway-southward/modbus")],
                "northward::extension::tests::native_instance::capability::actual_opcua_boot_capability_retains_original_public_certificate"=>&[("NG_TEST_OPCUA_IMAGE",OPCUA)],
                SIGNED|"southward::ingress::tests::native_driver::native_material::actual_iec61850_preparation_quote_preserves_original_tls_policy"=>&[("NG_TEST_IEC61850_IMAGE","ng-gateway-southward/iec61850")],
                ACK_DRIVER|ACK_CORE=>&[("NG_TEST_THINGSBOARD_IMAGE",THINGSBOARD)],
                "factory_manifest_uses_original_definitions_and_host_storage"=>&[("NG_TEST_OPCUA_SERVER_IMAGE",OPCUA),("NG_TEST_THINGSBOARD_IMAGE",THINGSBOARD)],
                _=>&[],
            };
            for &(variable, package) in roles {
                let file = self
                    .paths
                    .get(package)
                    .with_context(|| format!("Missing {package}"))?;
                spec.command().env(variable, file);
                files.push(file.clone());
            }
        }
        for path in &files {
            let name = path.to_str().context("Invalid native image name")?;
            ensure!(
                path.canonicalize()? == *path
                    && path.parent() == Some(self.release.roots.products.join("release").as_path())
                    && self.release.manifest["native_images_sha256"][name] == digest(path)?,
                "Unbound native image {name}"
            );
        }
        Ok(files)
    }
}

struct Executable {
    unit: Target,
    path: PathBuf,
    tests: BTreeSet<String>,
    ignored: BTreeSet<String>,
}

fn names(
    root: &Path,
    run: &RunContext,
    program: &Path,
    stem: &Path,
    ignored: bool,
) -> AnyhowResult<BTreeSet<String>> {
    let mut listing = CommandSpec::libtest(program, root)?;
    listing.command().args(["--list", "--format", "terse"]);
    if ignored {
        listing.command().arg("--ignored");
    }
    let outcome = listing.run(run, stem, &[])?;
    outcome.require_success()?;
    let mut tests = BTreeSet::new();
    let raw = terminal::log(&outcome.log.context("Missing native test list")?.path)?;
    for name in raw.lines().filter_map(|s| s.strip_suffix(": test")) {
        ensure!(tests.insert(name.to_owned()), "Repeated libtest name");
    }
    ensure!(
        ignored || !tests.is_empty(),
        "Empty native libtest inventory"
    );
    Ok(tests)
}

struct Session<'a> {
    root: &'a Path,
    images: Images<'a>,
    units: BTreeMap<(String, String), Executable>,
    material: PathBuf,
    programs: BTreeMap<PathBuf, String>,
}

impl<'a> Session<'a> {
    fn select(
        root: &'a Path,
        release: &'a ReleaseSet,
        run: &RunContext,
        base: &Path,
        cases: &BTreeSet<CargoCase>,
    ) -> AnyhowResult<Self> {
        let images = Images::load(root, release)?;
        let mut selected = cases
            .iter()
            .map(|case| (case.package.clone(), case.target.clone()))
            .collect::<BTreeSet<_>>();
        let material = ("ng-driver-iec61850".to_owned(), "lib".to_owned());
        selected.insert(material.clone());
        let targets = cargo::targets(
            root,
            &release.directory.join("cargo-metadata.stdout"),
            selected,
        )?;
        let binaries = cargo::programs(&release.events, &release.roots.products)?;
        let paths = cargo::artifacts(
            &release.events,
            &targets,
            &release.roots.intermediates.join("release/deps"),
            true,
        )?;
        let mut programs = BTreeMap::new();
        for path in paths
            .values()
            .chain(binaries.values().flat_map(|m| m.values()))
        {
            programs.insert(path.clone(), digest(path)?);
        }
        release.verify(&programs)?;
        let mut units = BTreeMap::new();
        for (i, mut unit) in targets.into_iter().enumerate() {
            let key = (unit.package.clone(), unit.target.clone());
            let path = paths
                .get(&key)
                .context("Missing native test executable")?
                .clone();
            if let Some(executables) =
                binaries.get(unit.manifest.to_str().context("Non-UTF8 manifest")?)
            {
                unit.programs.clone_from(executables);
            }
            let tests = names(root, run, &path, &base.join(format!("list-{i}")), false)?;
            let ignored = names(root, run, &path, &base.join(format!("ignored-{i}")), true)?;
            ensure!(ignored.is_subset(&tests), "Ignored case escaped inventory");
            units.insert(
                key,
                Executable {
                    unit,
                    path,
                    tests,
                    ignored,
                },
            );
        }
        let material = paths
            .get(&material)
            .context("No IEC 61850 material owner")?
            .clone();
        Ok(Self {
            root,
            images,
            units,
            material,
            programs,
        })
    }

    fn witness(
        &self,
        run: &RunContext,
        dir: &Path,
        case: &CargoCase,
        build: &Value,
    ) -> AnyhowResult<(Value, Value)> {
        let name = case.case.as_str();
        let target = self
            .units
            .get(&(case.package.clone(), case.target.clone()))
            .context("Unresolved native program")?;
        let program = &target.path;
        ensure!(
            target.unit.source == self.root.join(&case.source)
                && target.tests.contains(name)
                && self.programs.get(program) == Some(&digest(program)?),
            "Missing original test {name} at {}",
            case.source.display()
        );
        let mut spec = CommandSpec::libtest(program, self.root)?;
        spec.command()
            .env_remove("NG_TEST_NATIVE_ARTIFACT_DIR")
            .args([name, "--exact", "--test-threads=1"]);
        for (binary, path) in &target.unit.programs {
            spec.command().env(format!("CARGO_BIN_EXE_{binary}"), path);
        }
        let selected = self.images.select(name, &mut spec)?;
        ensure!(
            target.ignored.contains(name) != selected.is_empty(),
            "Unexpected ignore status for {name}"
        );
        if !selected.is_empty() {
            spec.command().args(["--ignored", "--show-output"]);
        }
        let runtime = dir.join("fixture-runtime");
        if name == IDENTITY {
            fs::create_dir(&runtime)?;
            for key in ["TMPDIR", "TMP", "TEMP"] {
                spec.command().env(key, &runtime);
            }
        }
        let release = self.images.release;
        let observed = match name {
            ACK_DRIVER | ACK_CORE => {
                let peer = &release
                    .sdk
                    .as_ref()
                    .context("No shared verification peer")?
                    .peer;
                peers::held_puback(peer, dir, run, spec)?
            }
            SIGNED => peers::signed_material(self.root, dir, run, &self.material, spec)?,
            _ => spec.run(run, &dir.join("command"), &[])?,
        };
        let mut row = serde_json::to_value(&observed)?;
        row["target"] = json!(release.roots.intermediates);
        let mut loaded = Vec::new();
        for image in selected {
            let artifact = reference(self.root, &image)?;
            ensure!(
                release.manifest["native_images_sha256"]
                    [image.to_str().context("Invalid image path")?]
                    == artifact["sha256"],
                "Changed loaded library {}",
                image.display()
            );
            loaded.push(artifact);
        }
        row["native_images"] = json!(loaded);
        let retained = if name == IDENTITY {
            retire_identity(&runtime)
        } else {
            Ok(())
        };
        if name == IDENTITY {
            row["fixture_runtime_retired"] = json!(retained.is_ok());
        }
        let path = dir.join("terminal.json");
        receipts::terminal(&path, &row)?;
        observed.require_success()?;
        retained?;
        let log = observed.log.context("No native test log")?;
        let raw = terminal::log(&log.path)?;
        ensure!(
            cases::passed(&raw, name)
                && log.sha256 == digest(&log.path)?
                && TerminalState::read_command(&row)? == TerminalState::Passed,
            "Exact native case {name} did not pass or changed"
        );
        if name == COLLECTOR {
            ensure!(
                raw.lines()
                    .any(|s| s.trim_start().starts_with("OBSERVED_CORE_MODBUS_C_ABI\t")),
                "Missing independent Modbus readback"
            );
        }
        let original = reference(self.root, &path)?;
        let executable = reference(self.root, program)?;
        let observation =
            coordinates::observation(json!(case), &executable["sha256"], &original["sha256"])?;
        let witness = json!({"declaration":case,"witness":{"case":name,"terminal":original,"executable":executable,"build":build}});
        Ok((witness, observation))
    }
}

#[derive(Default)]
struct Outcomes {
    passed: Vec<Value>,
    pending: Vec<Value>,
}

impl Outcomes {
    fn summary(self) -> Value {
        json!({"registered":self.passed.len()+self.pending.len(),"passed":self.passed.len(),
            "pending":self.pending,"observations":self.passed})
    }
}

impl Catalogue {
    /// A failed case stays pending without losing other independent observations.
    pub(super) fn capture(
        root: &Path,
        release: &ReleaseSet,
        base: &Path,
        run: &RunContext,
    ) -> AnyhowResult<Self> {
        let native = native_review::declarations(root)?;
        let rules = coverage::declarations(root)?;
        ensure!(
            native.is_disjoint(&rules),
            "Duplicate native and rule registration"
        );
        let declared = native.union(&rules).cloned().collect();
        let host = Session::select(root, release, run, base, &declared)?;
        let build = reference(root, &release.directory.join("build-receipt.json"))?;
        let events = reference(root, &release.directory.join("cargo-artifacts.stdout"))?;
        let mut records = Vec::new();
        let mut current = Outcomes::default();
        let mut independent = Outcomes::default();
        for (index, case) in declared.iter().enumerate() {
            run.check_active()?;
            let dir = base.join(format!("case-{index:03}"));
            fs::create_dir(&dir)?;
            let group = if native.contains(case) {
                &mut current
            } else {
                &mut independent
            };
            match host.witness(run, &dir, case, &build) {
                Ok((record, proof)) => {
                    records.push(record);
                    group.passed.push(proof);
                }
                Err(error) => {
                    run.check_active()?;
                    group.pending.push(json!({"declaration":case,"detail":format!("{error:#}").chars().take(2048).collect::<String>()}));
                }
            }
        }
        release.verify(&host.programs)?;
        ensure!(
            release.manifest["native_cargo_events_sha256"]
                == digest(&release.directory.join("native-cargo-artifacts.stdout"))?,
            "Native event stream changed"
        );
        let path = base.join("native-tests.json");
        receipts::terminal(
            &path,
            &json!({"schema_version":1,"cargo_events":events,"cases":records}),
        )?;
        let mut summary = current.summary();
        summary["rule_qualification"] = independent.summary();
        Ok(Self { path, summary })
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/native_retirement.rs"]
mod tests;
