//! Capture the selected quality commands from one tool and UI selection.
use super::{
    abi::digest,
    evidence::{read_json, UiManifest},
    execution::{self, CommandSpec, ProcessOutcome, RunContext},
    receipts,
    release::inputs::Inputs,
    terminal::{self, ExitPolicy, TerminalState},
    ui_assertions,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use ng_gateway_ui_manifest::UiTreeId;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, path::Path, time::Duration};

struct SelectedUi<'a> {
    store: &'a Path,
    tree: UiTreeId,
}

/// Resolve each registered tool and the selected UI before entering the workspace build.
/// The commands are consumed once, under the original run budget.
pub(super) struct QualitySelection<'a> {
    ui: SelectedUi<'a>,
    commands: Vec<CommandSpec>,
}

impl<'a> QualitySelection<'a> {
    pub(super) fn prepare(root: &Path, inputs: &'a Inputs) -> AnyhowResult<Self> {
        let tree = inputs.external["ui_tree"]
            .as_str()
            .context("No expected public UI")?;
        let store = inputs.external["ui_store"]
            .as_str()
            .context("Quality checks require an embedded UI store")?;
        let ui = SelectedUi {
            store: Path::new(store),
            tree: tree.parse()?,
        };
        let commands = COMMANDS
            .iter()
            .map(|(_, args)| CommandSpec::tool(args[0], root, Duration::from_secs(1800)))
            .collect::<AnyhowResult<_>>()?;
        Ok(Self { ui, commands })
    }
}

/// Keep the portable manifest, not a dependency on the original runner's store path.
pub(super) fn verify_artifact(selected: &Value, record: &Value) -> AnyhowResult<()> {
    let tree = UiTreeId::deserialize(selected)?;
    let manifest =
        UiManifest::deserialize(&record["manifest"]).context("Missing selected UI manifest")?;
    let ui = manifest.verify(tree)?;
    let digest = hex::encode(Sha256::digest(UiManifest::transcript(ui)));
    ensure!(
        record["tree"] == *selected
            && record["files"].as_u64() == Some(ui.files)
            && record["content_bytes"].as_u64() == Some(ui.bytes)
            && record["stdout_sha256"] == digest,
        "Current Release lacks its verified embedded UI tree or file inventory"
    );
    Ok(())
}

/// Only these selected commands may contribute engineering quality evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Check {
    Format,
    Artifact,
    Lint,
    Declarations,
    Discovery,
    Unit,
    Typecheck,
    E2eTypecheck,
}

impl Check {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Format => "fmt",
            Self::Artifact => "ui_artifact",
            Self::Lint => "ui_lint",
            Self::Declarations => "ui_declarations",
            Self::Discovery => "ui_discovery",
            Self::Unit => "ui_unit",
            Self::Typecheck => "ui_typecheck",
            Self::E2eTypecheck => "ui_e2e_typecheck",
        }
    }

    fn observe(
        self,
        root: &Path,
        stem: &Path,
        selected: &SelectedUi<'_>,
        result: &ProcessOutcome,
    ) -> AnyhowResult<Value> {
        ensure!(
            result.state == result.facts.verdict(ExitPolicy::Command)?,
            "Quality terminal inconsistent with process facts"
        );
        let (stdout, stderr) = result.original_logs(stem)?;
        let (out, err) = (&stdout.path, &stderr.path);
        let mut observed = json!({"state":result.state,"exit_code":result.facts.exit_code,
            "stdout_sha256":stdout.sha256,
            "stderr_sha256":stderr.sha256});
        if result.state != TerminalState::Passed {
            return Ok(observed);
        }
        match self {
            Self::Artifact => {
                let manifest = UiManifest::read(selected.store, selected.tree)?;
                let ui = manifest.verify(selected.tree)?;
                ensure!(
                    terminal::log(out)? == UiManifest::transcript(ui),
                    "Release UI tree or inventory changed"
                );
                observed["tree"] = json!(ui.id);
                observed["files"] = json!(ui.files);
                observed["content_bytes"] = json!(ui.bytes);
                observed["manifest"] = serde_json::to_value(manifest)?;
            }
            Self::Discovery => {
                let listing = ui_assertions::discover(root, out)?;
                observed["selected"] = serde_json::to_value(listing.selected)?;
                observed["order"] = serde_json::to_value(listing.order)?;
                observed["ui_root"] = json!(listing.root);
                observed["stdout_bytes"] = json!(stdout.bytes);
            }
            Self::Unit => {
                let unit: Value = read_json(out)?;
                let (suites, tests) = terminal::checked_unit_tests(&unit)?;
                observed["suites"] = json!(suites);
                observed["tests"] = json!(tests);
                observed["files"] = ui_assertions::evidence(root, &unit)?;
            }
            Self::Declarations | Self::Typecheck | Self::E2eTypecheck | Self::Lint => {
                let name = self.name();
                for file in [out, err] {
                    for line in terminal::log(file)?.lines() {
                        ensure!(
                            !line.contains("error TS")
                                && !line.starts_with("Error:")
                                && !line.contains("error vue-tsc"),
                            "Unresolved {name} diagnostic: {line}"
                        );
                    }
                }
                if self == Self::Declarations {
                    let file = out
                        .parent()
                        .context("Missing declaration output")?
                        .join("out/use-tabs-view-scroll.d.ts");
                    ensure!(
                        terminal::log(&file)?.contains("export declare function useTabsViewScroll"),
                        "Missing emitted scroll viewport declaration"
                    );
                    observed["artifact_sha256"] = json!(digest(&file)?);
                }
            }
            Self::Format => {}
        }
        Ok(observed)
    }
}

