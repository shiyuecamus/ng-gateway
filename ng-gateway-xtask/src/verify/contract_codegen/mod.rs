//! Directional management declarations are generated from compiled Rust cases, then consumed by UI TypeScript.
use super::{
    abi::digest,
    cases::{self, CaseState},
    contracts::{self, Registry, Roots, Rule},
    evidence::{read_json, valid_hash},
    execution::{CommandSpec, RunContext},
    receipts,
    release::capture::ReleaseSet,
    terminal::{self, TerminalState},
    wire_fixtures::{self, FIXTURE},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use semver::Version;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    time::Duration,
};

const GENERATOR: &str = "ng-gateway-xtask/verification/contracts/page_contract_codegen.mjs";
const UI: &str = "ng-gateway-ui";
const APP: &str = "ng-gateway-ui/apps/web-antd";
const MANAGEMENT: &str = "ng-gateway-contracts/src/management";

fn sources(
    root: &Path,
    base: &Path,
    extension: &str,
    recurse: bool,
    inventory: &mut BTreeSet<PathBuf>,
) -> AnyhowResult<()> {
    for entry in root.join(base).read_dir()? {
        let entry = entry?;
        let path = base.join(entry.file_name());
        let kind = entry.file_type()?;
        ensure!(!kind.is_symlink(), "Redirected declaration source");
        if kind.is_dir() && recurse {
            sources(root, &path, extension, true, inventory)?;
        } else if kind.is_file() && path.extension().is_some_and(|ext| ext == extension) {
            inventory.insert(path);
        }
    }
    Ok(())
}

fn text<'a>(row: &'a Value, key: &str) -> AnyhowResult<&'a str> {
    row[key]
        .as_str()
        .filter(|v| !v.is_empty())
        .with_context(|| format!("Missing wire field {key}"))
}

/// Confirm all producer, formatter and actual consumer bytes both before and after generation.
pub(super) fn inputs(root: &Path, roots: &Roots) -> AnyhowResult<BTreeMap<PathBuf, String>> {
    Registry::check_selection(roots)?;
    let mut names = BTreeSet::from(
        [
            "ng-gateway-xtask/src/verify/contract_codegen/mod.rs",
            "ng-gateway-xtask/src/verify/cases/contracts.rs",
            GENERATOR,
            "ng-gateway-ui/.npmrc",
            "ng-gateway-ui/apps/web-antd/package.json",
            "ng-gateway-ui/apps/web-antd/tailwind.config.mjs",
            "ng-gateway-ui/package.json",
            "ng-gateway-ui/pnpm-lock.yaml",
            "ng-gateway-ui/pnpm-workspace.yaml",
            "ng-gateway-ui/.prettierrc.mjs",
            "ng-gateway-ui/eslint.config.mjs",
            "ng-gateway-ui/internal/lint-configs/eslint-config/package.json",
            "ng-gateway-ui/internal/lint-configs/eslint-config/build.config.ts",
            "ng-gateway-ui/internal/tailwind-config/package.json",
            "ng-gateway-ui/internal/tailwind-config/build.config.ts",
            "ng-gateway-ui/internal/lint-configs/prettier-config/package.json",
            "ng-gateway-ui/internal/lint-configs/prettier-config/index.mjs",
            "ng-gateway-contracts/src/management/control/observation.rs",
            "ng-gateway-contracts/src/management/schema.rs",
            "ng-gateway-contracts/src/management/metrics/snapshot.rs",
            "ng-gateway-contracts/src/management/network/request.rs",
            "ng-gateway-contracts/src/management/network/response.rs",
            "ng-gateway-contracts/src/management/engineering/request.rs",
            "ng-gateway-contracts/src/management/engineering/asset.rs",
            "ng-gateway-sdk/src/engineering/declarations.rs",
            "ng-gateway-sdk/src/engineering/namespaces/mod.rs",
            "ng-gateway-domain/src/domain/engineering_goose.rs",
        ]
        .map(PathBuf::from),
    );
    names.extend(["package.json", "pnpm-lock.yaml"].map(|name| Path::new(FIXTURE).join(name)));
    for path in [
        "ng-gateway-ui/internal/lint-configs/eslint-config/src",
        "ng-gateway-ui/internal/tailwind-config/src",
    ] {
        sources(root, Path::new(path), "ts", true, &mut names)?;
    }
    sources(
        root,
        &Path::new(MANAGEMENT).join("engineering/browse"),
        "rs",
        false,
        &mut names,
    )?;
    sources(
        root,
        &Path::new(MANAGEMENT).join("engineering/publication"),
        "rs",
        true,
        &mut names,
    )?;
    for rule in roots.values() {
        let path = Path::new(rule.source);
        ensure!(
            path.starts_with("ng-gateway-contracts"),
            "Wire test lives outside the Contracts crate"
        );
        names.insert(path.to_owned());
        let module = Path::new(MANAGEMENT).join(rule.module.replace("::", "/"));
        let mut definitions = [module.with_extension("rs"), module.join("mod.rs")]
            .into_iter()
            .filter(|file| root.join(file).is_file());
        names.insert(definitions.next().context("Missing management module")?);
        ensure!(
            definitions.next().is_none(),
            "Ambiguous management wire owner"
        );
        names.insert(
            Path::new(APP)
                .join("tests/types")
                .join(format!("{}.ts", rule.prefix)),
        );
        for declaration in &rule.declarations {
            names.insert(Path::new(UI).join(rule.directory).join(declaration));
        }
    }
    names
        .into_iter()
        .map(|name| {
            let path = root.join(&name);
            ensure!(
                name.is_relative()
                    && path.canonicalize()? == path
                    && path.is_file()
                    && path.metadata()?.len() > 0,
                "Missing or redirected directional input {}",
                name.display()
            );
            Ok((name, digest(&path)?))
        })
        .collect()
}

