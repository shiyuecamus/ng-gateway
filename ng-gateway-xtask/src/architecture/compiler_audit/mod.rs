//! Enforce compiler lint flags at the arguments Cargo actually passes to rustc.

use super::{
    authored::protected_lints,
    lint_inputs::{self, Suppression},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{self, Command, ExitStatus, Stdio},
};
use tempfile::Builder;

pub(crate) mod qualification;
pub(crate) mod receipts;

pub(crate) const EXECUTABLE_NAME: &str = "ng-gateway-rustc-audit";
const ROOT_ENV: &str = "NG_GATEWAY_RUSTC_AUDIT_ROOT";
const RECEIPTS_ENV: &str = "NG_GATEWAY_RUSTC_AUDIT_RECEIPTS";
const REGISTRY_ENV: &str = "NG_GATEWAY_RUSTC_AUDIT_LINTS";
const MAX_ARGUMENT_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Serialize)]
struct Invocation<'a> {
    schema_version: u32,
    suite: &'static str,
    package: String,
    package_version: String,
    package_directory: &'a Path,
    compiler: PathBuf,
    crate_name: &'a str,
    crate_root: PathBuf,
    crate_root_sha256: String,
    edition: &'a str,
    crate_types: Vec<&'a str>,
    target: Option<&'a str>,
    test: bool,
    test_harness: bool,
    cfg: Vec<&'a str>,
    build_script_out_dir: Option<PathBuf>,
    out_dir: PathBuf,
    extra_filename: Option<&'a str>,
    profile: Profile<'a>,
    completed: bool,
    artifacts: Vec<Artifact>,
    lint_registry_sha256: String,
    argument_file_sha256: &'a [String],
    suppressions: Vec<Suppression>,
    clippy_suppressions: Vec<Suppression>,
    findings: Vec<&'static str>,
}

#[derive(Serialize)]
struct Profile<'a> {
    opt_level: Option<&'a str>,
    debuginfo: Option<&'a str>,
    debug_assertions: Option<&'a str>,
    overflow_checks: Option<&'a str>,
}

#[derive(Deserialize, Serialize)]
struct Artifact {
    emit: String,
    artifact: PathBuf,
}

/// Cargo selects this mode by using the xtask executable under its compiler-audit name.
pub(crate) fn requested() -> bool {
    env::args_os().next().is_some_and(|name| {
        Path::new(&name)
            .file_stem()
            .is_some_and(|stem| stem == EXECUTABLE_NAME)
    })
}

/// Enforce first-party arguments and delegate the original compiler exit status.
pub(crate) fn run() -> AnyhowResult<()> {
    let mut arguments = env::args_os().skip(1);
    let compiler = arguments
        .next()
        .context("Cargo did not select a compiler")?;
    let mut command = Command::new(&compiler);
    if let Some(directory) = audited_package()? {
        let (arguments, files) = expand_arguments(arguments)?;
        if option(&arguments, "--emit").is_some() {
            let mut receipt = inspect(Path::new(&compiler), &directory, &arguments, &files)?;
            command.args(&arguments);
            return compile(command, &mut receipt);
        }
        command.args(arguments);
    } else {
        command.args(arguments);
    }
    forward(command)
}

fn audited_package() -> AnyhowResult<Option<PathBuf>> {
    let Some(directory) = env::var_os("CARGO_MANIFEST_DIR") else {
        return Ok(None);
    };
    let workspace = required_path(ROOT_ENV)?.canonicalize()?;
    let directory = PathBuf::from(directory).canonicalize()?;
    let Ok(relative) = directory.strip_prefix(workspace) else {
        return Ok(None);
    };
    if relative.starts_with("third-party") {
        return Ok(None);
    }
    Ok(Some(relative.to_path_buf()))
}