/// Relative paths and explicit flags are fingerprinted separately from temporary directories.
pub(super) const COMMANDS: [(Check, &[&str]); 8] = [
    (Check::Format, &["cargo", "fmt", "--all", "--", "--check"]),
    (
        Check::Artifact,
        &["cargo", "xtask", "verify-ui", "--dir", "{store}"],
    ),
    (Check::Lint, &["pnpm", "--dir", "{ui}", "run", "lint"]),
    (
        Check::Declarations,
        &[
            "pnpm",
            "--dir",
            "{ui}",
            "exec",
            "vue-tsc",
            "--project",
            "packages/@core/ui-kit/tabs-ui/tsconfig.json",
            "--declaration",
            "--emitDeclarationOnly",
            "--noEmit",
            "false",
            "--declarationMap",
            "false",
            "--incremental",
            "false",
            "--outDir",
            "{out}",
        ],
    ),
    (
        Check::Discovery,
        &[
            "pnpm",
            "--dir",
            "{ui}",
            "exec",
            "vitest",
            "list",
            "--dom",
            "--includeTaskLocation",
            "--no-cache",
            "--json",
            "--maxWorkers=1",
        ],
    ),
    (
        Check::Unit,
        &[
            "pnpm",
            "--dir",
            "{ui}",
            "exec",
            "vitest",
            "run",
            "--dom",
            "--includeTaskLocation",
            "--no-cache",
            "--reporter=json",
            "--maxWorkers=1",
        ],
    ),
    (
        Check::Typecheck,
        &["pnpm", "--dir", "{app}", "run", "typecheck"],
    ),
    (
        Check::E2eTypecheck,
        &["pnpm", "--dir", "{app}", "run", "typecheck:e2e"],
    ),
];

pub(super) fn signature(words: &[&str]) -> AnyhowResult<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(words)?)))
}

pub(super) fn capture(
    root: &Path,
    directory: &Path,
    target: &Path,
    selected: QualitySelection<'_>,
    run: &RunContext,
) -> AnyhowResult<Value> {
    fs::create_dir(directory)?;
    let ui = root.join("ng-gateway-ui");
    let app = ui.join("apps/web-antd");
    let mut facts = BTreeMap::new();
    for ((check, args), mut spec) in COMMANDS.into_iter().zip(selected.commands) {
        let key = check.name();
        run.check_active()?;
        let work = directory.join(key);
        fs::create_dir(&work)?;
        let out = work.join("out");
        spec.inherit(&[
            "HOME",
            "CARGO_HOME",
            "RUSTUP_HOME",
            "RUSTUP_TOOLCHAIN",
            "CARGO_NET_OFFLINE",
            "PNPM_HOME",
            "CI",
            "NODE_OPTIONS",
            "COREPACK_HOME",
            "SDKROOT",
        ]);
        spec.command()
            .env("CARGO_BUILD_JOBS", execution::build_jobs())
            .env("CARGO_TARGET_DIR", target);
        for word in &args[1..] {
            match *word {
                "{ui}" => spec.command().arg(&ui),
                "{app}" => spec.command().arg(&app),
                "{store}" => spec.command().arg(selected.ui.store),
                "{out}" => spec.command().arg(&out),
                literal => spec.command().arg(literal),
            };
        }
        let stem = work.join("command");
        let result = spec.run(run, &stem, &[])?;
        let row = serde_json::to_value(&result)?;
        receipts::terminal(&work.join("terminal.json"), &row)?;
        let mut observation = match check.observe(root, &stem, &selected.ui, &result) {
            Ok(outcome) => outcome,
            Err(error) => {
                json!({"state":"UNVERIFIED","exit_code":row["exit_code"],"stdout_sha256":row["log"]["sha256"],
                "detail":format!("{error:#}").chars().take(2048).collect::<String>()})
            }
        };
        observation["command_sha256"] = json!(signature(args)?);
        observation["terminal_sha256"] = json!(digest(&work.join("terminal.json"))?);
        if let Err(error) = result.require_success() {
            observation["detail"] = json!(format!("{error:#}"));
        }
        ensure!(
            facts.insert(key, observation).is_none(),
            "Duplicate quality command"
        );
    }
    run.check_active()?;
    let mut checks = serde_json::to_value(facts)?;
    reconcile(root, &mut checks);
    Ok(checks)
}

