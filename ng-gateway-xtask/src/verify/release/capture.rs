//! One Release invocation, with separate raw compile and test terminals.
use super::{
    cargo,
    inputs::{Inputs, Origin},
    source_hash, verify_sources,
};
use crate::{
    architecture::compiler_audit::receipts::{Audit, Driver},
    package::native::{ImageKind, Target},
    sdk::staging::Published,
    verify::{
        abi::digest,
        cases::{Case, Suite},
        evidence,
        execution::{build_jobs, storage::CargoRoots, CommandSpec, ProcessOutcome, RunContext},
        native_build,
        peer::Peer,
        receipts,
        system::{cohort::Native, compiler::CompiledUnit},
        terminal::TerminalState,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    path::{Path, PathBuf},
    time::Duration,
};

/// Executables, their compiler events and the shared immutable product directory have one owner.
pub(crate) struct ReleaseSet {
    pub(crate) directory: PathBuf,
    pub(crate) roots: CargoRoots,
    pub(crate) events: Vec<Value>,
    pub(crate) manifest: Value,
    pub(crate) identity: Value,
    pub(crate) sdk: Option<Published>,
    pub(crate) peer: Option<Peer>,
    pub(in crate::verify) audit: Option<Driver>,
}

pub(in crate::verify) enum Selection<'a> {
    Workspace,
    WorktreeEngineering,
    Configuration,
    Cases(Suite, &'a [Case], Option<&'a Native>),
}

impl Selection<'_> {
    /// A local workspace cannot be substituted for any registered build.
    fn diagnostic_sources<'a>(&self, origin: &'a Origin) -> AnyhowResult<Option<&'a [String]>> {
        match (origin, self) {
            (Origin::Registered, Self::WorktreeEngineering) => {
                anyhow::bail!("Local engineering needs a worktree selection")
            }
            (Origin::Registered, _) => Ok(None),
            (
                Origin::Worktree { removed },
                Self::Configuration
                | Self::WorktreeEngineering
                | Self::Cases(Suite::Contracts | Suite::Schema, _, None),
            ) => Ok(Some(removed)),
            (Origin::Worktree { .. }, _) => {
                anyhow::bail!("Local preflight cannot supply workspace or qualification builds")
            }
        }
    }

    fn workspace(&self) -> bool {
        matches!(self, Self::Workspace | Self::WorktreeEngineering)
    }

    fn all_features(&self) -> bool {
        !matches!(
            self,
            Self::Configuration
                | Self::Cases(
                    Suite::Contracts | Suite::Lifecycle | Suite::Collection | Suite::Delivery,
                    _,
                    _
                )
        )
    }

    fn command(&self, root: &Path, metadata: &Path) -> AnyhowResult<Vec<String>> {
        let mut command = vec!["test", "--locked", "--release"];
        if self.all_features() {
            command.push("--all-features");
        }
        command.extend([
            "-j",
            if self.workspace() { "2" } else { build_jobs() },
            if self.workspace() {
                "--no-fail-fast"
            } else {
                "--no-run"
            },
            "--message-format=json-render-diagnostics",
        ]);
        let mut args = command.into_iter().map(str::to_owned).collect::<Vec<_>>();
        match self {
            Self::Workspace | Self::WorktreeEngineering => {
                args.extend(["--workspace", "--exclude", "ng-gateway-bench"].map(str::to_owned))
            }
            Self::Configuration => {
                args.extend(["-p", "ng-gateway-bin", "--test", "config_check"].map(str::to_owned))
            }
            Self::Cases(_, cases, _) => {
                let keys = cases
                    .iter()
                    .map(|row| (row.package.to_owned(), row.target.to_owned()))
                    .collect();
                let units = cargo::targets(root, metadata, keys)?;
                let mut names = BTreeSet::new();
                let mut selectors = BTreeSet::new();
                for target in &units {
                    names.insert(target.package.as_str());
                    if target.target == "lib" {
                        selectors.insert(("--lib", ""));
                    } else if target.declaration["kind"] == json!(["bin"]) {
                        selectors.insert(("--bin", target.target.as_str()));
                    } else {
                        ensure!(
                            target.declaration["kind"] == json!(["test"]),
                            "Unsupported exact test kind"
                        );
                        selectors.insert(("--test", target.target.as_str()));
                    }
                }
                ensure!(
                    !names.is_empty() && !selectors.is_empty(),
                    "Empty test assembly"
                );
                for name in names {
                    args.extend(["-p".into(), name.to_owned()]);
                }
                for (flag, name) in selectors {
                    args.push(flag.to_owned());
                    if !name.is_empty() {
                        args.push(name.to_owned());
                    }
                }
            }
        }
        Ok(args)
    }
}

