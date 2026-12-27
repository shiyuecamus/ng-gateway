//! Inspect the bytes that can enter an executable tree, including renamed or generated programs.
use super::UI;
use crate::{
    package::xsd,
    sdk::staging::COLLECTION_BROKER,
    verify::{
        browser::Selection,
        cases::Suite,
        checkout::git,
        kafka::Broker,
        peers::{self, runtime::PYTHON, Audience, Reference, NATIVE_BROKER},
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use serde::Deserialize;
use serde_json::Value;
use serde_saphyr::{from_slice_with_options, options, MergeKeyPolicy};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Cursor, Read},
    path::Path,
    str::{self, FromStr},
};
use syn::{LitByteStr, LitStr};
use zip::ZipArchive;

const SOURCE_LIMIT: u64 = 16 * 1024 * 1024;

pub(super) fn script_name(path: &Path) -> bool {
    path.extension().and_then(|v| v.to_str()).is_some_and(|s| {
        matches!(
            s.to_ascii_lowercase().as_str(),
            "py" | "pyw" | "pyc" | "pyo" | "pyi" | "pyz"
        )
    })
}

pub(super) fn reference(path: &Path) -> AnyhowResult<Vec<u8>> {
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_file() && path.canonicalize()? == path && meta.len() <= SOURCE_LIMIT,
        "Redirected or unbounded source {}",
        path.display()
    );
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    File::open(path)?
        .take(SOURCE_LIMIT + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == meta.len() && meta.len() == path.metadata()?.len(),
        "Input changed during inspection"
    );
    Ok(bytes)
}

/// Catch declarations in nested macro bodies independently of Rust's expanded release audit.
fn tokens(name: &str, stream: TokenStream, strings: &mut String) -> AnyhowResult<()> {
    let mut public = false;
    for item in stream {
        match item {
            TokenTree::Group(g) => {
                // Rust lowers documentation comments to #[doc = "..."] attributes.
                // Only that literal form is inert. Still inspect other macro arguments.
                if g.delimiter() == Delimiter::Bracket {
                    let mut values = g.stream().into_iter();
                    if matches!((values.next(),values.next(),values.next(),values.next()),
                        (Some(TokenTree::Ident(attr)),Some(TokenTree::Punct(separator)),Some(TokenTree::Literal(_)),None)
                        if attr=="doc" && separator.as_char()=='=')
                    {
                        continue;
                    }
                }
                tokens(name, g.stream(), strings)?;
            }
            TokenTree::Ident(id) => {
                ensure!(
                    !public || id != "use",
                    "Public import or macro-generated forwarding"
                );
                public = id == "pub";
            }
            TokenTree::Literal(value) => {
                let text = value.to_string();
                if text.starts_with(['r', '"', 'b']) {
                    if let Ok(literal) = syn::parse_str::<LitStr>(&text) {
                        let literal = literal.value();
                        if registered_literal(name, &literal) {
                            strings.push(';');
                        } else {
                            strings.push_str(&literal);
                        }
                    } else if let Ok(literal) = syn::parse_str::<LitByteStr>(&text) {
                        strings.push_str(&String::from_utf8_lossy(&literal.value()));
                    }
                }
                public = false;
            }
            TokenTree::Punct(_) => {
                public = false;
            }
        }
    }
    Ok(())
}

/// Charge every level of a nested ZIP to the same total. No member inherits an
/// executable exception from a matching repository-relative filename.
fn zip(bytes: &[u8], remaining: &mut u64, depth: u8) -> AnyhowResult<()> {
    ensure!(depth < 4, "Excessive archive nesting");
    let mut archive =
        ZipArchive::new(Cursor::new(bytes)).context("Unreadable executable archive")?;
    ensure!(archive.len() <= 16_384, "Excessive ZIP membership");
    for index in 0..archive.len() {
        let entry = archive.by_index(index)?;
        let path = entry.enclosed_name().context("Escaping ZIP path")?;
        ensure!(
            !script_name(&path) && !entry.is_symlink(),
            "A ZIP embeds a script or link"
        );
        if entry.is_dir() {
            continue;
        }
        let size = entry.size();
        ensure!(size <= SOURCE_LIMIT, "Unbounded source in ZIP");
        *remaining = remaining
            .checked_sub(size)
            .context("Archive expansion budget exceeded")?;
        let executable = entry.unix_mode().is_some_and(|mode| mode & 0o111 != 0);
        let mut data = Vec::with_capacity(usize::try_from(size)?);
        entry.take(size + 1).read_to_end(&mut data)?;
        ensure!(
            data.len() as u64 == size && !shebang(&data),
            "Unconfirmed or interpreter ZIP entry"
        );
        let name = format!(
            "archive/{}",
            path.to_str().context("Unrepresentable archive path")?
        );
        if data.starts_with(b"PK\x03\x04") {
            zip(&data, remaining, depth + 1)?;
        } else {
            source_bytes(&name, &data, executable || data.starts_with(b"#!"))?;
        }
    }
    Ok(())
}