fn tool(program: &str, cwd: &Path, timeout: u64) -> AnyhowResult<CommandSpec> {
    let mut spec = CommandSpec::tool(program, cwd, Duration::from_secs(timeout))?;
    spec.inherit(&["HOME", "COREPACK_HOME", "PNPM_HOME"]);
    spec.command().env("CI", "true");
    Ok(spec)
}

/// Record the executable and original streams even when the generator rejects an input.
fn stage(
    run: &RunContext,
    mut spec: CommandSpec,
    stem: &Path,
    export: Option<(&str, &Path)>,
) -> AnyhowResult<String> {
    let program = PathBuf::from(spec.command().get_program());
    let sha = digest(&program)?;
    if let Some((key, path)) = export {
        spec.command().env(key, path);
    }
    let outcome = spec.run(run, stem, &[])?;
    let mut record = serde_json::to_value(&outcome)?;
    record["program_sha256"] = json!(sha);
    if let Some((key, path)) = export {
        record["schema_export"] = json!({(key):path});
    }
    receipts::terminal(&stem.with_extension("json"), &record)?;
    outcome.require_success()?;
    ensure!(digest(&program)? == sha, "Replaced directional compiler");
    let stdout = terminal::log(&outcome.log.context("Missing generator stdout")?.path)?;
    let stderr = terminal::log(&outcome.stderr.context("Missing generator stderr")?.path)?;
    wire_fixtures::clean(&stdout, &stderr)?;
    Ok(stdout)
}

struct Generator<'a> {
    root: &'a Path,
    workspace: PathBuf,
    pnpm: String,
    run: &'a RunContext,
}

impl<'a> Generator<'a> {
    fn install(root: &'a Path, dir: &Path, run: &'a RunContext) -> AnyhowResult<Self> {
        let workspace = dir.join("tool-installation");
        fs::create_dir(&workspace)?;
        for name in [
            "package.json",
            "pnpm-lock.yaml",
            "page_contract_codegen.mjs",
        ] {
            let original = if name.ends_with(".mjs") {
                root.join(GENERATOR)
            } else {
                root.join(FIXTURE).join(name)
            };
            let copy = workspace.join(name);
            io::copy(&mut File::open(&original)?, &mut File::create_new(&copy)?)?;
            ensure!(
                digest(&original)? == digest(&copy)?,
                "Changed schema tool input"
            );
        }
        let package: Value = read_json(&workspace.join("package.json"))?;
        let pnpm = text(&package, "packageManager")?.to_owned();
        ensure!(
            pnpm.starts_with("pnpm@") && pnpm[5..].parse::<Version>().is_ok(),
            "Unpinned contract generator package manager"
        );
        let mut install = tool("corepack", &workspace, 300)?;
        install
            .command()
            .args([&pnpm, "install", "--frozen-lockfile", "--ignore-scripts"]);
        stage(run, install, &dir.join("tool-install"), None)?;
        Ok(Self {
            root,
            workspace,
            pnpm,
            run,
        })
    }