/// Verify both sides of the event-to-file association, including non-test programs needed by tests.
fn executables(rows: &[Value], roots: &CargoRoots) -> AnyhowResult<BTreeMap<PathBuf, String>> {
    let mut files = BTreeMap::new();
    for row in rows
        .iter()
        .filter(|r| r["reason"] == "compiler-artifact" && !r["executable"].is_null())
    {
        let path = PathBuf::from(
            row["executable"]
                .as_str()
                .context("Invalid Cargo executable")?,
        );
        let test = row["profile"]["test"]
            .as_bool()
            .context("Missing profile classification")?;
        let owner = if test {
            roots.intermediates.join("release/deps")
        } else {
            roots.products.join("release")
        };
        ensure!(
            path.parent() == Some(owner.as_path())
                && path.canonicalize()? == path
                && path.is_file()
                && row["profile"]["opt_level"] == "s"
                && row["profile"]["debug_assertions"] == false
                && row["filenames"].as_array().is_some_and(|list| list
                    .iter()
                    .filter(|item| **item == row["executable"])
                    .count()
                    == 1),
            "Unbound Release executable: {}",
            path.display()
        );
        Target::host()?.verify(&mut File::open(&path)?, ImageKind::Program)?;
        ensure!(
            files.insert(path.clone(), digest(&path)?).is_none(),
            "Repeated executable {}",
            path.display()
        );
    }
    ensure!(!files.is_empty(), "No Release executables");
    Ok(files)
}

/// Preserve the actual absolute program separately from the requested Cargo argument vector.
pub(in crate::verify) fn terminal_record(
    process: &ProcessOutcome,
    roots: &CargoRoots,
) -> AnyhowResult<Value> {
    let mut row = serde_json::to_value(process)?;
    let program = Path::new(row["argv"][0].as_str().context("No Cargo program")?);
    ensure!(
        program.is_absolute() && program.file_name().is_some_and(|name| name == "cargo"),
        "Different build program"
    );
    row["program"] = json!(program);
    row["argv"][0] = json!("cargo");
    row["target"] = json!(roots.products);
    row["cargo_build_dir"] = json!(roots.intermediates);
    if let Err(error) = process.require_success() {
        row["error"] = json!(format!("{error:#}"));
    }
    roots.verify(&row)?;
    Ok(row)
}

/// Keep compiler-audit variables in workspace commands and outside external consumers.
pub(in crate::verify) fn build_command(
    root: &Path,
    timeout: Duration,
) -> AnyhowResult<CommandSpec> {
    let mut spec = CommandSpec::cargo(root, timeout)?;
    spec.inherit(&[
        "NG_UI_ARTIFACT_STORE",
        "NG_UI_ARTIFACT_TREE",
        "NG_GATEWAY_MODBUS_REFERENCE_PEER",
        "PKG_CONFIG_PATH",
        "PKG_CONFIG_LIBDIR",
        "PKG_CONFIG_SYSROOT_DIR",
        "PROTOC",
        "CC",
        "CXX",
        "AR",
        "CFLAGS",
        "CXXFLAGS",
        "LDFLAGS",
        "SDKROOT",
    ]);
    spec.command().env("CARGO_BUILD_JOBS", build_jobs());
    Ok(spec)
}

/// Copy exactly the Cargo bytes. Test stdout may start with a blank line or a native diagnostic.
fn tests(dir: &Path, row: &Value, source: &str) -> AnyhowResult<()> {
    let path = dir.join("cargo-terminal.json");
    let events = dir.join("cargo-artifacts.stdout");
    let (offset, success) = cargo::build_prefix(&dir.join("cargo-test.stdout"), &events)?;
    let record = json!({"schema_version":1,"source_sha256":source,"cargo_terminal_sha256":digest(&path)?,
        "build_finished_success":success,"test_stdout_start_bytes":offset,
        "command_state":row["state"],"command_exit_code":row["exit_code"]});
    receipts::terminal(&dir.join("workspace-tests.json"), &record)?;
    ensure!(success, "Cargo compilation failed before test execution");
    Ok(())
}

