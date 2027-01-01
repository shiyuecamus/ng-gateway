//! Check effective deployment settings before the Gateway startup parser consumes them.
use super::{
    abi::digest,
    bindings::{self, Gate, Observation},
    cargo,
    cases::CaseState,
    evidence::decode,
    execution::{CommandSpec, RunContext},
    receipts,
    release::capture::ReleaseSet,
    terminal::{self, TerminalState},
};
use crate::{package::version::GatewayVersion, workspace_root};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use toml_edit::DocumentMut;

#[derive(Deserialize)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
enum Deployment {
    Compose { document: Value },
    Helm { config: Value, deployment: Value },
}

fn settings(environment: &Value) -> AnyhowResult<BTreeMap<String, String>> {
    environment
        .as_object()
        .context("Expected an environment map")?
        .iter()
        .filter(|(key, _)| key.starts_with("NG__"))
        .map(|(key, value)| {
            Ok((
                key.clone(),
                value
                    .as_str()
                    .context("Expected a string gateway setting")?
                    .to_owned(),
            ))
        })
        .collect()
}

fn port(number: &Value) -> AnyhowResult<u16> {
    if let Some(value) = number.as_str() {
        return Ok(value.parse()?);
    }
    Ok(number.as_u64().context("Invalid port number")?.try_into()?)
}

