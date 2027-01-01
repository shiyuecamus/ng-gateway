//! Bind physical inputs, Git identities and the verification method separately.
use super::source_hash;
use crate::{
    source_roles,
    verify::{
        abi::digest,
        bindings, checkout, contract_codegen, contracts,
        evidence::{valid_hash, Transcript},
        execution::{CommandSpec, RunContext},
    },
};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use ng_gateway_ui_artifact::{UiArtifactStore, UiBuildLimits};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env, fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

/// Required release owners are deliverable inputs. Local planning or evidence folders never qualify.
pub(crate) const REQUIRED: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "ng-gateway-xtask/semantic/Cargo.lock",
    "ng-gateway-xtask/src/main.rs",
    "ng-gateway-xtask/src/verify/schema_probe/mod.rs",
    "ng-gateway-xtask/src/verify/browser/originals.rs",
    "ng-gateway-xtask/verification/system/locks/iec-scl-v1.json",
    "ng-gateway-xsd/Cargo.toml",
    "ng-gateway-xsd/src/lib.rs",
    "ng-gateway-xsd/src/engine.rs",
    "ng-gateway-xsd/src/wire.rs",
    "ng-gateway-xsd/src/dialect.rs",
    "ng-gateway-xsd/src/request.rs",
    "ng-gateway-xsd/tests/embedded.rs",
    "ng-gateway-native/src/engineering_heap.rs",
    "ng-gateway-bin/tests/iec_xsd.rs",
    "ng-gateway-xtask/src/isolated_compiler.rs",
    "ng-gateway-xtask/src/verify/lifecycle/injection.rs",
    "ng-gateway-xtask/tests/fixtures/abort_after_ready.rs",
    "ng-gateway-xtask/tests/fixtures/monitor-window.mjs",
    "ng-gateway-native/tests/worker_heap.rs",
    "ng-gateway-xtask/peers/src/main.rs",
    "ng-gateway-xtask/verification/system/requirements.txt",
    "ng-gateway-xtask/verification/system/locks/broker.json",
    "ng-gateway-xtask/verification/system/locks/opcua.json",
    "ng-gateway-xtask/verification/system/locks/mms.json",
    "ng-gateway-xtask/verification/fixture-cases.json",
    "ng-gateway-xtask/verification/browser-cases.json",
    "ng-gateway-xtask/verification/browser-cases.v2.json",
    "ng-gateway-xtask/verification/browser-cases.v3.json",
    "ng-gateway-xtask/verification/browser-cases.v4.json",
    "ng-gateway-xtask/verification/browser-cases.v5.json",
    "ng-gateway-xtask/verification/browser-cases.v6.json",
    "ng-gateway-xtask/verification/browser-cases.v7.json",
    "ng-gateway-xtask/verification/browser-cases.v8.json",
    "ng-gateway-xtask/verification/browser-cases.v9.json",
    "ng-gateway-xtask/verification/browser-cases.v10.json",
    "ng-gateway-xtask/verification/browser-cases.v11.json",
    ".github/workflows/check-build.yml",
    "scripts/seal-engineering.sh",
    ".github/workflows/release-publish.yml",
    "ng-gateway-xtask/verification/performance/workloads.json",
    "ng-gateway-xtask/verification/performance/commissioning.json",
    "ng-gateway-xtask/verification/performance/commissioning-control.json",
    "ng-gateway-xtask/verification/performance/commissioning-delivery.json",
    "ng-gateway-xtask/verification/performance/commissioning-polling.json",
    "ng-gateway-xtask/tests/fixtures/peers/modbus_tcp.c",
    "ng-gateway-protocols/iec104/tests/fixtures/cadence_peer.c",
    ".cargo/config.toml",
    "rust-toolchain.toml",
    ".gitattributes",
    "ng-gateway-ui/apps/web-antd/tests/e2e/fixtures/broker-time-requirements.txt",
    "ng-gateway-protocols/iec61850/tests/fixtures/run_named_type_proxy.py",
    "ng-gateway-protocols/iec61850/tests/fixtures/generate_named_type_vectors.py",
    "ng-gateway-sdk/abi/ng_gateway_plugin_v5.h",
    "ng-gateway-sdk/boot-contract",
    "ng-gateway-sdk/build_identity/source_roles.rs",
    "ng-gateway-xtask/verification/architecture/semantic.toml",
    "ng-gateway-xtask/verification/architecture/native-cases.toml",
    "ng-gateway-xtask/verification/architecture/native-abi-v4-lp64.json",
    "ng-gateway-xtask/verification/architecture/native-abi-v5-lp64.json",
    "ng-gateway-xtask/verification/architecture/resource-contracts.json",
    "ng-gateway-xtask/verification/architecture/resource-contracts.iec-worker.json",
    "ng-gateway-xtask/verification/architecture/resource-contracts.replay-source.json",
    "ng-gateway-xtask/verification/architecture/resource-contracts.ingress-handoff.json",
    "ng-gateway-xtask/verification/architecture/resource-contracts.production-selection.json",
    "ng-gateway-xtask/verification/architecture/resource-contracts.source-roles.json",
    "ng-gateway-xtask/verification/architecture/resource-contracts.test-isolation.json",
    "ng-gateway-xtask/verification/architecture/resource-contracts.use-sites.json",
    "ng-gateway-xtask/verification/architecture/resource-contracts.runtime-owners.json",
    "ng-gateway-xtask/verification/architecture/vendor-provenance.json",
    "ng-gateway-xtask/src/verify/native_cases/mod.rs",
    "ng-gateway-xtask/src/architecture/semantic_capture/mod.rs",
    "ng-gateway-xtask/src/architecture/semantic_fixtures/mod.rs",
    "ng-gateway-xtask/src/verify/execution/mod.rs",
    "ng-gateway-xtask/tests/fixtures/peers/budget_host.c",
    "ng-gateway-xtask/peers/src/mqtt/mod.rs",
    "ng-gateway-xtask/peers/src/mqtt/frame.rs",
    "ng-gateway-xtask/peers/src/mqtt/observe.rs",
    "ng-gateway-xtask/peers/src/mqtt/replay.rs",
    "ng-gateway-xtask/src/verify/broker/routing.rs",
    "ng-gateway-xtask/src/verify/broker/observer.rs",
    "deploy/docker/gateway.Dockerfile",
];

