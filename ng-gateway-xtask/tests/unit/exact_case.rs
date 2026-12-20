//! Real libtest output and adverse Cargo target selections.
use super::{invoke, passed, RunContext, Target, TerminalState};
use crate::verify::{cargo, execution::CommandSpec};
use anyhow::{Context, Result as AnyhowResult};
use serde_json::json;
use std::{collections::BTreeSet, env, fs, time::Duration};

/// R006. Preserve every old parameter combination, including a failure followed by a stray 'ok'.
#[test]
fn native_output_may_precede_one_complete_libtest_result() {
    let name = "both_native_callbacks_retire_with_their_original_logging_run";
    let headers =
        format!("\nrunning 1 test\ntest {name} ... INFO native callback worker retired\n");
    let summary = "\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;\n";
    for (status, expected) in [
        ("ok", true),
        ("FAILED", false),
        ("FAILED\nok", false),
        ("ok\nok", false),
    ] {
        let buffer = format!("{headers}{status}\n{summary}");
        assert_eq!(passed(&buffer, name), expected, "{status}");
        assert!(!passed(&buffer, "another_named_case"));
    }
    for fragment in [
        "invalid",
        "-1 filtered out",
        "0 filtered out; invalid",
        "0 filtered out; finished in NaNs",
    ] {
        assert!(
            !passed(
                &format!(
                    "{headers}ok\n{}",
                    summary.replace("0 filtered out;", fragment)
                ),
                name
            ),
            "{fragment}"
        );
    }
}

#[test]
fn a_timed_out_case_survives_a_failed_terminal_write() -> AnyhowResult<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let target: Target = serde_json::from_value(json!({
        "manifest":root.join("Cargo.toml"),"package":"case-owner","target":"case",
        "source":root.join("src/lib.rs"),"package_id":"local",
        "programs":{},"features":[],"declaration":{}
    }))?;
    let run = RunContext::install()?;
    let path = root.join("case");
    let terminal = path.with_extension("json");
    fs::write(&terminal, "original terminal")?;
    let failure = invoke(
        &run.bounded(Duration::from_millis(350))?,
        &target,
        None,
        &fs::canonicalize("/bin/sh")?,
        &["-c", "echo started; exec sleep 15"],
        &path,
    )
    .expect_err("The observed deadline must abort case execution");
    assert_eq!(
        TerminalState::failure(&failure),
        (TerminalState::EnvironmentStop, None)
    );
    let reason = format!("{failure:#}");
    assert!(
        reason.contains("Cannot publish libtest terminal") && reason.contains("started"),
        "{reason}"
    );
    assert_eq!(fs::read_to_string(terminal)?, "original terminal");
    Ok(())
}

/// R013. Only the supplied Cargo program reaches the child, even if its basename was used before.
#[test]
fn the_child_reads_the_selected_program_and_reports_its_real_coordinate() -> AnyhowResult<()> {
    const EXACT:&str="verify::cases::exact_case::the_child_reads_the_selected_program_and_reports_its_real_coordinate";
    const VARIABLE: &str = "CARGO_BIN_EXE_ng-gateway-bin";
    if let Some(binary) = env::var_os(VARIABLE)
        .filter(|_| env::current_dir().is_ok_and(|p| p.join("fixture.owner").is_file()))
    {
        assert_eq!(fs::read_to_string(binary)?, "second");
        println!("native callback worker retired");
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::write(root.join("fixture.owner"), "owned")?;
    let program = root.join("ng-gateway-bin");
    fs::write(&program, "second")?;
    let target: Target = serde_json::from_value(
        json!({"manifest":root.join("Cargo.toml"),"package":"ng-gateway-bin",
        "target":"case","source":root.join("src/lib.rs"),"package_id":"local",
        "programs":{"ng-gateway-bin":program},"features":[],"declaration":{}}),
    )?;
    let run = RunContext::install()?;
    let (state, text) = invoke(
        &run,
        &target,
        None,
        &env::current_exe()?,
        &[EXACT, "--exact", "--test-threads=1", "--nocapture"],
        &root.join("exact"),
    )?;
    assert_eq!(state, TerminalState::Passed);
    assert!(
        text.contains("native callback worker retired") && passed(&text, EXACT),
        "{text}"
    );
    let (state, empty) = invoke(
        &run,
        &target,
        None,
        &env::current_exe()?,
        &["not_a_registered_test", "--exact"],
        &root.join("zero"),
    )?;
    assert_eq!(state, TerminalState::Passed);
    assert!(!passed(&empty, EXACT));
    Ok(())
}

#[test]
fn cargo_metadata_cannot_promote_a_harnessless_program_into_a_test() -> AnyhowResult<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    fs::write(
        root.join("Cargo.toml"),
        r#"[workspace]
[package]
name="fixture"
version="0.1.0"
edition="2021"
[[test]]
name="standalone"
path="standalone.rs"
harness=false
"#,
    )?;
    fs::write(root.join("standalone.rs"), "fn main() {}")?;
    let run = RunContext::install()?;
    let mut command = CommandSpec::cargo(&root, Duration::from_secs(45))?;
    command
        .command()
        .env("CARGO_TARGET_DIR", root.join("target"))
        .env_remove("CARGO_BUILD_BUILD_DIR")
        .env("RUSTUP_TOOLCHAIN", env!("CARGO_PKG_RUST_VERSION"))
        .args([
            "metadata",
            "--offline",
            "--format-version",
            "1",
            "--no-deps",
        ]);
    let output = command.run(&run, &root.join("cargo"), &[])?;
    output.require_success()?;
    let listing = output.log.context("No Cargo targets")?.path;
    let keys = BTreeSet::from([("fixture".to_owned(), "standalone".to_owned())]);
    let result = cargo::targets(&root, &listing, keys);
    assert!(
        result.is_err(),
        "Cargo test=true incorrectly accepted without a test harness"
    );
    Ok(())
}