/// Run a registered workspace Cargo command and keep both original streams.
pub(in crate::verify) fn registered(
    root: &Path,
    target: &Path,
    directory: &Path,
    log_name: &str,
    command: &[&str],
    audit: Option<&Driver>,
    run: &RunContext,
) -> AnyhowResult<ProcessOutcome> {
    ensure!(
        command.first() == Some(&"cargo") && target.canonicalize()? == target,
        "Unregistered compiler invocation"
    );
    fs::create_dir(directory)?;
    let mut spec = build_command(root, Duration::from_secs(1800))?;
    spec.command()
        .env("CARGO_TARGET_DIR", target)
        .env_remove("CARGO_BUILD_BUILD_DIR")
        .args(&command[1..]);
    if let Some(driver) = audit {
        driver.attach(root, &directory.join("compiler"), &mut spec)?;
    }
    let process = spec.run(run, &directory.join(log_name), &[])?;
    let mut row = serde_json::to_value(&process)?;
    let program = Path::new(process.argv.first().context("No compiler program")?);
    ensure!(
        program.is_absolute() && program.file_name().is_some_and(|name| name == "cargo"),
        "Different Cargo program"
    );
    row["program"] = json!(program);
    row["argv"][0] = json!("cargo");
    row["target"] = json!(target);
    ensure!(
        process.argv[1..] == command[1..],
        "Compiler invocation changed"
    );
    if let Err(error) = process.require_success() {
        row["error"] = json!(format!("{error:#}"));
    }
    receipts::terminal(&directory.join("terminal.json"), &row)?;
    run.check_active()?;
    Ok(process)
}

impl ReleaseSet {
    /// Extract only the units selected by the current system registration. Cargo may
    /// also emit other test or binary artifacts from the selected packages.
    fn system_programs(
        root: &Path,
        metadata: &Path,
        events: &[Value],
        roots: &CargoRoots,
        registered: &[Case],
    ) -> AnyhowResult<Value> {
        let keys = registered
            .iter()
            .map(|row| (row.package.to_owned(), row.target.to_owned()))
            .collect();
        let units = cargo::targets(root, metadata, keys)?;
        let executables = cargo::artifacts(
            events,
            &units,
            &roots.intermediates.join("release/deps"),
            false,
        )?;
        let mut programs = BTreeMap::new();
        for unit in units {
            let program = executables
                .get(&(unit.package.clone(), unit.target.clone()))
                .context("Missing declared system test")?;
            let owner = format!("{}/{}", unit.package, unit.target);
            let row = CompiledUnit::capture(root, &unit, events, program)?;
            ensure!(
                programs.insert(owner, row).is_none(),
                "Repeated system compiler unit"
            );
        }
        Ok(serde_json::to_value(programs)?)
    }