/// An editable snapshot cannot supply a registered qualification or deployment.
#[derive(PartialEq)]
pub(in crate::verify) enum Origin {
    Registered,
    Worktree { removed: Vec<String> },
}

/// Keep each input alongside its selection policy.
#[derive(PartialEq)]
pub(in crate::verify) struct Inputs {
    pub(in crate::verify) origin: Origin,
    pub(in crate::verify) identity: Value,
    pub(in crate::verify) hashes: Value,
    pub(in crate::verify) external: Value,
}

fn verification_file(name: &str) -> bool {
    name.starts_with("ng-gateway-xtask/")
        || name.starts_with("ng-gateway-bench/")
        || name == "ng-gateway-sdk/build_identity/source_roles.rs"
        || name.starts_with("deploy/")
        || name.starts_with(".github/workflows/")
        || name.starts_with("scripts/")
        || name.starts_with("tests/")
        || name.contains("/tests/")
        || name.starts_with("benches/")
        || name.contains("/benches/")
        // Test targets, harness settings and dev-dependency features are
        // resolved by their owning package, even without a lockfile change.
        || name.ends_with("/Cargo.toml")
        || matches!(
            name,
            "Cargo.toml"
                | "Cargo.lock"
                | "Cross.toml"
                | ".cargo/config.toml"
                | "rust-toolchain.toml"
                | ".gitattributes"
                | ".dockerignore"
                | "gateway.toml"
        )
}

