//! Exercise the current CLI binary's accepted and retired command names.

use std::{env, error::Error, process::Command};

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
        ["contracts", "check"],
        ["config", "check"],
        ["schema", "verify"],
        ["system", "verify"],
        ["performance", "run"],
    ] {
        let outcome = Command::new(&tool).args(command).arg("--help").output()?;
        assert!(outcome.status.success(), "{command:?}");
        let help = String::from_utf8(outcome.stdout)?;
        assert!(help.contains("Usage:"), "{command:?}");
    }
    Ok(())
}