    /// Compile a workspace or just the exact targets an independent command registered.
    pub(in crate::verify) fn capture(
        root: &Path,
        dir: &Path,
        target: &Path,
        run: &RunContext,
        inputs: &Inputs,
        selection: Selection<'_>,
    ) -> AnyhowResult<Self> {
        let diagnostic = selection.diagnostic_sources(&inputs.origin)?;
        let products = dir.join("artifacts");
        fs::create_dir(&products)?;
        let roots = CargoRoots::select(products, target.to_path_buf())?;
        let mut meta = CommandSpec::cargo(root, Duration::from_secs(90))?;
        meta.command()
            .args(["metadata", "--format-version", "1", "--no-deps", "--locked"]);
        meta.run(run, &dir.join("cargo-metadata"), &[])?
            .require_success()?;
        let args = selection.command(root, &dir.join("cargo-metadata.stdout"))?;
        let workspace = selection.workspace();
        // Authorize the actual packages once, before compiling unrelated targets.
        let mut local_sdk = None;
        let sdk = if workspace {
            let commit = inputs.identity["workspace_head"]
                .as_str()
                .context("No workspace revision")?;
            let store = dir.join("staged-sdk");
            if matches!(selection, Selection::WorktreeEngineering) {
                let (sdk, invocation) = Published::engineering_worktree(
                    root,
                    &store,
                    commit,
                    inputs.identity["materialized_sha256"]
                        .as_str()
                        .context("Missing worktree fingerprint")?,
                    run,
                )?;
                local_sdk = Some(invocation);
                Some(sdk)
            } else {
                Some(Published::prepare(root, &store, commit, run)?)
            }
        } else {
            None
        };
        let peer = matches!(
            selection,
            Selection::Workspace
                | Selection::WorktreeEngineering
                | Selection::Cases(Suite::Contracts, _, _)
        )
        .then(|| Peer::build(root, dir, run))
        .transpose()?;
        let audit = workspace
            .then(|| Driver::prepare(root, dir, run))
            .transpose()?;
        let mut spec = build_command(
            root,
            Duration::from_secs(if workspace { 5400 } else { 1800 }),
        )?;
        roots.configure(&mut spec);
        if let Some(selected) = &peer {
            selected.bind(spec.command())?;
        }
        if let Some(driver) = &audit {
            driver.attach(root, &dir.join("compiler"), &mut spec)?;
        }
        if let Selection::Cases(_, _, Some(host)) = selection {
            host.verify()?;
            spec.command()
                .env("NG_GATEWAY_BUILD_CONTEXT", &host.context);
        }
        spec.command().args(&args);
        let stem = if workspace {
            "cargo-test"
        } else {
            "cargo-artifacts"
        };
        let process = spec.run(run, &dir.join(stem), &[])?;
        let row = terminal_record(&process, &roots)?;
        receipts::terminal(&dir.join("cargo-terminal.json"), &row)?;
        let source = source_hash(&inputs.hashes)?;
        if workspace
            && matches!(process.state, TerminalState::Failed | TerminalState::Passed)
            && process.facts.exit_code.is_some_and(|code| code >= 0)
        {
            if let Err(e) = tests(dir, &row, &source) {
                return match process.require_success() {
                    Ok(()) => Err(e),
                    Err(command) => Err(command).context(format!("Compiler evidence: {e:#}")),
                };
            }
        } else {
            process.require_success()?;
        }
        let path = dir.join("cargo-artifacts.stdout");
        let events = cargo::events(&path)?;
        if let Selection::Cases(_, _, Some(host)) = selection {
            let metadata: Value = evidence::read_json(&dir.join("cargo-metadata.stdout"))?;
            let sdk = metadata["packages"]
                .as_array()
                .context("No Cargo packages")?
                .iter()
                .filter(|p| p["manifest_path"] == json!(root.join("ng-gateway-sdk/Cargo.toml")))
                .filter_map(|p| p["id"].as_str())
                .collect::<Vec<_>>();
            ensure!(
                sdk.len() == 1 && native_build::sdk_identity(&events, sdk[0])? == host.build_id,
                "Registered tests did not select the installed SDK identity"
            );
        }
        let programs = executables(&events, &roots)?;
        let mut manifest = json!({"schema_version":1,"suite":"foundation","root":root,"target":target,
            "artifact_target":roots.products,"source_scope":"workspace_rust_and_cargo","inputs_sha256":inputs.hashes,
            "source_sha256":source,"cargo_lock_sha256":inputs.hashes["Cargo.lock"],
            "toolchain":inputs.identity["toolchain"],"external_inputs":inputs.external,"profile":"release",
            "source_bindings_sha256":inputs.identity["source_bindings_sha256"],"verification_inputs_sha256":inputs.identity["verification_inputs_sha256"],
            "feature_selection":if selection.all_features(){"all-features"}else{"default"},"command":row["argv"],
            "cargo_events_sha256":digest(&path)?,"executables_sha256":programs,"native_images_sha256":{}});
        if let Some(removed) = diagnostic {
            manifest["worktree_only"] = json!({"deleted":removed});
            if let Some(invocation) = local_sdk {
                manifest["worktree_only"]["packaging"] = invocation;
                manifest["worktree_only"]["qualification"] = json!(false);
            }
        }
        if let Selection::Cases(suite, registered, Some(_)) = selection {
            let name = match suite {
                Suite::Collection => "collection",
                Suite::Delivery => "delivery",
                Suite::Lifecycle => "lifecycle",
                _ => anyhow::bail!("Unregistered system compiler scope"),
            };
            manifest["system_suite"] = json!(name);
            manifest["system_programs"] = Self::system_programs(
                root,
                &dir.join("cargo-metadata.stdout"),
                &events,
                &roots,
                registered,
            )?;
        }
        if let Some(selected) = &peer {
            selected.verified()?;
            manifest["verification_peer_sha256"] = json!(selected.sha256);
        }
        verify_sources(&manifest, &inputs.hashes)?;
        if let Some(compiler) = &sdk {
            manifest["workspace_tests_sha256"] = json!(digest(&dir.join("workspace-tests.json"))?);
            super::terminal_proof(dir, &manifest, &path)?;
            let driver = audit
                .as_ref()
                .context("Missing Release compiler audit owner")?;
            manifest["compiler_audit"] = driver.reconcile(
                Audit {
                    workspace: root,
                    products: &roots.products,
                    intermediates: &roots.intermediates,
                    compiler: "rustc",
                },
                &path,
                &dir.join("compiler"),
            )?;
            let mut native = native_build::products(root, &events, &roots, dir, run, driver)?;
            let budget = compiler.budget(
                peer.as_ref().context("Missing Release verification peer")?,
                run,
                &roots.products.join("release"),
                &inputs.hashes,
            )?;
            let image = budget["image"].as_str().context("No budget image")?;
            native["native_images_sha256"][image] = budget["image_sha256"].clone();
            manifest["portable_budget"] = budget;
            manifest["native_images_sha256"] = native["native_images_sha256"].take();
            manifest["native_cargo_events_sha256"] = native["native_cargo_events_sha256"].take();
            manifest["native_sdk"] = native["native_sdk"].take();
        }
        inputs.recheck(root, run)?;
        let receipt = dir.join("build-receipt.json");
        receipts::terminal(&receipt, &manifest)?;
        let mut identity = json!({"receipt_sha256":digest(&receipt)?,
            "scope":if workspace{"shared_release_build"}else{"gate_release_build"}});
        for field in [
            "artifact_target",
            "source_sha256",
            "cargo_lock_sha256",
            "toolchain",
            "profile",
            "feature_selection",
            "cargo_events_sha256",
            "external_inputs",
            "source_bindings_sha256",
            "verification_inputs_sha256",
        ] {
            identity[field] = manifest[field].clone();
        }
        Ok(Self {
            directory: dir.to_owned(),
            roots,
            events,
            manifest,
            identity,
            sdk,
            peer,
            audit,
        })
    }