pub(super) fn shebang(bytes: &[u8]) -> bool {
    bytes
        .strip_prefix(b"#!")
        .and_then(|raw| raw.split(|b| *b == b'\n').next())
        .is_some_and(|line| {
            let cmd = String::from_utf8_lossy(line).to_ascii_lowercase();
            cmd.contains("python")
                || cmd.contains("pypy")
                || cmd
                    .split_ascii_whitespace()
                    .any(|token| token == "py" || token.ends_with("/py"))
        })
}

/// Match reviewed protocol literals, never the enclosing source file. Negative
/// examples and the scanner itself are inspected separately from live commands.
fn registered_literal(name: &str, value: &str) -> bool {
    let roles = Audience::Browser.roles();
    match name {
        "ng-gateway-xtask/src/verify/peers/mod.rs" => {
            roles
                .iter()
                .any(|role| value == role.script() || value == role.interpreter())
                || peers::ENCODERS.iter().any(|(path, _)| value == *path)
                || value == "kafka-python"
        }
        "ng-gateway-xtask/src/verify/release/inputs.rs" => {
            roles.iter().any(|role| value == role.script())
                || peers::ENCODERS.iter().any(|(path, _)| value == *path)
        }
        "tests/support/src/peer.rs" => {
            [Reference::Cjt188, Reference::Dlt645, Reference::Mc]
                .iter()
                .any(|role| {
                    role.interpreter() == value
                        || Path::new(role.script())
                            .file_name()
                            .is_some_and(|v| v == value)
                })
                || value == "python"
        }
        "ng-gateway-xtask/src/verify/peers/runtime/mod.rs"
        | "ng-gateway-xtask/src/verify/peers/runtime/observed/mod.rs" => matches!(
            value,
            "NG_GATEWAY_REFERENCE_PYTHON"
                | "https://files.pythonhosted.org/packages/"
                | "bin/python"
                | "version = {PYTHON}"
                | "lib/python3.13/site-packages"
                | "Foreign Python site"
                | "Unregistered installed Python modules"
                | "--python"
                | "python-version"
                | "Python {PYTHON}"
                | "Independent peers require CPython {PYTHON}"
                | "Wrong venv or Python execution policy"
                | "cpython-313"
        ),
        "ng-gateway-xtask/src/verify/peers/runtime/melsec.rs" => matches!(
            value,
            "https://files.pythonhosted.org/packages/"
                | ".py"
                | "cython.py"
                | "{PACKAGE}/{module}.cpython-313-{abi}.so"
                | "No Python installation"
                | "include/python3.13"
                | "Python.h"
                | "Missing CPython development headers"
                | "Changed CPython extension build inputs"
                | "lib/python3.13/site-packages"
                | "compiler/cython.py"
                | "Missing CPython prefix"
        ),
        "ng-gateway-xtask/src/verify/gateway/history/frozen.rs" => value == "mqtt_fanout.py",
        "ng-gateway-xtask/src/verify/gateway/staging/tree.rs" => value == ".py",
        "ng-gateway-xtask/src/verify/isolation/mod.rs" => {
            value == ".py" || super::THIRD_PARTY.contains(&value)
        }
        "ng-gateway-xtask/src/verify/isolation/experiment/mod.rs" => value == "Python 3.13.13",
        "ng-gateway-xtask/src/verify/isolation/trace/mod.rs" => matches!(
            value,
            "python"
                | "python3"
                | "pypy"
                | "ipython"
                | "libpython"
                | "Native executable linked a Python runtime"
        ),
        _ => false,
    }
}