fn inspect<'a>(
    compiler: &Path,
    directory: &'a Path,
    arguments: &'a [String],
    files: &'a [String],
) -> AnyhowResult<Invocation<'a>> {
    let registry = fs::read_to_string(required_path(REGISTRY_ENV)?)
        .context("Read the selected compiler lint registry")?;
    let protected = protected_lints(&registry)?;
    let suppressions = lint_inputs::suppressions(arguments.iter().map(String::as_str), &protected)?;
    let clippy_suppressions = if compiler
        .file_stem()
        .is_some_and(|name| name == "clippy-driver")
    {
        // The pinned Clippy forwards its extra arguments in this environment value.
        let encoded = env::var("CLIPPY_ARGS").context("Missing Cargo Clippy arguments")?;
        let arguments = encoded
            .split("__CLIPPY_HACKERY__")
            .filter(|value| !value.is_empty());
        ensure!(
            !arguments.clone().any(|value| value.starts_with('@')),
            "Unsupported response file in cargo clippy arguments"
        );
        lint_inputs::suppressions(arguments, &protected)?
    } else {
        Vec::new()
    };
    let mut findings = Vec::new();
    if !suppressions.is_empty() {
        findings.push("compiler_lint_suppression");
    }
    if !clippy_suppressions.is_empty() {
        findings.push("clippy_lint_suppression");
    }
    if matches!(env::var("CARGO_BUILD_WARNINGS").as_deref(), Ok("allow")) {
        findings.push("cargo_warnings_disabled");
    }
    let cfg = options(arguments, "--cfg").collect::<Vec<_>>();
    findings.extend(cfg.iter().filter_map(|arg| private_build(arg)));
    let (crate_root, edition) = cargo_root(compiler, arguments)?;
    let receipt = Invocation {
        schema_version: 2,
        suite: "foundation",
        package: env::var("CARGO_PKG_NAME")
            .context("Cargo did not identify the compiled package")?,
        package_version: env::var("CARGO_PKG_VERSION")
            .context("Cargo did not identify the compiled package version")?,
        package_directory: directory,
        compiler: compiler.canonicalize()?,
        crate_name: option(arguments, "--crate-name").context("Compiler crate name is missing")?,
        crate_root_sha256: hex::encode(Sha256::digest(fs::read(&crate_root)?)),
        crate_root,
        edition,
        crate_types: options(arguments, "--crate-type")
            .flat_map(|value| value.split(','))
            .collect(),
        target: option(arguments, "--target"),
        test: is_test(arguments),
        test_harness: arguments.iter().any(|value| value == "--test"),
        cfg,
        build_script_out_dir: env::var_os("OUT_DIR").map(PathBuf::from),
        out_dir: Path::new(
            option(arguments, "--out-dir").context("Compiler output directory is missing")?,
        )
        .canonicalize()?,
        extra_filename: codegen(arguments, "extra-filename"),
        profile: Profile {
            opt_level: codegen(arguments, "opt-level"),
            debuginfo: codegen(arguments, "debuginfo"),
            debug_assertions: codegen(arguments, "debug-assertions"),
            overflow_checks: codegen(arguments, "overflow-checks"),
        },
        completed: false,
        artifacts: Vec::new(),
        lint_registry_sha256: hex::encode(Sha256::digest(registry.as_bytes())),
        argument_file_sha256: files,
        suppressions,
        clippy_suppressions,
        findings,
    };
    if !receipt.findings.is_empty() {
        let path = write_receipt(&receipt)?;
        anyhow::bail!(
            "RS006 rejected the compiler arguments of {} (receipt {})",
            receipt.package,
            path.display()
        );
    }
    ensure!(
        option(arguments, "--json")
            .is_some_and(|value| value.split(',').any(|kind| kind == "artifacts")),
        "Cargo did not request the compiler's artifact notifications"
    );
    Ok(receipt)
}

fn write_receipt(receipt: &Invocation<'_>) -> AnyhowResult<PathBuf> {
    let folder = required_path(RECEIPTS_ENV)?.canonicalize()?;
    let mut output = Builder::new()
        .prefix("rustc-")
        .suffix(".json")
        .tempfile_in(folder)?;
    serde_json::to_writer(output.as_file_mut(), receipt)?;
    output.write_all(b"\n")?;
    let (_, path) = output.keep()?;
    Ok(path)
}

/// The pinned Cargo passes the crate name, edition and positional root first.
/// When both wrappers are configured, Clippy also receives the real rustc before that prefix.
fn cargo_root<'a>(compiler: &Path, arguments: &'a [String]) -> AnyhowResult<(PathBuf, &'a str)> {
    let mut cargo = arguments;
    if compiler
        .file_stem()
        .is_some_and(|name| name == "clippy-driver")
        && cargo.first().is_some_and(|value| {
            Path::new(value)
                .file_stem()
                .is_some_and(|name| name == "rustc")
        })
    {
        cargo = &cargo[1..];
    }
    let [flag, _, edition, root, ..] = cargo else {
        anyhow::bail!("Unsupported Cargo compiler input prefix");
    };
    ensure!(
        flag == "--crate-name" && !root.starts_with('-'),
        "Unsupported Cargo crate root"
    );
    let edition = edition
        .strip_prefix("--edition=")
        .context("Cargo compiler edition is missing")?;
    let root = Path::new(root)
        .canonicalize()
        .context("Resolve Cargo crate root")?;
    ensure!(root.is_file(), "Cargo did not pass a source file");
    Ok((root, edition))
}

fn options<'a>(arguments: &'a [String], name: &'a str) -> impl Iterator<Item = &'a str> {
    arguments
        .iter()
        .enumerate()
        .filter_map(move |(index, argument)| {
            let suffix = argument.strip_prefix(name)?;
            if suffix.is_empty() {
                return arguments.get(index + 1).map(String::as_str);
            }
            suffix.strip_prefix('=')
        })
}

fn codegen<'a>(arguments: &'a [String], key: &str) -> Option<&'a str> {
    arguments
        .iter()
        .enumerate()
        .filter_map(|(index, option)| {
            let flag = if option == "-C" || option == "--codegen" {
                arguments.get(index + 1)?.as_str()
            } else {
                option
                    .strip_prefix("-C")
                    .or_else(|| option.strip_prefix("--codegen="))?
            };
            let (name, value) = flag.split_once('=').unwrap_or((flag, "yes"));
            (name == key).then_some(value)
        })
        .next_back()
}