/// Bind the verification side of conditional Rust sources without treating
/// changes to ordinary declarations as changes to a test oracle.
fn rust_methods(
    root: &Path,
    entries: &BTreeMap<String, Value>,
) -> AnyhowResult<BTreeMap<PathBuf, String>> {
    let mut files = BTreeMap::new();
    for (name, entry) in entries {
        if !name.ends_with(".rs")
            || !name.contains("/src/")
            || verification_file(name)
            || entry["deleted"] == true
        {
            continue;
        }
        let source = root.join(name);
        ensure!(
            entry.get("link").is_none() && source.canonicalize()? == source,
            "Redirected Rust method: {name}"
        );
        let bytes = fs::read(source)?;
        ensure!(
            entry["sha256"] == hex::encode(Sha256::digest(&bytes)),
            "Rust method changed during verification: {name}"
        );
        files.insert(PathBuf::from(name), bytes);
    }
    let sources = files
        .iter()
        .map(|(path, bytes)| (path.clone(), bytes.as_slice()))
        .collect();
    let mut methods = BTreeMap::new();
    source_roles::partition(&sources, false, |path, _, method| {
        if let Some(digest) = method {
            methods.insert(path.to_owned(), hex::encode(digest));
        }
    })
    .map_err(AnyhowError::msg)?;
    Ok(methods)
}

fn verification_hash(
    root: &Path,
    entries: &BTreeMap<String, Value>,
    ui_files: &BTreeMap<String, Value>,
) -> AnyhowResult<String> {
    let selected = entries
        .iter()
        .filter(|(name, _)| verification_file(name))
        .collect::<BTreeMap<_, _>>();
    ensure!(!selected.is_empty(), "No verified method inputs");
    let browser = ui_files
        .iter()
        .filter(|(path, _)| {
            path.starts_with("tests/")
                || path.contains("/tests/")
                || path.starts_with("scripts/")
                || path
                    .split('/')
                    .any(|part| matches!(part, "__tests__" | "__snapshots__" | "__mocks__"))
                || path.rsplit_once('.').is_some_and(|(name, extension)| {
                    matches!(extension, "ts" | "tsx" | "js" | "mjs" | "mts")
                        && (name.ends_with(".test") || name.ends_with(".spec"))
                })
                || path.ends_with("playwright.config.ts")
                || path.ends_with("vitest.config.ts")
                || path.ends_with("package.json")
                || matches!(
                    path.as_str(),
                    "pnpm-lock.yaml" | "pnpm-workspace.yaml" | "turbo.json"
                )
        })
        .collect::<BTreeMap<_, _>>();
    ensure!(
        browser.values().all(|item| item.get("link").is_none()),
        "Redirected browser method"
    );
    let rust = rust_methods(root, entries)?;
    Transcript::compact(&("verification-inputs-v3", selected, browser, rust))
}

fn executable(variable: &str) -> AnyhowResult<Value> {
    let Some(path) = env::var_os(variable) else {
        return Ok(Value::Null);
    };
    let file = PathBuf::from(path);
    ensure!(
        file.is_absolute()
            && file.is_file()
            && file.canonicalize()? == file
            && file.metadata()?.permissions().mode() & 0o111 != 0,
        "Invalid external executable: {variable}"
    );
    Ok(json!({"path":file,"sha256":digest(&file)?}))
}

impl Inputs {
    /// The isolated reader reconstructs this line from its own source inventory.
    pub(in crate::verify) fn local_statement(identity: &Value, removed: &[String]) -> String {
        format!(
            "Local preflight only, no release receipt. {} {}",
            identity,
            json!({"deleted":removed})
        )
    }

    /// Compute portable identities from filesystem bytes and Git, independently of any report.
    pub(in crate::verify) fn provenance(
        root: &Path,
        run: &RunContext,
    ) -> AnyhowResult<(Value, Value)> {
        run.check_active()?;
        let material = checkout::inputs(root, false)?;
        let ui = root.join("ng-gateway-ui");
        let ui_files = checkout::inputs(&ui, true)?;
        Self::inspect(root, run, material, ui_files)
    }