const E2E: &str = "ng-gateway-ui/apps/web-antd/tests/e2e/";

/// The IEC 104 journey can read its published result through a UA client.
/// Only the UA journey itself also owns an independent reference server.
fn commissioning_roles(file: &str) -> &'static [Reference] {
    match file {
        "opcua-commissioning.spec.ts" => &[Reference::OpcuaServer, Reference::OpcuaControl],
        "iec104-interrogation.spec.ts" => &[Reference::OpcuaControl],
        _ => &[],
    }
}

fn reference_line(name: &str, line: &str) -> bool {
    let Some(file) = name.strip_prefix(E2E) else {
        return false;
    };
    let roles = commissioning_roles(file);
    if !roles.is_empty() {
        return roles.iter().any(|role| reference_argument(*role, line));
    }
    let role=match file {
        "reference-peer.ts"=>return line=="!entry.endsWith('/bin/python') ||",
        "fixtures/broker-time-requirements.txt"=>return line=="kafka-python==2.3.2",
        "fixtures/time-brokers.compose.yaml"=>return line=="- bin/apply-config-from-env.py conf/standalone.conf && exec bin/pulsar standalone --advertised-address 127.0.0.1 --no-functions-worker --no-stream-storage",
        "mc-kernel.spec.ts"=>Reference::Mc,
        "cjt188-kernel.spec.ts"=>Reference::Cjt188,
        "dlt645-kernel.spec.ts"=>Reference::Dlt645,
        "iec61850-thingsboard.spec.ts"=>Reference::OpcuaControl,
        "time-semantics.spec.ts"=>Reference::OpcuaTime,
        "iec61850-publication.spec.ts"=>Reference::Mms,
        "opcua-read-window.spec.ts"|"opcua-subscription.spec.ts"=>Reference::OpcuaServer,
        "broker-time-peer.ts"=>Reference::Kafka,
        _=>return false,
    };
    reference_argument(role, line)
}

fn reference_argument(role: Reference, line: &str) -> bool {
    // Only a named input to the registered adapter can cross this boundary.
    if [
        "spawn",
        "exec(",
        "execFile",
        "eval(",
        "child_process",
        "'-m'",
        "'-c'",
        "require(",
        "import(",
    ]
    .iter()
    .any(|token| line.contains(token))
    {
        return false;
    }
    let variable = format!("process.env.{}", role.interpreter());
    if line.contains(&variable) {
        return !forbidden(
            &line
                .replace(&variable, "")
                .replace("const opcuaPython =", "")
                .replace("const probePython =", "")
                .replace("const python =", ""),
        );
    }
    let program = role.script().strip_prefix(E2E).map_or_else(
        || format!("../../../../../{}", role.script()),
        str::to_owned,
    );
    if line == format!("resolve(import.meta.dirname, '{program}'),")
        || line == format!("'{program}',")
    {
        return true;
    }
    match role{
        Reference::OpcuaControl=>matches!(line,"peerBinary && peerSource && opcuaPython"|"opcuaPython,"|
            "if (!opcuaPython) throw new Error('Missing independent FreeOpcUa client');"),
        Reference::OpcuaTime=>matches!(line,"!binary || !probePython,"|"if (!binary || !probePython)"|"if (!probePython)"|"probePython,"|
            "'Requires a qualified native protocol peer and a pinned independent asyncua Python environment',"),
        Reference::Mms|Reference::OpcuaServer=>line=="python,"||line.starts_with("test.skip(!python, 'Requires ")&&line.ends_with("');")
            ||line.starts_with("if (!python) throw new Error('Missing independent ")&&line.ends_with("');"),
        Reference::Kafka=>matches!(line,"const name = broker === 'kafka' ? 'kafka-python' : 'pulsar-client';"|"private readonly python: string,"|
            "const [python, kafka, kafkaContainer, pulsar, pulsarContainer, run, owner] ="|"!python ||"|
            "return new BrokerTimePeers(python, run, owner, {"|"this.python,"),
        _=>false,
    }
}

