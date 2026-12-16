//! Exercise the current CLI binary's accepted and retired command names.

use std::{env, error::Error, process::Command};

/// R024. A recheck has no authority to generate the missing summary or its directory.
#[test]
fn missing_results_cannot_be_created_or_qualified_by_recheck() -> Result<(), Box<dyn Error>> {
    let tool = env::var_os("CARGO_BIN_EXE_ng-gateway-xtask").ok_or("Missing verifier")?;
    let folder = tempfile::tempdir()?;
    let target = folder.path().join("uncreated");
    let child = Command::new(tool)
        .env("CARGO_TARGET_DIR", &target)
        .args(["verify", "foundation", "--recheck"])
        .output()?;
    assert_eq!(child.status.code(), Some(1));
    let reason = String::from_utf8(child.stderr)?;
    assert!(reason.contains("results are missing"), "{reason}");
    assert!(!target.try_exists()?);
    Ok(())
}

/// Parse inputs through the real CLI without starting a business worker.
#[test]
fn qualification_arguments_do_not_admit_other_roles_or_hidden_workers() -> Result<(), Box<dyn Error>>
{
    let tool = env::var_os("CARGO_BIN_EXE_ng-gateway-xtask").ok_or("No built verifier")?;
    for args in [
        &["verify", "job", "other"][..],
        &["verify", "job", "sdk", "--", "--local-archive", "file.tar"][..],
        &["verify", "job", "engineering", "--", "--help"][..],
        &[
            "verify",
            "job",
            "system-lifecycle",
            "--",
            "--systemd-machine",
            "../guest",
        ][..],
        &[
            "verify",
            "system",
            "--suite",
            "delivery",
            "--systemd-machine",
            "machine",
        ][..],
        &[
            "verify",
            "system",
            "--suite",
            "lifecycle",
            "--systemd-machine",
            "",
        ][..],
        &[
            "verify",
            "performance",
            "--suite",
            "components",
            "--comparison",
            "foundation",
        ][..],
        &[
            "verify",
            "performance",
            "--suite",
            "all",
            "--comparison",
            "delivery",
        ][..],
        &["sdk", "verify", "--commit", "not-a-revision"][..],
        &[
            "sdk",
            "verify",
            "--local-archive",
            "a",
            "--local-archive",
            "b",
        ][..],
        &["sdk", "stage", "--broker-image", "unbound:latest"][..],
        &["sdk", "stage", "--worker", "from-another-job"][..],
        &["sdk", "publish", "--verify-only", "--unregistered"][..],
    ] {
        let result = Command::new(&tool).args(args).output()?;
        let reason = String::from_utf8(result.stderr)?;
        assert!(!result.status.success() && !reason.is_empty(), "{args:?}");
        assert!(
            !reason.contains("Launch verifier")
                && !reason.contains("unchanged checkout")
                && !reason.contains("python3")
                && !reason.contains("panicked"),
            "{args:?}: {reason}"
        );
    }
    for action in ["stage", "verify", "publish"] {
        let help = Command::new(&tool)
            .args(["sdk", action, "--help"])
            .output()?;
        assert!(
            help.status.success(),
            "{}",
            String::from_utf8_lossy(&help.stderr)
        );
        assert!(String::from_utf8(help.stdout)?.contains("--packages"));
    }
    Ok(())
}

#[test]
fn retired_architecture_commands_are_rejected() -> Result<(), Box<dyn Error>> {
    let tool = env::var_os("CARGO_BIN_EXE_ng-gateway-xtask")
        .ok_or("missing Cargo-selected xtask binary")?;
    for name in [
        "check-protocol-boundaries",
        "check-public-paths",
        "check-test-layout",
    ] {
        let outcome = Command::new(&tool).arg(name).output()?;
        assert_eq!(outcome.status.code(), Some(2), "{name}");
        let error = String::from_utf8(outcome.stderr)?;
        assert!(
            error.contains(&format!("unrecognized subcommand '{name}'")),
            "{error}"
        );
    }

    for command in [
        ["architecture", "check"],
        ["architecture", "audit-functions"],
        ["config", "check"],
        ["contracts", "check"],
        ["schema", "verify"],
        ["system", "verify"],
        ["performance", "run"],
    ] {
        let rejected = Command::new(&tool).args(command).output()?;
        assert_eq!(rejected.status.code(), Some(2), "{command:?}");
    }
    for suite in ["system", "performance"] {
        let rejected = Command::new(&tool)
            .args(["verify", suite, "--phase", "P01"])
            .output()?;
        assert_eq!(rejected.status.code(), Some(2));
    }
    for command in [
        ["verify", "architecture"],
        ["verify", "contracts"],
        ["verify", "config"],
        ["verify", "schema"],
        ["verify", "abi"],
        ["verify", "system"],
        ["verify", "performance"],
    ] {
        let outcome = Command::new(&tool).args(command).arg("--help").output()?;
        assert!(outcome.status.success(), "{command:?}");
        let help = String::from_utf8(outcome.stdout)?;
        assert!(help.contains("Usage:"), "{command:?}");
    }
    Ok(())
}

/// R091. Startup and role discovery work without a source tree or a historical observer.
#[test]
fn system_role_selection_never_loads_a_historical_observer() -> Result<(), Box<dyn Error>> {
    let process = env::var_os("CARGO_BIN_EXE_ng-gateway-xtask").ok_or("Unknown verifier")?;
    let dir = tempfile::tempdir()?;
    for name in ["foundation", "lifecycle", "collection", "delivery", "all"] {
        let output = Command::new(&process)
            .env_clear()
            .current_dir(dir.path())
            .args(["verify", "system", "--suite", name, "--help"])
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8(output.stdout)?.contains("--suite"));
    }
    assert!(dir.path().read_dir()?.next().is_none());
    dir.close()?;
    Ok(())
}

/// A free-form JSON request is never a qualification or staging boundary.
#[test]
fn dynamic_evaluation_and_script_validation_are_retired() -> Result<(), Box<dyn Error>> {
    let tool = env::var_os("CARGO_BIN_EXE_ng-gateway-xtask").ok_or("Missing verifier")?;
    for (root, action) in [
        ("verify", "evaluate"),
        ("verify", "cases"),
        ("verify", "discover"),
        ("verify", "rendered-config"),
        ("sdk", "validate"),
    ] {
        let result = Command::new(&tool).args([root, action]).output()?;
        assert_eq!(result.status.code(), Some(2), "{root} {action}");
        assert!(String::from_utf8(result.stderr)?
            .contains(&format!("unrecognized subcommand '{action}'")));
    }
    let injected = Command::new(&tool)
        .args(["verify", "abi", "--events", "substitution.json"])
        .output()?;
    assert_eq!(injected.status.code(), Some(2));
    assert!(String::from_utf8(injected.stderr)?.contains("unexpected argument '--events'"));
    Ok(())
}
