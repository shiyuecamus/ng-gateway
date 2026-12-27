//! Reconcile the full console against this editable tree and the original
//! release-profile artifact set, without publishing a collection or release claim.

use super::{
    logix, namespaces, read_json, receipts, workspace_root, Audience, Browser, BrowserReference,
    Native, Peer, References, RunContext, Runtime, Scratch, Selection,
};
use crate::verify::gateway::commissioning::images::Inputs;
use anyhow::{ensure, Context, Result as AnyhowResult};
use chrono::Utc;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    env, fs,
    path::{Path, PathBuf},
};

fn exercise(root: &Path, work: &Path, run: &RunContext) -> AnyhowResult<Value> {
    let modbus = PathBuf::from(
        env::var_os("NG_GATEWAY_MODBUS_REFERENCE_PEER").context("Missing independent reference")?,
    )
    .canonicalize()?;
    let inputs = Inputs::capture(
        root,
        modbus.parent().context("Missing reference folder")?,
        run,
    )?;
    let native = Native::current(root, &inputs.ui.to_string())?;
    let references = References::open(root, Audience::Browser)?;
    let mut proof = json!({"scope":"working_console_only","qualification":false,"inputs":inputs,
        "references":references.report()?,"cohort":native.files,"build_id":native.build_id,
        "native_manifest":native.proof});
    let client = Browser::open(root, work, run)?;
    let peer = Peer::build(root, work, run)?;
    let stack = work.join("clients");
    fs::create_dir(&stack)?;
    let runtime = Runtime::prepare(root, &stack, run, Audience::Browser)?;
    let nsd = work.join("namespaces");
    namespaces::prepare(root, &nsd, run)?;
    let tls = BrowserReference::prepare(root, &work.join("tls"), run)?;
    let project = work.join("logix");
    fs::create_dir(&project)?;
    let logix = logix::prepare(root, &project, run)?;
    let started = Utc::now();
    let results = client.live(run, work, &peer, &runtime, Selection::Full, |command| {
        native.verify()?;
        command
            .env("NG_TEST_NATIVE_ARTIFACT_DIR", &native.directory)
            .env("NG_UI_ARTIFACT_STORE", &inputs.store)
            .env("NG_UI_ARTIFACT_TREE", inputs.ui.to_string())
            .env(
                "NG__GENERAL__ENGINEERING__VALIDATOR_PATH",
                &inputs.validator,
            )
            .env("NG_GATEWAY_MODBUS_REFERENCE_PEER", &modbus);
        references.bind_browser(command)?;
        peer.bind(command)?;
        logix.bind(command)?;
        tls.bind(command)?;
        command.env("NG_IEC61850_NSD_COMPONENT_DIR", &nsd);
        Ok(())
    })?;
    proof["started"] = json!(started.to_rfc3339());
    proof["workbook_peer_sha256"] = json!(peer.sha256);
    proof["logix"] = logix.receipt()?;
    proof["iec_tls"] = tls.confirm(&work.join("final-tls"), run)?;
    namespaces::verify(&nsd)?;
    proof["namespaces"] = json!(namespaces::expected());
    let files = results["journeys"]
        .as_object()
        .context("No journeys")?
        .values()
        .map(|row| row["file"].as_str().context("Missing file coordinate"))
        .collect::<AnyhowResult<BTreeSet<_>>>()?;
    proof["files"] = json!(files);
    let Value::Object(fields) = results else {
        anyhow::bail!("Invalid Playwright receipt")
    };
    let output = proof.as_object_mut().context("Invalid browser output")?;
    for (field, value) in fields {
        ensure!(
            output.insert(field, value).is_none(),
            "Duplicate browser evidence field"
        );
    }
    native.verify()?;
    peer.verified()?;
    references.verify()?;

    inputs.recheck(run)?;
    Ok(proof)
}

pub(in crate::verify) fn run() -> AnyhowResult<()> {
    let root = workspace_root()?.canonicalize()?;
    let run = RunContext::install()?;
    let scratch = Scratch::new(&root.join("target"))?;
    let output = root.join("target/commissioning-console");
    fs::create_dir_all(&output)?;
    let path = output.join("current-results.json");
    receipts::check_destination(&path)?;
    let work = scratch.capture("commissioning-console")?;
    let result = exercise(&root, &work, &run);
    let report = match (result, scratch.close()) {
        (Ok(value), Ok(())) => value,
        (Err(error), Err(cleanup)) => {
            return Err(error).context(format!("Browser cleanup failed: {cleanup:#}"))
        }
        (Err(error), _) | (_, Err(error)) => return Err(error),
    };
    run.check_active()?;
    receipts::terminal(&path, &report)?;
    ensure!(
        read_json::<Value>(&path)? == report,
        "Changed console result"
    );
    run.check_active()
}