/// The comparison is scoped to executable syntax. Historical fixture words are never commands.
fn forbidden(line: &str) -> bool {
    let line = line.to_ascii_lowercase();
    let compact = line
        .chars()
        .filter(|c| !matches!(c, '\'' | '"' | '`' | '+' | ',' | ' ' | '\t' | '\\'))
        .collect::<String>();
    [
        "python",
        "pypy",
        "pyo3",
        "py_initialize",
        "py_run",
        "pyrun_",
        "pyconfig_",
        "pyimport_",
        "pybind11",
        "ng_gateway_verifier",
        "run_verifier(",
        "verifyevaluate",
        "verify/evaluate",
        "sdkvalidate",
    ]
    .iter()
    .any(|word| compact.contains(word))
        || line
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '.')
            .any(|token| script_name(Path::new(token)))
}

/// Matrix entries select the only two independent client audiences. Unknown
/// axes could grant the interpreter to additional jobs and are not allowed.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReferenceMatrix {
    include: Vec<Lane>,
}

#[derive(Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct Lane {
    suite: Suite,
    audience: Option<Audience>,
}

#[derive(Deserialize)]
struct Pipeline {
    jobs: BTreeMap<String, Job>,
    #[serde(flatten)]
    settings: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct Job {
    steps: Vec<Value>,
    #[serde(flatten)]
    settings: BTreeMap<String, Value>,
}

/// Review YAML scalars after decoding escapes and expanding aliases. The raw
/// execution trace remains the authority on which processes actually ran.
fn restricted(value: &Value) -> AnyhowResult<()> {
    match value {
        Value::Object(fields) => {
            for (name, child) in fields {
                ensure!(!forbidden(name), "Unexpected workflow interpreter field");
                restricted(child)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                restricted(item)?;
            }
        }
        Value::String(text) => executable_text("workflow-scalar", text, true)?,
        _ => {}
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant<'a> {
    id: &'a str,
    name: Option<&'a str>,
    #[serde(rename = "if")]
    condition: Option<&'a str>,
    run: Option<&'a str>,
    uses: Option<&'a str>,
    #[serde(default)]
    with: BTreeMap<&'a str, &'a str>,
    #[serde(default)]
    env: BTreeMap<&'a str, &'a str>,
}

impl Grant<'_> {
    /// This is a narrow exception for one command in one step, not a shell evaluator.
    fn command(&self, approved: &str) -> AnyhowResult<()> {
        ensure!(
            self.uses.is_none() && self.with.is_empty(),
            "Expected a workflow command"
        );
        let mut found = false;
        for line in self.run.context("Missing interpreter command")?.lines() {
            if line.trim() == approved && !found {
                found = true;
            } else {
                executable_text("workflow-command", line, true)?;
            }
        }
        ensure!(
            found,
            "Missing approved interpreter operation in {}",
            self.id
        );
        Ok(())
    }
}

fn workflow_roles(text: &str) -> AnyhowResult<()> {
    const SETUP: &str = "actions/setup-python@6d4fd22b20465ccc0f7354476588e8df7c9ca0e0";
    const CLIENTS: &str = "matrix.suite != 'lifecycle'";
    const PROBE: &str =
        "trace_lane probe /usr/bin/env python3 --version >/data/probe/version 2>&1 || probe=$?";
    let pipeline: Pipeline =
        from_slice_with_options(text.as_bytes(), options! {merge_keys:MergeKeyPolicy::Error})?;
    let mut setup = false;
    let mut clients = false;
    let mut probe = false;
    for (key, value) in &pipeline.settings {
        ensure!(!forbidden(key), "Unregistered workflow field");
        restricted(value)?;
    }
    for (name, job) in pipeline.jobs {
        ensure!(!forbidden(&name), "Unregistered workflow job");
        for (key, value) in &job.settings {
            ensure!(!forbidden(key), "Unregistered job field");
            restricted(value)?;
        }
        let system = name == "system-qualification";
        if system {
            let strategy = job
                .settings
                .get("strategy")
                .context("Missing live suite strategy")?;
            let mut lanes = ReferenceMatrix::deserialize(&strategy["matrix"])?.include;
            for (suite, audience) in [
                (Suite::Collection, Some(Audience::Browser)),
                (Suite::Delivery, Some(Audience::Delivery)),
                (Suite::Lifecycle, None),
            ] {
                let index = lanes
                    .iter()
                    .position(|entry| *entry == Lane { suite, audience })
                    .context("Missing reference audience")?;
                lanes.swap_remove(index);
            }
            ensure!(lanes.is_empty(), "Unexpected system audience");
        }
        for step in job.steps {
            let id = step.get("id").and_then(Value::as_str);
            if !matches!(
                id,
                Some("reference-runtime" | "reference-clients" | "compare-interpreters")
            ) {
                restricted(&step)?;
                continue;
            }
            let item = Grant::deserialize(&step)?;
            ensure!(
                item.name.is_none_or(|n| !forbidden(n)),
                "Unregistered step name"
            );
            match item.id {
                "reference-runtime" if system && !setup => {
                    ensure!(
                        item.condition == Some(CLIENTS)
                            && item.uses == Some(SETUP)
                            && item.with == BTreeMap::from([("python-version", PYTHON)])
                            && item.run.is_none()
                            && item.env.is_empty(),
                        "Reference interpreter setup escaped its suite"
                    );
                    setup = true;
                }
                "reference-clients" if system && setup && !clients => {
                    ensure!(
                        item.condition == Some(CLIENTS)
                            && item.env
                                == BTreeMap::from([
                                    ("AUDIENCE", "${{ matrix.audience }}"),
                                    (
                                        "NG_GATEWAY_REFERENCE_PYTHON",
                                        "${{ steps.reference-runtime.outputs.python-path }}"
                                    )
                                ]),
                        "Wrong client interpreter or audience"
                    );
                    item.command(
                        r#"echo "NG_GATEWAY_REFERENCE_PYTHON=${NG_GATEWAY_REFERENCE_PYTHON:?}""#,
                    )?;
                    clients = true;
                }
                "compare-interpreters" if name == "isolation" && !probe => {
                    ensure!(
                        item.condition.is_none() && item.env.is_empty(),
                        "Conditional interpreter probe"
                    );
                    item.command(PROBE)?;
                    probe = true;
                }
                _ => anyhow::bail!("Duplicate, out-of-order or misplaced reference step"),
            }
        }
    }
    ensure!(
        setup && clients && probe,
        "Missing registered reference interpreter steps"
    );
    Ok(())
}

const CHECK_WORKFLOW: &str = ".github/workflows/check-build.yml";

const TIME_BROKERS: &str = "apps/web-antd/tests/e2e/fixtures/time-brokers.compose.yaml";

/// GitHub and the stand-alone UI fixture must remain usable without invoking one another.
#[derive(Deserialize)]
struct Workflow {
    env: Inputs,
}

#[derive(Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
struct Inputs {
    mqtt_image: String,
    collection_mqtt_image: String,
    kafka_image: String,
    pulsar_image: String,
    xsd_source_url: String,
    xsd_source_sha256: String,
}

#[derive(Deserialize)]
struct Compose {
    services: BTreeMap<Broker, Service>,
}

#[derive(Deserialize)]
struct Service {
    image: String,
}

impl Inputs {
    fn check(&self, compose: &Compose) -> AnyhowResult<()> {
        xsd::verify_source(&self.xsd_source_url, &self.xsd_source_sha256)?;
        ensure!(
            self.mqtt_image == NATIVE_BROKER,
            "Unexpected MQTT_IMAGE broker"
        );
        ensure!(
            self.collection_mqtt_image == COLLECTION_BROKER,
            "Unexpected COLLECTION_MQTT_IMAGE broker"
        );
        for (broker, pull) in [
            (Broker::Kafka, &self.kafka_image),
            (Broker::Pulsar, &self.pulsar_image),
        ] {
            let pin = broker.image();
            ensure!(pin == pull, "Wrong CI prefetch for {broker:?}");
            let (repository, hash) = pin
                .split_once('@')
                .context("Missing approved image digest")?;
            let service = compose
                .services
                .get(&broker)
                .with_context(|| format!("Missing {broker:?} time fixture"))?;
            ensure!(
                service.image == format!("{repository}:{}@{hash}", broker.release()),
                "Wrong UI time fixture repository, release or digest for {broker:?}"
            );
        }
        Ok(())
    }
}

/// Use the selected submodule commit, rather than trusting a local copy of its deployment file.
pub(super) fn projections(root: &Path) -> AnyhowResult<()> {
    let link = git(root, &["rev-parse", "--verify", "HEAD:ng-gateway-ui"])?;
    let ui = root.join(UI);
    let head = git(&ui, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    ensure!(
        head == link,
        "Time fixture belongs to a different UI gitlink"
    );
    let selected = git(
        &ui,
        &[
            "cat-file",
            "blob",
            &format!("{}:{TIME_BROKERS}", link.trim()),
        ],
    )?;
    ensure!(
        reference(&ui.join(TIME_BROKERS))? == selected.as_bytes(),
        "Modified UI time fixture"
    );
    let inputs: Workflow = from_slice_with_options(
        &reference(&root.join(CHECK_WORKFLOW))?,
        options! {merge_keys:MergeKeyPolicy::Error},
    )?;
    let compose: Compose = from_slice_with_options(
        selected.as_bytes(),
        options! {merge_keys:MergeKeyPolicy::Error},
    )?;
    inputs.env.check(&compose)
}

fn executable_text(name: &str, text: &str, exec: bool) -> AnyhowResult<()> {
    if name == CHECK_WORKFLOW {
        return workflow_roles(text);
    }
    let file = Path::new(name);
    let rust = name.ends_with(".rs");
    let owner = name.starts_with("ng-gateway-xtask/src/")
        || name.starts_with("ng-gateway-xtask/peers/src/")
        || name.starts_with("ng-gateway-xtask/semantic/src/")
        || name.starts_with("ng-gateway-bench/src/")
        || name.starts_with("deploy/linux/scripts/factory/device-label/src/");
    let policy = name == "ng-gateway-xtask/src/verify/isolation/source.rs";
    let fixture = matches!(
        name,
        "ng-gateway-xtask/tests/unit/verification_isolation.rs"
            | "ng-gateway-xtask/tests/retired_commands.rs"
            | "ng-gateway-xtask/tests/unit/independent_runtime.rs"
            | "ng-gateway-xtask/tests/unit/isolation_traces.rs"
    );
    let boundary = matches!(
        name,
        "tests/support/src/peer.rs"
            | "ng-gateway-xtask/src/verify/peers/mod.rs"
            | "ng-gateway-xtask/src/verify/peers/runtime/mod.rs"
            | "ng-gateway-xtask/src/verify/peers/runtime/melsec.rs"
            | "ng-gateway-xtask/src/verify/peers/runtime/observed/mod.rs"
            | "ng-gateway-xtask/src/verify/release/inputs.rs"
            | "ng-gateway-xtask/src/verify/isolation/mod.rs"
            | "ng-gateway-xtask/src/verify/isolation/experiment/mod.rs"
            | "ng-gateway-xtask/src/verify/isolation/trace/mod.rs"
    );
    let source = exec
        || matches!(
            file.extension().and_then(|e| e.to_str()),
            None | Some(
                "rs" | "ts"
                    | "vue"
                    | "tsx"
                    | "js"
                    | "cjs"
                    | "mjs"
                    | "sh"
                    | "ps1"
                    | "bash"
                    | "zsh"
                    | "yaml"
                    | "yml"
                    | "toml"
                    | "cmd"
                    | "bat"
                    | "rb"
                    | "c"
                    | "h"
                    | "cc"
                    | "cpp"
                    | "json"
                    | "cmake"
                    | "Dockerfile"
                    | "pl"
                    | "mk"
            )
        );
    if rust
        && (owner
            || boundary
            || name.ends_with("build.rs")
            || text.contains("\\x")
            || text.contains("\\u{"))
    {
        let stream = TokenStream::from_str(text)
            .map_err(|_| anyhow::anyhow!("Unparseable Rust source {name}"))?;
        let mut literals = String::new();
        tokens(name, stream, &mut literals)?;
        if !policy && !fixture {
            ensure!(
                !forbidden(&literals.replace("-DLIBXML2_WITH_PYTHON=OFF", "")),
                "Unregistered Rust interpreter literal in {name}"
            );
        }
    }
    if !source {
        return Ok(());
    }
    for (i, raw) in text.lines().enumerate() {
        let line = raw.trim();
        // A test declaration can name the independent origin of a fixed vector.
        let line = if rust && line.starts_with("fn ") {
            line.split_once('(').map_or(line, |(_, args)| args)
        } else {
            line
        };
        if line.is_empty()
            || line.starts_with("//")
            || line.starts_with("# ")
            || line.starts_with("///")
        {
            continue;
        }
        if !rust
            && (line.starts_with("from ") && line.contains(" import ")
                || line.starts_with("def ") && line.ends_with(':')
                || line.starts_with("if __name__")
                || line.starts_with("import ")
                    && matches!(
                        line.split_whitespace().nth(1),
                        Some("os" | "sys" | "subprocess" | "pathlib")
                    ))
        {
            anyhow::bail!(
                "Embedded or renamed interpreter program in {name}:{}",
                i + 1
            );
        }
        if !forbidden(line) {
            continue;
        }
        if policy || fixture {
            continue;
        }
        if boundary {
            // All literals have already been checked, including escaped and split ones.
            ensure!(
                !line.contains("run_verifier(")
                    && !line.contains("NG_GATEWAY_VERIFIER")
                    && !line.contains("Command::new(\"python")
                    && !line.contains("CommandSpec::tool(\"python")
                    && !line.contains("\"-c\""),
                "Unregistered reference operation in {name}:{}",
                i + 1
            );
            continue;
        }
        if reference_line(name, line) {
            continue;
        }
        let known=match name{
            "ng-gateway-xtask/verification/isolation.Dockerfile"=>{
                line=="FROM python:3.13.13-slim-bookworm@sha256:355bfa66770995d7e9a0da4b3473b44d0cb451f6b56f5615ad9c39e3c4eca03f AS control-interpreter"
                    ||line==r#"test -z "$(find /usr -type f \( -name 'python[0-9]*' -o -name 'libpython*.so*' \) -print -quit)" && \"#
                    ||matches!(line,"COPY --from=control-interpreter /usr/local/bin/python3.13 /usr/local/bin/python3.13"
                        |"COPY --from=control-interpreter /usr/local/lib/libpython3.13.so.1.0 /usr/local/lib/"
                        |"COPY --from=control-interpreter /usr/local/lib/python3.13 /usr/local/lib/python3.13")
                    ||line=="RUN ldconfig && ln -s python3.13 /usr/local/bin/python3 && ln -s python3.13 /usr/local/bin/python"
            }
            "ng-gateway-ui/pnpm-lock.yaml"=>matches!(line,"'@cspell/dict-python@4.2.25':"|"'@cspell/dict-python': 4.2.25"),
            "ng-gateway-ui/turbo.json"=>Audience::Browser.roles().iter()
                .any(|role|line.trim_end_matches(',')==format!("\"{}\"",role.interpreter())),
            "ng-gateway-xtask/src/package/xsd/mod.rs"|"ng-gateway-xtask/tests/unit/validator_identity.rs" =>!forbidden(&line.replace("-DLIBXML2_WITH_PYTHON=OFF","")),
            "ng-gateway-southward/ethernet-ip/tests/fixtures/native-vectors/rockwell-template.json"=>line==r#""scope": "Published STRUCT_B example passed through the unmodified Python parser; no controller or network metadata claim","#,
            "ng-gateway-xtask/src/verify/gateway/history/frozen.rs" => {
                line.contains("contract.recorded_runner(&git, \"mqtt_fanout.py\",")
            }
            "ng-gateway-xtask/src/verify/gateway/staging/tree.rs" => {
                line.contains("!record.name.ends_with(\".py\")")
                    || line.contains("!relative.ends_with(\".py\")")
            }
            "ng-gateway-xtask/verification/system/requirements.txt"
            | "ng-gateway-xtask/verification/system/locks/broker.json"
            | "ng-gateway-xtask/verification/system/locks/mms.json"
            | "ng-gateway-xtask/verification/system/locks/opcua.json"
            | "ng-gateway-xtask/verification/system/locks/melsec.json" => true,
            _ => false,
        };
        ensure!(
            known,
            "Unregistered interpreter or retired verifier reference in {name}:{}",
            i + 1
        );
    }
    Ok(())
}

pub(super) fn check(name: &str, bytes: &[u8], exec: bool) -> AnyhowResult<()> {
    if let Some(file) = name
        .strip_prefix(E2E)
        .filter(|file| !commissioning_roles(file).is_empty() || *file == "reference-peer.ts")
    {
        Selection::Full.verify_reference_input(file, bytes)?;
    }
    ensure!(
        !script_name(Path::new(name)) && !shebang(bytes),
        "Unregistered interpreter file {name}"
    );
    if bytes.starts_with(b"PK\x03\x04")
        || ((exec || bytes.starts_with(b"#!")) && bytes.windows(4).any(|b| b == b"PK\x03\x04"))
    {
        let mut budget = 64 * 1024 * 1024;
        return zip(bytes, &mut budget, 0);
    }
    source_bytes(name, bytes, exec)
}
fn source_bytes(name: &str, bytes: &[u8], exec: bool) -> AnyhowResult<()> {
    if bytes.contains(&0) {
        ensure!(
            !exec
                && !bytes
                    .windows(9)
                    .any(|v| v.eq_ignore_ascii_case(b"libpython")),
            "Embedded or unregistered executable {name}"
        );
        return Ok(());
    }
    match str::from_utf8(bytes) {
        Ok(text) => executable_text(name, text, exec),
        Err(_) if !exec => Ok(()),
        Err(e) => Err(e).context("Non-UTF-8 executable"),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        check, projections, reference, reference_line, Broker, Compose, Workflow, CHECK_WORKFLOW,
        E2E, TIME_BROKERS, UI,
    };
    use crate::workspace_root;
    use anyhow::{Context, Result as AnyhowResult};
    use serde_saphyr::from_slice;
    use std::mem;

    #[test]
    fn commissioning_observers_are_scoped_to_exact_roles_and_verified_caller_bytes(
    ) -> AnyhowResult<()> {
        let root = workspace_root()?;
        let ua = format!("{E2E}opcua-commissioning.spec.ts");
        let station = format!("{E2E}iec104-interrogation.spec.ts");
        let helper = format!("{E2E}reference-peer.ts");
        for name in [&ua, &station, &helper] {
            let mut bytes = reference(&root.join(name))?;
            check(name, &bytes, false)?;
            bytes.extend(b"\nprobeReference();\n");
            assert!(check(name, &bytes, false).is_err());
        }
        let server = "const python = process.env.NG_A4_OPCUA_PYTHON;";
        let client = "process.env.NG_CONTROL_OPCUA_PYTHON ?? '',";
        assert!(reference_line(&ua, server));
        assert!(!reference_line(&station, server));
        for name in [&ua, &station] {
            assert!(reference_line(name, client));
            assert!(!reference_line(name, "process.env.NG_TIME_OPCUA_PYTHON,"));
            assert!(!reference_line(
                name,
                "resolve(import.meta.dirname, 'fixtures/other.py'),"
            ));
            assert!(!reference_line(
                name,
                "spawn(process.env.NG_CONTROL_OPCUA_PYTHON, []);"
            ));
        }
        assert!(!reference_line(
            "other/iec104-interrogation.spec.ts",
            client
        ));
        Ok(())
    }

    #[test]
    fn prefetch_and_time_brokers_reject_sibling_images_and_tag_drift() -> AnyhowResult<()> {
        let root = workspace_root()?;
        projections(&root)?;
        let mut workflow: Workflow = from_slice(&reference(&root.join(CHECK_WORKFLOW))?)?;
        let mut compose: Compose = from_slice(&reference(&root.join(UI).join(TIME_BROKERS))?)?;
        let env = &mut workflow.env;
        env.check(&compose)?;
        mem::swap(&mut env.collection_mqtt_image, &mut env.mqtt_image);
        assert!(env.check(&compose).is_err());
        mem::swap(&mut env.collection_mqtt_image, &mut env.mqtt_image);
        mem::swap(&mut env.kafka_image, &mut env.pulsar_image);
        assert!(env.check(&compose).is_err());
        mem::swap(&mut env.kafka_image, &mut env.pulsar_image);
        for broker in [Broker::Kafka, Broker::Pulsar] {
            let original = compose.services[&broker].image.clone();
            for value in [
                original.replace(broker.release(), "0.0.1"),
                original.replace("@sha256:", "@sha256:1"),
                format!("unapproved/{original}"),
            ] {
                compose
                    .services
                    .get_mut(&broker)
                    .context("Missing broker")?
                    .image = value;
                assert!(env.check(&compose).is_err());
            }
            compose
                .services
                .get_mut(&broker)
                .context("Missing broker")?
                .image = original;
        }
        env.check(&compose)?;
        env.xsd_source_sha256 = "b".repeat(64);
        assert!(env.check(&compose).is_err());
        Ok(())
    }
}