fn inspect(input: Deployment, default_port: u16) -> AnyhowResult<Value> {
    match input {
        Deployment::Compose { document } => {
            let service = &document["services"]["gateway"];
            let ports = service["ports"]
                .as_array()
                .context("Gateway lacks Compose ports")?
                .iter()
                .map(|row| Ok((port(&row["target"])?, port(&row["published"])?)))
                .collect::<AnyhowResult<BTreeSet<_>>>()?;
            ensure!(
                ports.contains(&(default_port, 8978)),
                "Compose HTTP port differs from the Docker template"
            );
            let env = match service.get("environment") {
                Some(values) => settings(values)?,
                None => BTreeMap::new(),
            };
            Ok(json!({"settings":env,"ports":ports}))
        }
        Deployment::Helm { config, deployment } => {
            ensure!(
                config["kind"] == "ConfigMap" && deployment["kind"] == "Deployment",
                "Missing Helm resources"
            );
            let name = config["metadata"]["name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .context("Unnamed ConfigMap")?;
            let mut gateways = deployment["spec"]["template"]["spec"]["containers"]
                .as_array()
                .context("Missing pod containers")?
                .iter()
                .filter(|row| row["name"] == "gateway");
            let gateway = gateways.next().context("No Gateway container")?;
            ensure!(gateways.next().is_none(), "Multiple Gateway containers");
            ensure!(
                gateway["envFrom"]
                    .as_array()
                    .is_some_and(|refs| refs.iter().any(|row| row["configMapRef"]["name"] == name)),
                "Helm uses a different ConfigMap"
            );
            let env = settings(&config["data"])?;
            ensure!(!env.is_empty(), "No explicit Helm settings");
            if let Some(overrides) = gateway.get("env") {
                for entry in overrides.as_array().context("Invalid Helm override list")? {
                    let key = entry["name"].as_str().context("Unnamed Helm override")?;
                    if key.starts_with("NG__") {
                        let reference = &entry["valueFrom"]["configMapKeyRef"];
                        ensure!(
                            reference["name"] == name
                                && reference["key"] == key
                                && env.contains_key(key)
                                && entry.get("value").is_none(),
                            "Unverified Helm override {key}"
                        );
                    }
                }
            }
            let mut listeners = BTreeSet::new();
            for entry in gateway["ports"].as_array().context("Missing ports")? {
                let key = match entry["name"].as_str() {
                    Some("http") => "NG__WEB__PORT",
                    Some("https") => "NG__WEB__TLS__PORT",
                    _ => continue,
                };
                ensure!(listeners.insert(key), "Repeated Helm listener");
                if let Some(configured) = env.get(key) {
                    ensure!(
                        configured.parse::<u16>()? == port(&entry["containerPort"])?,
                        "Inconsistent Helm listener"
                    );
                }
            }
            ensure!(
                listeners.contains("NG__WEB__PORT"),
                "Missing Helm HTTP listener"
            );
            Ok(json!({"settings":env,"configmap":name}))
        }
    }
}

fn default_port() -> AnyhowResult<u16> {
    let path = workspace_root()?.join("deploy/docker/resources/gateway.toml");
    let template = fs::read_to_string(path)?.parse::<DocumentMut>()?;
    let default_port = template
        .get("web")
        .and_then(|web| web.get("port"))
        .and_then(|v| v.as_integer())
        .context("Missing default web port")?
        .try_into()?;
    Ok(default_port)
}

pub(super) const TESTS: [&str; 5] = [
    "deployed_templates_use_the_startup_loader",
    "deployed_configuration_rejects_an_external_schema_program",
    "rejects_missing_malformed_and_unknown_configuration",
    "environment_overrides_use_the_same_value_limits",
    "launch_directory_and_missing_installation_suffix_resolve_independently",
];
pub(super) const HELM_OVERRIDES: [bool; 2] = [false, true];
pub(super) const COMPOSE: [&str; 3] = [
    "deploy/compose/docker-compose.single.yaml",
    "deploy/compose/docker-compose.offline.yaml",
    "deploy/compose/docker-compose.observability.yaml",
];

pub(super) fn executables(facts: &Value) -> AnyhowResult<Value> {
    let manifest = workspace_root()?.join("ng-gateway-bin/Cargo.toml");
    let package = facts["package_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .context("Missing ng-gateway-bin Cargo identity")?;
    let mut selected = BTreeMap::new();
    for (name, kind, test, dir) in [
        ("ng-gateway-bin", "bin", false, "products"),
        (INTEGRATION, "test", true, "target"),
    ] {
        let mut candidates = facts["events"]
            .as_array()
            .context("Missing deployment events")?
            .iter()
            .filter(|row| {
                row["reason"] == "compiler-artifact"
                    && row["manifest_path"].as_str() == manifest.to_str()
                    && row["package_id"] == package
                    && row["target"]["name"] == name
                    && row["target"]["kind"] == json!([kind])
                    && row["profile"]["test"] == test
            });
        let event = candidates
            .next()
            .with_context(|| format!("Cargo omitted executable {name}"))?;
        ensure!(
            candidates.next().is_none(),
            "Cargo repeated executable {name}"
        );
        let mut owner =
            Path::new(facts[dir].as_str().context("Missing target path")?).join("release");
        if test {
            owner.push("deps");
        }
        let path = Path::new(event["executable"].as_str().context("No executable")?);
        ensure!(
            path.canonicalize()? == path && path.parent() == Some(&owner) && path.is_file(),
            "Executable escaped the Cargo target: {name}"
        );
        selected.insert(name, path);
    }
    Ok(serde_json::to_value(selected)?)
}

pub(super) fn cases(path: &Path) -> AnyhowResult<Value> {
    let raw = terminal::log(path)?;
    let expected: BTreeSet<_> = TESTS.iter().copied().collect();
    let mut observed = BTreeSet::new();
    let mut finished = false;
    for line in raw.lines() {
        if let Some(case) = line
            .strip_prefix("test ")
            .and_then(|s| s.strip_suffix(" ... ok"))
        {
            ensure!(
                !finished && observed.insert(case),
                "Repeated configuration case: {case}"
            );
        } else if line.starts_with("test result:") {
            ensure!(
                !finished
                    && line.starts_with(&format!(
                        "test result: ok. {} passed; 0 failed; 0 ignored;",
                        expected.len()
                    ))
                    && observed == expected,
                "Incomplete configuration terminal"
            );
            finished = true;
        } else {
            ensure!(
                !line.starts_with("test "),
                "Unexpected configuration case: {line}"
            );
        }
    }
    ensure!(
        finished,
        "Configuration report lacks the exact startup test execution"
    );
    Ok(serde_json::to_value(observed)?)
}

pub(super) fn verify(facts: &Value) -> AnyhowResult<Value> {
    let report = &facts["report"];
    let paths = executables(facts)?;
    ensure!(
        report["test_executable"] == paths[INTEGRATION],
        "Changed configuration test owner"
    );
    for (key, value) in paths
        .as_object()
        .context("Missing configuration executables")?
    {
        let file = value.as_str().context("Missing executable path")?;
        ensure!(
            report["executables_sha256"][file] == digest(Path::new(file))?,
            "Configuration executable differs from its current Release build: {key}"
        );
    }
    ensure!(
        report["tests"] == cases(Path::new(facts["log"].as_str().context("Missing log")?))?,
        "Configuration tests changed"
    );
    let compose = report["compose"]
        .as_array()
        .context("Missing Compose templates")?;
    let helm = report["helm"].as_array().context("Missing Helm modes")?;
    ensure!(
        compose.len() == COMPOSE.len() && compose.iter().zip(COMPOSE).all(|(a, b)| a["file"] == b),
        "Missing or repeated Compose templates"
    );
    ensure!(
        helm.len() == HELM_OVERRIDES.len()
            && helm
                .iter()
                .zip(HELM_OVERRIDES)
                .all(|(row, mode)| row["runtime_overrides"] == mode),
        "Missing or repeated Helm modes"
    );
    Ok(Value::Null)
}

pub(super) fn parser(facts: &Value) -> AnyhowResult<Value> {
    let root = workspace_root()?;
    let template = root.join("deploy/docker/resources/gateway.toml");
    ensure!(
        facts["template"].as_str() == template.to_str()
            && facts["stdout"] == "Configuration is valid\n",
        "Unexpected startup configuration source or result"
    );
    let host = Path::new(facts["binary"].as_str().context("No parser host")?);
    ensure!(
        host.is_file() && host.canonicalize()? == host && host.ends_with("release/ng-gateway-bin"),
        "Invalid startup binary"
    );
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::{inspect, Deployment};
    use serde_json::json;

    #[test]
    fn compose_checks_the_published_mapping() {
        let compose = |published| Deployment::Compose {
            document: json!({"services":{"gateway":{"ports":[{"target":8080,"published":published}]}}}),
        };
        assert!(inspect(compose("8978"), 8080).is_ok());
        assert!(inspect(compose("8979"), 8080).is_err());
    }

    #[test]
    fn helm_checks_reference_and_effective_port() {
        let helm = |name, port| Deployment::Helm {
            config: json!({"kind":"ConfigMap","metadata":{"name":"gateway"},"data":{"NG__WEB__PORT":"8988"}}),
            deployment: json!({"kind":"Deployment","spec":{"template":{"spec":{"containers":[{"name":"gateway",
            "envFrom":[{"configMapRef":{"name":name}}],"ports":[{"name":"http","containerPort":port}]}]}}}}),
        };
        assert!(inspect(helm("gateway", 8988), 8978).is_ok());
        assert!(inspect(helm("other", 8988), 8978).is_err());
        assert!(inspect(helm("gateway", 8978), 8978).is_err());
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/configuration_executables.rs"]
mod ownership;

const PACKAGE: &str = "ng-gateway-bin";
const INTEGRATION: &str = "config_check";
const DOCKER_CONFIG: &str = "deploy/docker/resources/gateway.toml";
const MAX_DOCUMENT: u64 = 8 * 1024 * 1024;

/// Keep the data parser independent of deployment decisions. Ruby only converts safe YAML to JSON.
fn helm(
    root: &Path,
    run: &RunContext,
    dir: &Path,
    name: &str,
    overrides: bool,
) -> AnyhowResult<Value> {
    let mut renderer = CommandSpec::tool("helm", root, Duration::from_secs(60))?;
    renderer
        .command()
        .env("HOME", dir)
        .args(["template", "foundation-config"])
        .arg(root.join("deploy/helm/ng-gateway"))
        .arg("--show-only")
        .arg(format!("templates/{name}.yaml"))
        .arg("--set")
        .arg(format!("gateway.runtimeEnv.enabled={overrides}"));
    let rendered = execute(renderer, run, &dir.join(name), &[])?;
    let mut yaml = CommandSpec::tool("ruby", dir, Duration::from_secs(60))?;
    yaml.command().args([
        "-r",
        "yaml",
        "-r",
        "json",
        "-e",
        "print JSON.generate(YAML.safe_load(STDIN.read))",
    ]);
    let raw = execute(
        yaml,
        run,
        &dir.join(format!("json-{name}")),
        rendered.as_bytes(),
    )?;
    decode(raw.as_bytes())
}

fn execute(
    mut spec: CommandSpec,
    run: &RunContext,
    stem: &Path,
    input: &[u8],
) -> AnyhowResult<String> {
    spec.limit_output(MAX_DOCUMENT)?;
    let process = spec.run(run, stem, input)?;
    let row = serde_json::to_value(&process)?;
    receipts::terminal(&stem.with_extension("json"), &row)?;
    process.require_success()?;
    ensure!(
        TerminalState::read_command(&row)? == TerminalState::Passed,
        "Invalid configuration process"
    );
    terminal::log(&process.log.context("Missing deployment output")?.path)
}

struct Parser<'a> {
    host: &'a Path,
    template: PathBuf,
    port: u16,
    run: &'a RunContext,
}

impl Parser<'_> {
    fn confirm(&self, dir: &Path, source: Deployment) -> AnyhowResult<Value> {
        let mut observed = inspect(source, self.port)?;
        let settings: BTreeMap<String, String> = serde_json::from_value(
            observed
                .as_object_mut()
                .and_then(|obj| obj.remove("settings"))
                .context("Missing rendered settings")?,
        )?;
        let check_dir = dir.join("runtime");
        fs::create_dir(&check_dir)?;
        let mut check = CommandSpec::new(self.host, &check_dir, Duration::from_secs(10))?;
        check
            .command()
            .env_clear()
            .envs(&settings)
            .args(["--check-config", "--config"])
            .arg(&self.template);
        let raw = execute(check, self.run, &dir.join("parser"), &[])?;
        parser(&json!({"binary":self.host,"template":self.template,"stdout":raw}))?;
        ensure!(
            check_dir.read_dir()?.next().is_none(),
            "Read-only parser modified its working directory"
        );
        observed["settings_keys"] = json!(settings.keys().collect::<Vec<_>>());
        observed["parser_terminal_sha256"] = json!(digest(&dir.join("parser.json"))?);
        Ok(observed)
    }
}

/// Resolve the two executables from this metadata and event stream, preserving the separate roots.
pub(super) fn measure(
    root: &Path,
    dir: &Path,
    release: &ReleaseSet,
    run: &RunContext,
) -> AnyhowResult<Value> {
    let budget = run.bounded(Duration::from_secs(1200))?;
    let mut targets = cargo::targets(
        root,
        &release.directory.join("cargo-metadata.stdout"),
        BTreeSet::from([(PACKAGE.to_owned(), INTEGRATION.to_owned())]),
    )?;
    let owner = targets
        .pop()
        .context("Missing configuration integration target")?;
    let events = release
        .events
        .iter()
        .filter(|row| row["package_id"] == owner.package_id && row["executable"].is_string())
        .collect::<Vec<_>>();
    let mut facts = json!({"package_id":owner.package_id,"target":release.roots.intermediates,"products":release.roots.products,
        "events":events,"log":dir.join("config-tests.stdout")});
    let programs = executables(&facts)?;
    let binary = Path::new(
        programs[PACKAGE]
            .as_str()
            .context("No configuration host")?,
    );
    let test = Path::new(
        programs[INTEGRATION]
            .as_str()
            .context("No configuration suite")?,
    );
    let hashes = BTreeMap::from([
        (binary.to_owned(), digest(binary)?),
        (test.to_owned(), digest(test)?),
    ]);
    release.verify(&hashes)?;
    let mut suite = CommandSpec::libtest(
        test,
        owner.manifest.parent().context("Missing package root")?,
    )?;
    suite
        .command()
        .env_clear()
        .env(format!("CARGO_BIN_EXE_{PACKAGE}"), binary)
        .arg("--test-threads=1");
    suite.inherit(&[
        "HOME", "TMPDIR", "TEMP", "TMP", "PATH", "LANG", "LC_ALL", "TZ",
    ]);
    execute(suite, &budget, &dir.join("config-tests"), &[])?;
    let tests = cases(&dir.join("config-tests.stdout"))?;
    let parser = Parser {
        host: binary,
        template: root.join(DOCKER_CONFIG),
        port: default_port()?,
        run: &budget,
    };
    let product = GatewayVersion::declared(root)?.to_string();
    let mut compose = Vec::new();
    for (index, file) in COMPOSE.into_iter().enumerate() {
        let folder = dir.join(format!("compose-{index}"));
        fs::create_dir(&folder)?;
        let mut spec = CommandSpec::tool("docker", root, Duration::from_secs(60))?;
        spec.inherit(&["HOME"]);
        spec.command()
            .env("GATEWAY_TAG", &product)
            .args([
                "compose",
                "--env-file",
                "/dev/null",
                "--project-name",
                "foundation-config",
                "-f",
            ])
            .arg(root.join(file))
            .args(["config", "--no-env-resolution", "--format", "json"]);
        let bytes = execute(spec, &budget, &folder.join("compose"), &[])?;
        let mut row = parser.confirm(
            &folder,
            Deployment::Compose {
                document: decode(bytes.as_bytes())?,
            },
        )?;
        row["file"] = json!(file);
        compose.push(row);
    }
    let mut modes = Vec::new();
    for overrides in HELM_OVERRIDES {
        let folder = dir.join(format!("helm-{overrides}"));
        fs::create_dir(&folder)?;
        let config = helm(root, &budget, &folder, "configmap", overrides)?;
        let deployment = helm(root, &budget, &folder, "deployment", overrides)?;
        let mut row = parser.confirm(&folder, Deployment::Helm { config, deployment })?;
        row["runtime_overrides"] = json!(overrides);
        modes.push(row);
    }
    let mut tools = BTreeMap::new();
    for (key, tool, args) in [
        (
            "docker_compose",
            "docker",
            &["compose", "version", "--short"][..],
        ),
        ("helm", "helm", &["version", "--short"][..]),
        ("ruby", "ruby", &["--version"][..]),
    ] {
        let mut spec = CommandSpec::tool(tool, root, Duration::from_secs(30))?;
        spec.inherit(&["HOME"]);
        spec.command().args(args);
        let version = execute(spec, &budget, &dir.join(format!("version-{key}")), &[])?;
        ensure!(
            !version.trim().is_empty(),
            "Missing effective {key} version"
        );
        tools.insert(key, version.trim().to_owned());
    }
    let tested = BTreeSet::<&str>::deserialize(&tests)?;
    let sha256 = hashes
        .get(test)
        .context("No configuration executable hash")?;
    let claims = bindings::observations(Gate::Config, |name| {
        tested.contains(name).then_some(Observation {
            state: CaseState::Passed,
            artifact: test,
            sha256,
            case: None,
        })
    })?;
    ensure!(
        claims.missing.is_empty(),
        "Missing configuration source observations"
    );
    release.verify(&hashes)?;
    let report = json!({"suite":"foundation","scope":"deployed_configuration","coverage":"complete","remaining":[],
        "tests":tests,"compose":compose,"helm":modes,"tools":tools,"executables_sha256":hashes,"test_executable":test,
        "source_scope":"workspace_rust_and_cargo","inputs_sha256":release.manifest["inputs_sha256"],"build":release.identity,
        "source_items":claims.items,"missing_source_scenarios":claims.missing});
    facts["report"] = report;
    verify(&facts)?;
    budget.check_active()?;
    Ok(facts["report"].take())
}