    /// For local verification only. A materialized deletion
    /// remains part of the identity and is never treated as a file digest.
    pub(in crate::verify) fn worktree(root: &Path, run: &RunContext) -> AnyhowResult<Self> {
        run.check_active()?;
        let material = checkout::working_files(root, false)?;
        let ui = checkout::working_files(&root.join("ng-gateway-ui"), true)?;
        let removed = material
            .iter()
            .filter(|(_, v)| v["deleted"] == true)
            .map(|(path, _)| path.clone())
            .chain(
                ui.iter()
                    .filter(|(_, v)| v["deleted"] == true)
                    .map(|(path, _)| format!("ng-gateway-ui/{path}")),
            )
            .collect::<Vec<_>>();
        let (identity, hashes) = Self::inspect(root, run, material, ui)?;
        Self::bind(identity, hashes, run, Origin::Worktree { removed })
    }

    fn inspect(
        root: &Path,
        run: &RunContext,
        material: BTreeMap<String, Value>,
        ui_files: BTreeMap<String, Value>,
    ) -> AnyhowResult<(Value, Value)> {
        let methods = verification_hash(root, &material, &ui_files)?;
        let materialized = Transcript::compact(&material)?;
        let mut files = BTreeMap::new();
        for (key, mut record) in material {
            if record["deleted"] == true {
                files.insert(key, Value::Null);
                continue;
            }
            if record.get("link").is_some() {
                ensure!(
                    !verification_file(&key) && !key.ends_with(".rs"),
                    "Redirected tool source: {key}"
                );
                continue;
            }
            ensure!(valid_hash(&record["sha256"]), "Missing input hash {key}");
            files.insert(key, record["sha256"].take());
        }
        for item in [
            "pnpm-lock.yaml",
            "apps/web-antd/tests/e2e/fixtures/broker-time-requirements.txt",
        ] {
            let hash = &ui_files
                .get(item)
                .with_context(|| format!("Missing UI input {item}"))?["sha256"];
            ensure!(valid_hash(hash), "Invalid UI input {item}");
            files.insert(format!("ng-gateway-ui/{item}"), hash.clone());
        }
        let registry = contracts::rules()?;
        let directional = contract_codegen::inputs(root, &registry.roots)?;
        for (path, sha) in directional {
            let name = path.to_str().context("Non-UTF8 wire input")?;
            if let Some(relative) = name.strip_prefix("ng-gateway-ui/") {
                ensure!(
                    ui_files.get(relative).is_some_and(|v| v["sha256"] == sha),
                    "Unregistered UI wire input {name}"
                );
                files.insert(name.to_owned(), json!(sha));
            } else {
                ensure!(
                    files.get(name).is_some_and(|v| *v == sha),
                    "Unregistered contract source {name}"
                );
            }
        }
        let hashes = Value::Object(files.into_iter().collect());
        for &key in REQUIRED {
            ensure!(
                valid_hash(&hashes[key]),
                "Missing required source input {key}"
            );
        }
        let temp = tempfile::tempdir()?;
        let mut compiler = CommandSpec::tool("rustc", root, Duration::from_secs(15))?;
        compiler.inherit(&["HOME", "RUSTUP_HOME", "RUSTUP_TOOLCHAIN"]);
        compiler.command().arg("-vV");
        let result = compiler.run(run, &temp.path().join("rustc"), &[])?;
        result.require_success()?;
        let version = fs::read_to_string(result.log.context("Missing compiler identity")?.path)?;
        temp.close()?;
        let ui = root.join("ng-gateway-ui");
        let gitlink = checkout::git(root, &["rev-parse", "HEAD:ng-gateway-ui"])?;
        let head = checkout::git(&ui, &["rev-parse", "--verify", "HEAD"])?;
        let status = checkout::git(&ui, &["status", "--porcelain=v1", "--untracked-files=all"])?;
        let identity = json!({"verifier_sha256":digest(&env::current_exe()?.canonicalize()?)?,"source_sha256":source_hash(&hashes)?,"toolchain":version.trim(),
            "source_bindings_sha256":bindings::verify(root)?.source_bindings_sha256,
            "verification_inputs_sha256":methods,
            "materialized_sha256":materialized,
            "workspace_head":checkout::git(root,&["rev-parse","--verify","HEAD"])?.trim(),
            "ui_checkout":{"gitlink":gitlink.trim(),"head":head.trim(),"clean":status.is_empty(),
                "source_sha256":Transcript::compact(&ui_files)?}});
        run.check_active()?;
        Ok((identity, hashes))
    }