/// Tee the actual rustc JSON stream so Cargo still receives its original diagnostics.
fn compile(mut command: Command, receipt: &mut Invocation<'_>) -> AnyhowResult<()> {
    let mut child = command
        .stderr(Stdio::piped())
        .spawn()
        .context("Start the selected compiler")?;
    let pipe = child
        .stderr
        .take()
        .context("Capture compiler diagnostics")?;
    let captured = collect_artifacts(BufReader::new(pipe), receipt);
    let status = child.wait().context("Wait for the selected compiler")?;
    captured?;
    receipt.completed = status.success();
    write_receipt(receipt)?;
    if !status.success() {
        process::exit(compiler_exit(status));
    }
    Ok(())
}

fn collect_artifacts(mut pipe: impl BufRead, receipt: &mut Invocation<'_>) -> AnyhowResult<()> {
    let mut diagnostics = io::stderr().lock();
    let mut line = Vec::new();
    while pipe.read_until(b'\n', &mut line)? != 0 {
        diagnostics.write_all(&line)?;
        let message = serde_json::from_slice::<Value>(&line).ok();
        line.clear();
        let Some(message) = message
            .filter(|value| value.get("$message_type").and_then(Value::as_str) == Some("artifact"))
        else {
            continue;
        };
        let mut output: Artifact = serde_json::from_value(message)?;
        if !matches!(output.emit.as_str(), "link" | "metadata") {
            continue;
        }
        output.artifact = output.artifact.canonicalize()?;
        ensure!(
            output.artifact.parent() == Some(receipt.out_dir.as_path()),
            "Compiler emitted a product outside its recorded output directory"
        );
        receipt.artifacts.push(output);
    }
    diagnostics.flush()?;
    Ok(())
}

fn compiler_exit(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = status.signal() {
        return 128 + signal;
    }
    status.code().unwrap_or(1)
}

fn required_path(name: &str) -> AnyhowResult<PathBuf> {
    let path = PathBuf::from(env::var_os(name).with_context(|| format!("Missing {name}"))?);
    ensure!(path.is_absolute(), "{name} must name an absolute path");
    Ok(path)
}

fn option<'a>(arguments: &'a [String], name: &str) -> Option<&'a str> {
    arguments.iter().enumerate().find_map(|(index, argument)| {
        let suffix = argument.strip_prefix(name)?;
        if suffix.is_empty() {
            return arguments.get(index + 1).map(String::as_str);
        }
        suffix.strip_prefix('=')
    })
}

/// Foundation builds and published artifacts cannot opt in to the
/// separate measurement and fault-injection graphs.
fn private_build(cfg: &str) -> Option<&'static str> {
    let name = cfg.split_once('=').map_or(cfg, |(name, _)| name).trim();
    match name.strip_prefix("r#").unwrap_or(name) {
        "ng_measurement" => Some("measurement_cfg"),
        "ng_abort_test" => Some("fault_injection_cfg"),
        _ => None,
    }
}

fn is_test(arguments: &[String]) -> bool {
    arguments
        .iter()
        .any(|arg| arg == "--test" || arg == "--cfg=test")
        || arguments
            .windows(2)
            .any(|pair| pair[0] == "--cfg" && pair[1] == "test")
}

fn expand_arguments(
    arguments: impl Iterator<Item = OsString>,
) -> AnyhowResult<(Vec<String>, Vec<String>)> {
    let mut expanded = Vec::new();
    let mut files = Vec::new();
    for argument in arguments {
        let argument = argument
            .into_string()
            .ok()
            .context("Non-UTF-8 compiler argument")?;
        let Some(path) = argument.strip_prefix('@') else {
            expanded.push(argument);
            continue;
        };
        ensure!(
            !path.starts_with("shell:"),
            "Unsupported shell compiler response file"
        );
        let mut input = String::new();
        File::open(path)
            .context("Open compiler response file")?
            .take(MAX_ARGUMENT_FILE_BYTES + 1)
            .read_to_string(&mut input)
            .context("Read compiler response file")?;
        ensure!(
            input.len() as u64 <= MAX_ARGUMENT_FILE_BYTES,
            "Compiler response file exceeds the audit limit"
        );
        // rustc expands only the original argument list. A literal leading @ in
        // the response would be expanded again by the delegated compiler.
        for line in input.lines() {
            ensure!(
                !line.starts_with('@'),
                "Unsupported literal response-file argument"
            );
            expanded.push(line.to_owned());
        }
        files.push(hex::encode(Sha256::digest(input.as_bytes())));
    }
    Ok((expanded, files))
}

#[cfg(unix)]
fn forward(mut compiler: Command) -> AnyhowResult<()> {
    Err(compiler.exec()).context("Execute the selected Rust compiler")
}

#[cfg(not(unix))]
fn forward(mut compiler: Command) -> AnyhowResult<()> {
    let status = compiler
        .status()
        .context("Execute the selected Rust compiler")?;
    ensure!(
        status.success(),
        "The selected Rust compiler failed with {status}"
    );
    Ok(())
}