/// Preserve a failed collection or execution, including its primary command diagnostics.
fn reconcile(root: &Path, checks: &mut Value) {
    if [Check::Discovery, Check::Unit].iter().all(|check| {
        matches!(
            TerminalState::deserialize(&checks[check.name()]["state"]),
            Ok(TerminalState::Passed)
        )
    }) {
        if let Err(error) = ui_assertions::verify(root, checks) {
            let record = &mut checks[Check::Unit.name()];
            record["state"] = json!("UNVERIFIED");
            record["detail"] = json!(format!("{error:#}").chars().take(2048).collect::<String>());
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::{reconcile, Check, CommandSpec, RunContext, SelectedUi};
    use anyhow::{Context, Result as AnyhowResult};
    use ng_gateway_ui_artifact::{UiArtifactStore, UiBuildLimits};
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use std::{env, fs};

    pub(in crate::verify) fn select_artifact(report: &mut Value) -> AnyhowResult<()> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let dist = base.join("dist");
        let path = base.join("store");
        fs::create_dir(&dist)?;
        fs::write(dist.join("index.html"), b"index")?;
        fs::write(dist.join("entry.js"), b"main")?;
        let id = UiArtifactStore::new(path.clone(), UiBuildLimits::default())?
            .publish(&dist)?
            .id;
        let original = fs::read_to_string(path.join(format!("manifests/{id}.jsonl")))?;
        let transcript = format!("UI {id} verified: 2 files, 9 content bytes\n");
        report["release"]["ui_tree"] = json!(id);
        let record = &mut report["quality_checks"]["ui_artifact"];
        record["tree"] = json!(id);
        record["files"] = json!(2);
        record["content_bytes"] = json!(9);
        record["stdout_sha256"] = json!(hex::encode(Sha256::digest(transcript)));
        record["manifest"] = json!(original);
        temp.close()?;
        Ok(())
    }

    #[test]
    fn invalid_vitest_results_do_not_erase_a_real_command_failure() -> AnyhowResult<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let stem = root.join("command");
        let mut spec = CommandSpec::libtest(&env::current_exe()?, &root)?;
        spec.command().arg("--invalid-test-option");
        let outcome = spec.run(&RunContext::install()?, &stem, &[])?;
        let selected = SelectedUi {
            store: &root,
            tree: [0; 32].into(),
        };
        let mut failed = Check::Discovery.observe(&root, &stem, &selected, &outcome)?;
        failed["detail"] = json!(outcome
            .require_success()
            .expect_err("Unsupported option")
            .to_string());
        assert!(failed["detail"]
            .as_str()
            .context("Missing process diagnostic")?
            .contains("invalid-test-option"));
        let mut entries = json!({"ui_discovery":failed,"ui_unit":{"state":"PASSED"}});
        reconcile(&root, &mut entries);
        assert_eq!(entries["ui_discovery"], failed);
        assert_eq!(entries["ui_unit"]["state"], "PASSED");
        entries["ui_discovery"] = json!({"state":"PASSED"});
        reconcile(&root, &mut entries);
        assert_eq!(entries["ui_unit"]["state"], "UNVERIFIED");
        fs::write(stem.with_extension("stderr"), b"another observation")?;
        assert!(Check::Discovery
            .observe(&root, &stem, &selected, &outcome)
            .is_err());
        Ok(())
    }
}
