//! Publish a performance result only after the private verifier and all its children have retired.
use crate::{
    verify::{
        checkout,
        evidence::read_json,
        execution::{storage::Scratch, Interrupted, RunContext},
        receipts,
        release::inputs::Inputs,
    },
    workspace_root,
};
use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
};

pub(in crate::verify) struct Invocation<'a> {
    pub(in crate::verify) root: &'a Path,
    pub(in crate::verify) run: &'a RunContext,
    pub(in crate::verify) scratch: &'a Scratch,
    pub(in crate::verify) inputs: &'a Inputs,
}

impl Invocation<'_> {
    pub(in crate::verify) fn identify(&self, record: &mut Value) -> AnyhowResult<()> {
        let source = &self.inputs.identity;
        record["checkout"] = checkout::current(self.root)?;
        ensure!(
            record["checkout"]["host"]["source_sha256"] == source["materialized_sha256"]
                && record["checkout"]["ui"]["source_sha256"]
                    == source["ui_checkout"]["source_sha256"],
            "Replaced measurement checkout"
        );
        record["git_head"] = source["workspace_head"].clone();
        record["toolchain"] = source["toolchain"].clone();
        record["cargo_lock_sha256"] = self.inputs.hashes["Cargo.lock"].clone();
        record["verifier_sha256"] = source["verifier_sha256"].clone();
        record["source_sha256"] = source["source_sha256"].clone();
        record["verification_inputs_sha256"] = source["verification_inputs_sha256"].clone();
        Ok(())
    }
}

pub(in crate::verify) fn output(root: &Path, domain: &str, mode: &str) -> AnyhowResult<PathBuf> {
    let mut current = root.join("target");
    ensure!(
        current.canonicalize()? == current && current.is_dir(),
        "Invalid performance cache root"
    );
    for part in [format!("{domain}-performance"), mode.to_owned()] {
        ensure!(
            part.bytes().all(|b| b.is_ascii_lowercase() || b == b'-') && !part.is_empty(),
            "Invalid performance result component"
        );
        current.push(part);
        if !current.try_exists()? {
            fs::create_dir(&current)?;
        }
        ensure!(
            current.is_dir() && current.canonicalize()? == current,
            "Redirected performance result"
        );
    }
    Ok(current.join("current-summary.json"))
}

pub(in crate::verify) fn capture<T>(
    execute: impl FnOnce(&Invocation<'_>) -> AnyhowResult<T>,
) -> AnyhowResult<T> {
    let root = workspace_root()?.canonicalize()?;
    let run = RunContext::install()?;
    let inputs = Inputs::capture(&root, &run)?;
    let scratch = Scratch::new(&root.join("target"))?;
    let result = execute(&Invocation {
        root: &root,
        run: &run,
        scratch: &scratch,
        inputs: &inputs,
    });
    match (result, scratch.close()) {
        (Ok(data), Ok(())) => {
            run.check_active()?;
            ensure!(
                Inputs::capture(&root, &run)? == inputs,
                "Source or runtime inputs changed during performance verification"
            );
            Ok(data)
        }
        (Err(primary), Err(close)) => {
            Err(primary).context(format!("Measurement cleanup: {close:#}"))
        }
        (Err(e), _) | (_, Err(e)) => Err(e),
    }
}

pub(in crate::verify) fn publish(path: &Path, record: &Value) -> AnyhowResult<()> {
    receipts::terminal(path, record)?;
    ensure!(
        read_json::<Value>(path)? == *record,
        "Changed published measurement result"
    );
    Ok(())
}

pub(in crate::verify) fn failure(
    path: &Path,
    domain: &str,
    mode: &str,
    error: &AnyhowError,
) -> AnyhowResult<()> {
    let signal = error.downcast_ref::<Interrupted>().map(|s| s.0);
    let reason = format!("{error:#}");
    let state = if signal.is_some() {
        "INTERRUPTED"
    } else if reason.contains("ENVIRONMENT_DECLARED_OPERATION_TIMEOUT") {
        "ENVIRONMENT_STOP"
    } else {
        "FAILED"
    };
    publish(
        path,
        &json!({"schema_version":2,"state":state,"domain":domain,"suite":mode,"coverage":"incomplete",
        "remaining":[domain],"external_signal":signal,"error":reason}),
    )
}
