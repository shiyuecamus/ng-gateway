//! Check the same consumer and Cargo context in ordinary and test compilation.
use super::{one, rows, Analyzer, Expected};
use crate::{
    sdk::consumers::Consumer,
    verify::{abi::digest, execution::RunContext},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{path::Path, time::Duration};

const SOURCE: &str = "src/lib.rs";

fn checked_paths(report: &Value, root: &Path, test: bool) -> AnyhowResult<u64> {
    let file = one(report, "files")?;
    let item = one(file, "results")?;
    let krate = one(item, "crates")?;
    let module = one(krate, "modules")?;
    let expected = json!(root.join(SOURCE));
    ensure!(
        file["file"] == SOURCE
            && report["test_cfg"] == test
            && report["all_targets"] == test
            && report["features"] == json!([])
            && report["no_default_features"] == false
            && report["target"].is_null()
            && item["kind"] == "crate_rust_use_sites"
            && krate["crate_root"] == expected
            && rows(krate, "cfg_flags")?.contains(&json!("test")) == test
            && module["file"] == expected
            && module["segments"] == json!([]),
        "Wrong Cargo root or compilation mode for staged consumer {}",
        root.display()
    );
    ensure!(
        rows(module, "findings")?.is_empty(),
        "SDK use-site diagnostics at {}: {}",
        root.display(),
        module["findings"]
    );
    module["inspected_paths"]
        .as_u64()
        .filter(|&n| n > 0)
        .context("No inspected Rust paths in the staged SDK")
}

pub(super) fn inspect(
    analyzer: &Analyzer,
    run: &RunContext,
    source: &Consumer,
) -> AnyhowResult<Value> {
    let mut reports = json!({});
    for (mode, test) in [("default", false), ("test", true)] {
        let request = json!({"workspace":source.work,"all_targets":test,"test_cfg":test,
            "files":[{"file":SOURCE,"queries":[{"kind":"crate_rust_use_sites"}]}]});
        let spec = source.tool(&analyzer.executable, Duration::from_secs(180))?;
        let capture = source.work.join(mode);
        let result = analyzer.analyze(run, spec, &capture, &request, Expected::Complete)?;
        let count = checked_paths(&result, &source.work, test)?;
        reports[mode] = json!({"inspected_paths":count,"report_sha256":digest(&capture.with_extension("stdout"))?});
    }
    Ok(reports)
}

#[cfg(test)]
#[path = "../../../../tests/unit/staged_semantics.rs"]
mod tests;