    pub(in crate::verify) fn capture(root: &Path, run: &RunContext) -> AnyhowResult<Self> {
        let (identity, hashes) = Self::provenance(root, run)?;
        Self::bind(identity, hashes, run, Origin::Registered)
    }

    /// Reopen the whole snapshot with the originally authorized selection.
    /// Worktree mode recomputes removals from Git. The previous list is evidence
    /// to compare, never permission to ignore a newly vanished path.
    pub(in crate::verify) fn recheck(&self, root: &Path, run: &RunContext) -> AnyhowResult<()> {
        let current = match &self.origin {
            Origin::Registered => Self::capture(root, run)?,
            Origin::Worktree { .. } => Self::worktree(root, run)?,
        };
        ensure!(
            current == *self,
            "Release inputs or selection changed during execution"
        );
        Ok(())
    }

    fn bind(
        identity: Value,
        hashes: Value,
        run: &RunContext,
        origin: Origin,
    ) -> AnyhowResult<Self> {
        let peer = executable("NG_GATEWAY_MODBUS_REFERENCE_PEER")?;
        let mut external = json!({"modbus_peer":peer,"ui_tree":null,"ui_store":null});
        match (
            env::var_os("NG_UI_ARTIFACT_STORE"),
            env::var_os("NG_UI_ARTIFACT_TREE"),
        ) {
            (Some(store), Some(tree)) => {
                let root = PathBuf::from(store).canonicalize()?;
                let id = tree.to_str().context("Invalid embedded UI id")?;
                let artifact =
                    UiArtifactStore::new(root.clone(), UiBuildLimits::from_environment()?)?
                        .object(id.parse()?)?;
                ensure!(id == artifact.id.to_string(), "Wrong embedded UI object");
                external["ui_tree"] = json!(id);
                external["ui_store"] = json!(root);
            }
            (None, None) => {}
            _ => anyhow::bail!("The selected UI store and object must be provided together"),
        }
        run.check_active()?;
        Ok(Self {
            origin,
            identity,
            hashes,
            external,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{verification_hash, Inputs, Origin, RunContext};
    use crate::workspace_root;
    use anyhow::Result as AnyhowResult;
    use serde_json::{json, Value};
    use std::{collections::BTreeMap, fs};

    #[test]
    fn local_recheck_binds_tombstones_and_does_not_ignore_an_altered_approval() -> AnyhowResult<()>
    {
        let root = workspace_root()?.canonicalize()?;
        let run = RunContext::install()?;
        let mut selected = Inputs::worktree(&root, &run)?;
        selected.recheck(&root, &run)?;
        let Origin::Worktree { removed } = &mut selected.origin else {
            anyhow::bail!("unexpected release selection");
        };
        removed.push("test-only-unapproved-missing-source.rs".to_owned());
        assert!(selected
            .recheck(&root, &run)
            .is_err_and(|error| error.to_string().contains("inputs or selection changed")));
        Ok(())
    }

    #[test]
    fn both_new_rust_owners_and_execution_modes_invalidate_the_method() -> AnyhowResult<()> {
        let root = workspace_root()?.canonicalize()?;
        let mut inputs = BTreeMap::from([(
            "Cargo.lock".to_owned(),
            json!({"sha256":"a".repeat(64),"executable":false}),
        )]);
        let mut ui = BTreeMap::new();
        let base = verification_hash(&root, &inputs, &ui)?;
        for key in [
            "ng-gateway-xtask/peers/src/registry/mod.rs",
            "ng-gateway-xtask/src/verify/release/mod.rs",
            "ng-gateway-bench/src/bin/gateway_workload.rs",
            "ng-gateway-xtask/verification/system/requirements.txt",
            "ng-gateway-core/Cargo.toml",
            "ng-gateway-sdk/tests/support/sdk_build_identity.rs",
            "ng-gateway-southward/ethernet-ip/benches/scalar.rs",
            ".github/workflows/release-publish.yml",
            "deploy/linux/path with space/tool",
        ] {
            inputs.insert(
                key.into(),
                json!({"sha256":"b".repeat(64),"executable":false}),
            );
            let changed = verification_hash(&root, &inputs, &ui)?;
            assert_ne!(changed, base);
            let row = inputs
                .get_mut(key)
                .ok_or_else(|| anyhow::anyhow!("Unknown input"))?;
            row["executable"] = json!(true);
            assert_ne!(verification_hash(&root, &inputs, &ui)?, changed);
            inputs.remove(key);
        }
        ui.insert(
            "apps/web-antd/src/views/editor.vue".into(),
            json!({"sha256":"2".repeat(64)}),
        );
        assert_eq!(verification_hash(&root, &inputs, &ui)?, base);
        for support in [
            "packages/@core/preferences/__tests__/__snapshots__/config.test.ts.snap",
            "playground/__tests__/e2e/common/auth.ts",
            "apps/web-antd/src/__mocks__/socket.ts",
            "apps/web-antd/src/monitor.spec.tsx",
            "apps/web-antd/src/server.test.mjs",
        ] {
            ui.insert(support.into(), json!({"sha256":"5".repeat(64)}));
            let present = verification_hash(&root, &inputs, &ui)?;
            assert_ne!(present, base, "{support}");
            ui.insert(support.into(), json!({"deleted":true}));
            let removed = verification_hash(&root, &inputs, &ui)?;
            assert_ne!(present, removed);
            assert_ne!(removed, base);
            ui.insert(support.into(), json!({"link":"other"}));
            assert!(verification_hash(&root, &inputs, &ui).is_err());
            ui.remove(support);
        }
        let probe = "apps/web-antd/tests/e2e/iec61850-publication.spec.ts";
        ui.insert(probe.into(), json!({"sha256":"3".repeat(64)}));
        let changed = verification_hash(&root, &inputs, &ui)?;
        assert_ne!(base, changed);
        ui.insert(probe.into(), json!({"sha256":"4".repeat(64)}));
        assert_ne!(verification_hash(&root, &inputs, &ui)?, changed);
        ui.insert(probe.into(), json!({"link":"elsewhere"}));
        assert!(verification_hash(&root, &inputs, &ui).is_err());
        Ok(())
    }

    #[test]
    fn actual_inline_roles_invalidate_methods_without_silently_reading_another_version(
    ) -> AnyhowResult<()> {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        let src = root.join("gateway/src");
        fs::create_dir_all(&src)?;
        let main = "gateway/src/lib.rs";
        let observer = "gateway/src/observe.rs";
        let ordinary = "#[cfg(ng_measurement)] mod observe;\nfn app() {}\n#[cfg(test)] mod tests { fn check() {} }";
        let mut entries =
            BTreeMap::from([("Cargo.lock".to_owned(), json!({"sha256":"a".repeat(64)}))]);
        let browser = BTreeMap::new();
        let write =
            |name: &str, body: &str, entries: &mut BTreeMap<String, Value>| -> AnyhowResult<()> {
                let file = root.join(name);
                fs::write(&file, body)?;
                entries.insert(name.into(), json!({"sha256":super::digest(&file)?}));
                Ok(())
            };
        write(main, ordinary, &mut entries)?;
        write(observer, "fn record() {}", &mut entries)?;
        let original = verification_hash(&root, &entries, &browser)?;
        write(main, &ordinary.replace("app()", "app_v2()"), &mut entries)?;
        assert_eq!(verification_hash(&root, &entries, &browser)?, original);
        write(
            main,
            &ordinary.replace("check()", "check_more()"),
            &mut entries,
        )?;
        assert_ne!(verification_hash(&root, &entries, &browser)?, original);
        write(main, ordinary, &mut entries)?;
        fs::write(root.join(observer), "fn changed() {}")?;
        assert!(verification_hash(&root, &entries, &browser).is_err());
        write(observer, "fn changed() {}", &mut entries)?;
        assert_ne!(verification_hash(&root, &entries, &browser)?, original);
        Ok(())
    }
}
