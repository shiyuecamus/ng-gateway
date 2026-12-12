//! Qualify the actual configuration-only Gateway CLI, including deployed templates.

#[cfg(unix)]
use std::os::unix::fs as unix_fs;
use std::{env, error::Error, fs, path::Path, process::Command};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

fn gateway_command() -> Command {
    Command::new(
        env::var_os("CARGO_BIN_EXE_ng-gateway-bin")
            .expect("test runner must select its Gateway binary"),
    )
}

fn checker(path: &Path, directory: &Path) -> Command {
    let mut command = gateway_command();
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
    let environment = fs::read_to_string(workspace.join("deploy/env/.env.template"))?;
    let mut offline = checker(
        &workspace.join("deploy/docker/resources/gateway.toml"),
        runtime.path(),
    );
    for line in environment.lines() {
        if !line.is_empty() && !line.starts_with('#') {
            let (key, value) = line.split_once('=').ok_or("invalid offline env-file")?;
            offline.env(key, value);
        }
    }
    let output = offline.output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"Configuration is valid\n");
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
    let missing = checker(&path, runtime.path()).output()?;
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("Cannot open configuration file"));
    let launch = gateway_command()
        .current_dir(runtime.path())
        .env_clear()
        .env("NG_CONFIG", &path)
        .output()?;
    assert!(!launch.status.success());
    assert_eq!(launch.stderr, missing.stderr);
    assert!(fs::read_dir(runtime.path())?.next().is_none());
    assert!(!checker(runtime.path(), runtime.path())
        .output()?
        .status
        .success());
    for (input, expected) in [
        ("[general\n", "TOML"),
        ("[genral]\nshutdown_timeout_ms = 60000\n", "unknown field"),
        ("[web]\nworkers = 0\n", "pool sizes must be positive"),
        (
            "[general.runtime]\nmax_blocking_threads = 0\n",
            "pool sizes must be positive",
        ),
        (
            "[general.runtime]\nsupervised_task_limit = 3\n",
            "supervised_task_limit is 3; requires 4..=1024",
        ),
        (
            "[general.runtime]\nmax_executor_threads = 17\n",
            "executor threads exceed",
        ),
        (
            "[general.runtime]\nplugin_worker_threads = 0\n",
            "plugin runtime count, worker and blocking limits",
        ),
        (
            "[general.runtime]\nplugin_max_blocking_threads = 0\n",
            "plugin runtime count, worker and blocking limits",
        ),
        (
            "[general.runtime]\nmax_plugin_runtimes = 0\n",
            "plugin runtime count, worker and blocking limits",
        ),
        (
            "[general.runtime]\nmax_plugin_runtimes = 17\n",
            "executor threads exceed",
        ),
        (
            "[web]\nworkers = 8\nworker_max_blocking_threads = 7\n",
            "executor threads exceed",
        ),
        ("[cache]\ntype = \"moka\"\n", "unknown field"),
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
    for slots in [4, 5] {
        fs::write(
            &path,
            format!("[general.runtime]\nsupervised_task_limit = {slots}\n"),
        )?;
        assert!(checker(&path, runtime.path()).output()?.status.success());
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
    let retired = checker(&path, runtime.path())
        .env("NG__CACHE__TYPE", "moka")
        .output()?;
    assert!(!retired.status.success() && retired.stdout.is_empty());
    assert!(String::from_utf8(retired.stderr)?.contains("unknown field"));
    assert_eq!(fs::read_dir(runtime.path())?.count(), 1);
    Ok(())
}

#[cfg(unix)]
#[test]
fn launch_directory_and_missing_installation_suffix_resolve_independently() -> TestResult {
    let fixture = tempdir()?;
    let launcher = fixture.path().join("launcher");
    let selected = fixture.path().join("real");
    fs::create_dir(&launcher)?;
    fs::create_dir_all(selected.join("anchor"))?;
    unix_fs::symlink(selected.join("anchor"), launcher.join("entry"))?;
    let config = launcher.join("gateway.toml");
    fs::write(
        &config,
        "[general]\nruntime_dir='entry/../new/install'\n[db.sqlite]\npath='owned.db'\n",
    )?;
    let checked = checker(Path::new("gateway.toml"), &launcher).output()?;
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    assert!(!selected.join("new").exists());
    let initialized = gateway_command()
        .current_dir(&launcher)
        .env_clear()
        .args(["--init-empty", "--config", "gateway.toml"])
        .output()?;
    assert!(
        initialized.status.success(),
        "{}",
        String::from_utf8_lossy(&initialized.stderr)
    );
    assert!(selected.join("new/install/data/owned.db").is_file());
    assert!(!launcher.join("data").exists());
    assert!(!fixture.path().join("new").exists());
    Ok(())
}
