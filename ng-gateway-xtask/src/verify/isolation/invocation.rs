//! Bind the two isolated executions to an externally selected source and run.
use super::experiment::{ATTEMPT, RUN};
use crate::verify::{
    checkout,
    execution::RunContext,
    release::inputs::{Inputs, Origin},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{env, path::Path};
use uuid::Uuid;

pub(super) struct Invocation {
    pub(super) run: String,
    pub(super) attempt: String,
    local: bool,
}

/// A local snapshot is portable across both builders. Each toolchain and
/// executable is supplied by its own observed process, not by the pairing host.
#[derive(PartialEq)]
pub(super) struct Snapshot {
    pub(super) checkout: Value,
    pub(super) preflight: Option<String>,
}

impl Invocation {
    pub(super) fn select(local: Option<Uuid>, pairing: bool) -> AnyhowResult<Self> {
        if let Some(id) = local {
            ensure!(
                !id.is_nil()
                    && [RUN, ATTEMPT, "GITHUB_RUN_ID"]
                        .iter()
                        .all(|key| env::var_os(key).is_none()),
                "A local isolation batch must be independent of release run variables"
            );
            return Ok(Self {
                run: format!("worktree-{id}"),
                attempt: "local".into(),
                local: true,
            });
        }
        let run = if pairing {
            env::var("GITHUB_RUN_ID").or_else(|_| env::var(RUN))?
        } else {
            env::var(RUN)?
        };
        let attempt = env::var(ATTEMPT)?;
        ensure!(
            !run.starts_with("worktree-") && attempt != "local",
            "A local batch cannot supply a registered isolation run"
        );
        Ok(Self {
            run,
            attempt,
            local: false,
        })
    }

    pub(super) fn snapshot(&self, root: &Path, run: &RunContext) -> AnyhowResult<Snapshot> {
        if !self.local {
            return Ok(Snapshot {
                checkout: checkout::current(root)?,
                preflight: None,
            });
        }
        let Inputs {
            origin,
            mut identity,
            ..
        } = Inputs::worktree(root, run)?;
        let Origin::Worktree { removed } = origin else {
            anyhow::bail!("Missing worktree selection")
        };
        let ui = &identity["ui_checkout"];
        ensure!(
            ui["head"].is_string() && ui["head"] == ui["gitlink"],
            "Different worktree UI revision"
        );
        let preflight = Some(Inputs::local_statement(&identity, &removed));
        let fields = identity
            .as_object_mut()
            .context("Missing local checkout identity")?;
        for name in ["toolchain", "verifier_sha256"] {
            ensure!(
                fields.remove(name).is_some_and(|v| v.is_string()),
                "Missing isolated process identity"
            );
        }
        Ok(Snapshot {
            checkout: json!({"worktree":identity,"deleted":removed,"qualification":false}),
            preflight,
        })
    }
}

/// Restore the complete raw preflight receipt only from the verified caller
/// snapshot and this lane's authenticated verifier and compiler.
pub(super) fn statement(
    checkout: &Value,
    toolchain: &str,
    verifier: &str,
) -> AnyhowResult<Option<String>> {
    let Some(source) = checkout.get("worktree") else {
        return Ok(None);
    };
    let mut identity = source.clone();
    let fields = identity.as_object_mut().context("Missing local source")?;
    ensure!(
        checkout["qualification"] == false
            && !fields.contains_key("toolchain")
            && !fields.contains_key("verifier_sha256"),
        "Unexpected worktree identity"
    );
    fields.insert("toolchain".into(), json!(toolchain));
    fields.insert("verifier_sha256".into(), json!(verifier));
    let removed: Vec<String> = serde_json::from_value(checkout["deleted"].clone())?;
    Ok(Some(Inputs::local_statement(&identity, &removed)))
}