    fn generate(
        &self,
        resource: &str,
        rule: &Rule,
        case: &Value,
        dir: &Path,
    ) -> AnyhowResult<Value> {
        fs::create_dir(dir)?;
        let name = rule.name;
        let variable = rule.variable;
        let artifact = Path::new(text(case, "artifact")?);
        ensure!(
            case["package"] == "ng-gateway-contracts"
                && case["target"] == "lib"
                && CaseState::deserialize(&case["state"])? == CaseState::Passed
                && case["name"] == name
                && case["source"] == rule.source
                && case["id"] == rule.id
                && artifact.is_absolute()
                && artifact.canonicalize()? == artifact
                && case["artifact_sha256"] == digest(artifact)?,
            "No bound Contracts Release generator for {resource}"
        );
        let schema = dir.join("schema");
        let mut rust = CommandSpec::libtest(artifact, &self.root.join("ng-gateway-contracts"))?;
        rust.command().args([name, "--exact", "--test-threads=1"]);
        let log = stage(self.run, rust, &dir.join("rust"), Some((variable, &schema)))?;
        ensure!(
            cases::passed(&log, name),
            "Missing exact schema generator behavior {name}"
        );
        let ui = self.root.join(UI);
        let declarations = ui.join(rule.directory);
        let mut generator = tool("node", &ui, 120)?;
        generator
            .command()
            .arg(self.workspace.join("page_contract_codegen.mjs"))
            .arg(resource)
            .arg(&schema)
            .arg(dir.join("typescript"))
            .arg(&declarations);
        stage(self.run, generator, &dir.join("generator"), None)?;
        let prefix = &rule.prefix;
        let source = self
            .root
            .join(APP)
            .join("tests/types")
            .join(format!("{prefix}.ts"));
        ensure!(
            source.canonicalize()? == source && source.is_file(),
            "Missing UI consumer for {resource}"
        );
        let mut check = tool("corepack", &self.workspace, 120)?;
        check
            .command()
            .args([
                &self.pnpm,
                "exec",
                "tsc",
                "--strict",
                "--noEmit",
                "--target",
                "es2022",
                "--module",
                "esnext",
                "--moduleResolution",
                "bundler",
            ])
            .arg(&source);
        stage(self.run, check, &dir.join("consumer"), None)?;
        Ok(
            json!({"resource":resource,"id":rule.id,"name":name,"artifact":artifact,
            "artifact_sha256":case["artifact_sha256"],"schema_output_variable":variable}),
        )
    }
}

/// Every registered Rust root must execute its real generator and matching UI import program.
pub(super) fn qualify(
    root: &Path,
    dir: &Path,
    release: &ReleaseSet,
    run: &RunContext,
    cases: &Value,
    registry: &Registry,
) -> AnyhowResult<Value> {
    fs::create_dir(dir)?;
    let roots = &registry.roots;
    let hashes = inputs(root, roots)?;
    for (path, sha) in &hashes {
        ensure!(
            release.manifest["inputs_sha256"]
                [path.to_str().context("Invalid directional input")?]
                == *sha,
            "Different Release input {}",
            path.display()
        );
    }
    let mut bound = BTreeMap::new();
    for row in cases.as_array().context("Missing exact Rust cases")? {
        let id = text(row, "id")?;
        ensure!(bound.insert(id, row).is_none(), "Duplicate Rust case {id}");
    }
    let generator = Generator::install(root, dir, run)?;
    let mut report = json!({"state":TerminalState::Failed,"profile":"release","inputs_sha256":hashes,"cases":[],"roots":[],
        "outputs_sha256":{}});
    let process = (|| -> AnyhowResult<()> {
        for (resource, rule) in roots {
            let owner = bound
                .get(rule.id.as_str())
                .context("No matching management case")?;
            let path = text(owner, "artifact")?;
            ensure!(
                valid_hash(&owner["artifact_sha256"])
                    && release.manifest["executables_sha256"][path] == owner["artifact_sha256"],
                "Unrelated directional test target"
            );
            let generated = generator.generate(resource, rule, owner, &dir.join(resource))?;
            report["roots"]
                .as_array_mut()
                .context("No roots")?
                .push(json!(resource));
            report["cases"]
                .as_array_mut()
                .context("No observations")?
                .push(generated);
        }
        ensure!(
            inputs(root, roots)? == hashes,
            "Directional inputs changed while generating"
        );
        report["outputs_sha256"] =
            contracts::outputs(&json!({"directory":dir,"report":report,"cases":cases}))?;
        report["state"] = json!(TerminalState::Passed);
        Ok(())
    })();
    if let Err(error) = &process {
        report["error"] = json!(format!("{error:#}"));
    }
    receipts::terminal(&dir.join("report.json"), &report)?;
    process?;
    Ok(
        json!({"state":report["state"],"roots":report["roots"],"report_sha256":digest(&dir.join("report.json"))?}),
    )
}

#[cfg(test)]
#[path = "../../../tests/unit/directional_inputs.rs"]
mod tests;
