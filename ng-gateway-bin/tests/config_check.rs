//! Qualify the actual configuration-only Gateway CLI, including deployed templates.

use std::{error::Error, fs, path::Path, process::Command};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

fn checker(path: &Path, directory: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_ng-gateway-bin"));
    command
        .current_dir(directory)
        .env_clear()
        .args(["--check-config", "--config"])
        .arg(path);
    command
}

#[test]
fn deployed_templates_use_the_startup_loader() -> TestResult {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or("Gateway workspace parent is missing")?;
    let runtime = tempdir()?;
    for relative in [
        "gateway.toml",
        "deploy/docker/resources/gateway.toml",
        "deploy/linux/resources/gateway.toml",
    ] {
        let output = checker(&workspace.join(relative), runtime.path()).output()?;
        assert!(
            output.status.success(),
            "Configuration {relative} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, b"Configuration is valid\n");
    }
    assert!(fs::read_dir(runtime.path())?.next().is_none());
    Ok(())
}

#[test]
fn homebrew_checks_the_formula_rendered_configuration() -> TestResult {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or("Gateway workspace parent is missing")?;
    let runtime = tempdir()?;
    let template = workspace.join("deploy/homebrew/resources/gateway.toml");
    let raw = checker(&template, runtime.path()).output()?;
    assert!(!raw.status.success());
    assert!(String::from_utf8(raw.stderr)?.contains("invalid general.engineering"));

    let validator = runtime
        .path()
        .join("Package \"with spaces\"\\")
        .join("xmllint");
    let rendered = Command::new("ruby")
        .arg("-r")
        .arg(workspace.join("deploy/homebrew/scripts/gateway_config.rb"))
        .args([
            "-e",
            "print NgGatewayHomebrewConfig.render(File.read(ARGV.fetch(0)), ARGV.fetch(1))",
        ])
        .arg(template)
        .arg(validator)
        .output()?;
    assert!(
        rendered.status.success(),
        "Homebrew configuration render failed: {}",
        String::from_utf8_lossy(&rendered.stderr)
    );
    let path = runtime.path().join("gateway.toml");
    fs::write(&path, rendered.stdout)?;
    let output = checker(&path, runtime.path()).output()?;
    assert!(
        output.status.success(),
        "Rendered Homebrew configuration failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"Configuration is valid\n");
    assert_eq!(fs::read_dir(runtime.path())?.count(), 1);
    Ok(())
}

#[test]
fn rejects_missing_malformed_and_unknown_configuration() -> TestResult {
    let runtime = tempdir()?;
    let path = runtime.path().join("gateway.toml");
    assert!(!checker(&path, runtime.path()).output()?.status.success());
    assert!(!checker(runtime.path(), runtime.path())
        .output()?
        .status
        .success());
    for (input, expected) in [
        ("[general\n", "TOML"),
        ("[genral]\nshutdown_timeout_ms = 60000\n", "unknown field"),
        ("[db.sqlite]\ntimeout = 2147483648\n", "SQLite busy timeout"),
    ] {
        fs::write(&path, input)?;
        let output = checker(&path, runtime.path()).output()?;
        let failure = String::from_utf8(output.stderr)?;
        assert!(!output.status.success() && output.stdout.is_empty());
        assert!(
            failure.contains(expected),
            "Unexpected rejection: {failure}"
        );
    }
    assert_eq!(fs::read_dir(runtime.path())?.count(), 1);
    Ok(())
}

#[test]
fn environment_overrides_use_the_same_value_limits() -> TestResult {
    let runtime = tempdir()?;
    let path = runtime.path().join("gateway.toml");
    fs::write(&path, "[db.sqlite]\ntimeout = 1000\n")?;
    let output = checker(&path, runtime.path())
        .env("NG__DB__SQLITE__TIMEOUT", "2147483648")
        .output()?;
    assert!(!output.status.success() && output.stdout.is_empty());
    assert!(String::from_utf8(output.stderr)?.contains("SQLite busy timeout"));
    assert_eq!(fs::read_dir(runtime.path())?.count(), 1);
    Ok(())
}