    pub(crate) fn verify(&self, programs: &BTreeMap<PathBuf, String>) -> AnyhowResult<()> {
        ensure!(
            self.identity["receipt_sha256"] == digest(&self.directory.join("build-receipt.json"))?
                && self.identity["cargo_events_sha256"]
                    == digest(&self.directory.join("cargo-artifacts.stdout"))?,
            "Replaced Release manifest or events"
        );
        if let Some(peer) = &self.peer {
            ensure!(
                self.manifest["verification_peer_sha256"] == peer.sha256,
                "Unexpected verification program digest"
            );
            peer.verified()?;
        }
        for (path, hash) in programs {
            let name = path.to_str().context("Invalid Release path")?;
            ensure!(
                self.manifest["executables_sha256"][name] == *hash
                    && path.canonicalize()? == *path
                    && digest(path)? == *hash,
                "Release executable changed: {name}"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editable_cases_are_not_workspace_or_native_system_inputs() -> AnyhowResult<()> {
        let local = Origin::Worktree {
            removed: vec!["removed.rs".into()],
        };
        let selection = Selection::Cases(Suite::Contracts, &[], None);
        assert!(Selection::WorktreeEngineering
            .diagnostic_sources(&Origin::Registered)
            .is_err());
        assert_eq!(
            Selection::WorktreeEngineering.diagnostic_sources(&local)?,
            selection.diagnostic_sources(&local)?
        );
        assert_eq!(
            Selection::WorktreeEngineering.command(Path::new("."), Path::new("."))?,
            Selection::Workspace.command(Path::new("."), Path::new("."))?
        );
        assert_eq!(
            selection
                .diagnostic_sources(&local)?
                .context("No local identity")?,
            ["removed.rs"]
        );
        for forbidden in [
            Selection::Workspace,
            Selection::Cases(Suite::Foundation, &[], None),
            Selection::Cases(Suite::Collection, &[], None),
            Selection::Cases(Suite::Lifecycle, &[], None),
        ] {
            assert!(forbidden.diagnostic_sources(&local).is_err());
            assert!(forbidden.diagnostic_sources(&Origin::Registered)?.is_none());
        }
        Ok(())
    }
}
