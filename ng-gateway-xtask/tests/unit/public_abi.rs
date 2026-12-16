//! Exercise the independent v3 review with deliberately re-sealed input files.
use super::{contract::Contract, digest, inspect, Layout, Receipt, Target};
use crate::{
    verify::execution::{CommandSpec, RunContext},
    workspace_root,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use sha2::{Digest, Sha256};
use std::{fs, path::Path, time::Duration};
use tempfile::tempdir;

/// Simulate a claimant able to update both source hashes and the declaration
/// digest. Only the separately reviewed LP64 data supplies the expected ABI.
fn submitted(root: &Path, header: &str, rust: &str, target: &str) -> AnyhowResult<()> {
    let sdk = root.join("ng-gateway-sdk");
    fs::create_dir_all(sdk.join("abi"))?;
    fs::create_dir_all(sdk.join("src/ffi"))?;
    let c = sdk.join("abi/ng_gateway_plugin_v3.h");
    let rs = sdk.join("src/ffi/abi.rs");
    fs::write(&c, header)?;
    fs::write(&rs, rust)?;
    let layout = Layout::parse(rust)?;
    let evidence = Receipt {
        target: target.to_owned(),
        reference_sha256: digest(
            &workspace_root()?
                .join("ng-gateway-xtask/verification/architecture/native-abi-v3-lp64.json"),
        )?,
        structures: layout.fields.len(),
        field_offsets: layout.fields.values().map(Vec::len).sum(),
        callback_fields: layout.callbacks.len(),
        status_codes: layout.codes.len(),
        entry_signature: "NgPluginEntryV3".into(),
        declarations_sha256: layout.declarations_sha256()?,
        layout_sha256: "b232f7c7f65cec0ca91d16097a862dfc4d3aba0c6ec1eb1a9fa80a79e2652c19".into(),
        header_sha256: digest(&c)?,
        rust_abi_sha256: digest(&rs)?,
        cargo_events_sha256: "e".repeat(64),
        libraries_sha256: vec!["f".repeat(64)],
    };
    inspect(
        root,
        &serde_json::to_value(&evidence)?,
        &evidence.cargo_events_sha256,
        &[&evidence.libraries_sha256[0]],
        Target::host()?,
    )
}

#[test]
fn source_identity_and_approved_layout_are_independent() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let sdk = root.join("ng-gateway-sdk");
    let header = fs::read_to_string(sdk.join("abi/ng_gateway_plugin_v3.h"))?;
    let rust = fs::read_to_string(sdk.join("src/ffi/abi.rs"))?;
    let private = tempdir()?;
    let directory = private.path();
    let target = Target::host()?.triple();
    let before =
        digest(&root.join("ng-gateway-xtask/verification/architecture/native-abi-v3-lp64.json"))?;
    submitted(directory, &header, &rust, target)?;
    let comment = format!("/* Metadata change */\n{header}");
    assert_ne!(Sha256::digest(&header), Sha256::digest(&comment));
    submitted(directory, &comment, &rust, target)?;
    let signed = header.replacen("uint64_t len;", "int64_t len;", 1);
    let c_callback = header.replace("(*diagnostic)(void*,", "(*diagnostic)(const void*,");
    let rust_callback = rust.replace(
        "diagnostic: Option<unsafe extern \"C\" fn(*mut c_void,",
        "diagnostic: Option<unsafe extern \"C\" fn(*const c_void,",
    );
    let swapped_header = header.replacen(
        "uint16_t minor;\n  uint16_t patch;",
        "uint16_t patch;\n  uint16_t minor;",
        1,
    );
    let swapped_rust = rust.replacen(
        "pub minor: u16,\n    pub patch: u16,",
        "pub patch: u16,\n    pub minor: u16,",
        1,
    );
    let wrong_c_status = header.replace("#define NG_STATUS_OK 0", "#define NG_STATUS_OK 251");
    let wrong_rust_status = rust.replace("NG_STATUS_OK: u32 = 0", "NG_STATUS_OK: u32 = 251");
    assert_ne!(rust_callback, rust);
    assert_ne!(c_callback, header);
    assert_ne!(swapped_rust, rust);
    assert_ne!(swapped_header, header);
    assert_ne!(wrong_rust_status, rust);
    for (c, rs, reason) in [
        (
            &signed,
            &rust,
            "NgByteSlice.len: expected uint64_t, found int64_t",
        ),
        (
            &c_callback,
            &rust,
            "NgControlBindingReceiver.diagnostic argument 1",
        ),
        (
            &c_callback,
            &rust_callback,
            "NgControlBindingReceiver.diagnostic argument 1",
        ),
        (&swapped_header, &swapped_rust, "NgSdkContract field 1"),
        (&wrong_c_status, &rust, "NG_STATUS_OK"),
        (&wrong_c_status, &wrong_rust_status, "NG_STATUS_OK"),
    ] {
        let error = submitted(directory, c, rs, target).expect_err("ABI substitution accepted");
        let detail = format!("{error:#}");
        ensure!(
            detail.contains(reason) && detail.contains(target),
            "Wrong rejection for {reason}: {detail}"
        );
    }
    assert!(submitted(directory, &header, &rust, "unknown-platform")
        .is_err_and(|e| e.to_string().contains("target differs")));
    assert_eq!(
        before,
        digest(&root.join("ng-gateway-xtask/verification/architecture/native-abi-v3-lp64.json"))?
    );
    Ok(())
}

#[test]
fn c11_type_assertions_fail_even_before_the_measurement_runs() -> AnyhowResult<()> {
    let root = workspace_root()?;
    let sdk = root.join("ng-gateway-sdk");
    let header = fs::read_to_string(sdk.join("abi/ng_gateway_plugin_v3.h"))?;
    let layout = Layout::parse(&fs::read_to_string(sdk.join("src/ffi/abi.rs"))?)?;
    let scratch = tempdir()?;
    let work = scratch.path().canonicalize()?;
    let contract = Contract::approved(Target::host()?)?;
    layout.write_programs(&work, &contract)?;
    let run = RunContext::install()?;
    for (name, change, expected) in [
        (
            "signed",
            header.replacen("uint64_t len;", "int64_t len;", 1),
            "NgByteSlice.len",
        ),
        (
            "callback",
            header.replace("(*diagnostic)(void*,", "(*diagnostic)(const void*,"),
            "NgControlBindingReceiver.diagnostic",
        ),
    ] {
        fs::write(work.join("ng_gateway_plugin_v3.h"), change)?;
        let mut command = CommandSpec::tool("cc", &work, Duration::from_secs(30))?;
        command.inherit(&["HOME", "SDKROOT"]);
        command
            .command()
            .args(["-std=c11", "-Werror", "-fsyntax-only", "layout.c"]);
        let status = command.run(&run, &work.join(name), &[])?;
        let diagnostic = status.stderr.context("Missing C compiler diagnostics")?;
        ensure!(
            status.facts.exit_code == Some(1)
                && fs::read_to_string(diagnostic.path)?.contains(expected),
            "Missing compiler refusal for {expected}"
        );
    }
    Ok(())
}
