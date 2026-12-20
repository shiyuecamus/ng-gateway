//! Check the selected GitHub Actions job, not command text in unrelated YAML scalars.
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{de::IgnoredAny, Deserialize};
use serde_saphyr::{from_slice_with_options, options, MergeKeyPolicy};
use std::{collections::BTreeMap, path::Path};

const SEAL: &str = "scripts/seal-engineering.sh";

#[derive(Deserialize)]
struct Workflow {
    defaults: Option<Defaults>,
    jobs: Jobs,
}

#[derive(Deserialize)]
struct Jobs {
    engineering: Engineering,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Engineering {
    defaults: Option<Defaults>,
    #[serde(rename = "if")]
    condition: Option<IgnoredAny>,
    #[serde(default)]
    continue_on_error: bool,
    outputs: BTreeMap<String, String>,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Step {
    id: Option<String>,
    uses: Option<String>,
    run: Option<String>,
    #[serde(rename = "if")]
    condition: Option<IgnoredAny>,
    #[serde(default)]
    continue_on_error: bool,
    working_directory: Option<String>,
    shell: Option<String>,
}

#[derive(Deserialize)]
struct Defaults {
    run: RunDefaults,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct RunDefaults {
    shell: Option<String>,
    working_directory: Option<String>,
}

impl Step {
    fn mandatory(&self) -> bool {
        self.condition.is_none()
            && !self.continue_on_error
            && self.working_directory.is_none()
            && self.uses.is_none()
            && self.shell.as_deref().is_none_or(|shell| shell == "bash")
    }

    /// The workflow delegates the actual shell work to the tested producer.
    /// Only unambiguous command invocations are meaningful at this static boundary.
    fn invokes(&self, expected: &[&str]) -> bool {
        self.run.as_deref().is_some_and(|script| {
            let command = script.trim();
            !command.contains(['\r', '\n'])
                && command
                    .split_ascii_whitespace()
                    .eq(expected.iter().copied())
        })
    }
}

pub(super) fn verify(root: &Path, bytes: &[u8]) -> AnyhowResult<()> {
    let workflow: Workflow =
        from_slice_with_options(bytes, options! {merge_keys: MergeKeyPolicy::Error})
            .context("Parse engineering workflow")?;
    let job = workflow.jobs.engineering;
    let mut invocations = job.steps.iter().enumerate().filter(|(_, step)| {
        step.invokes(&[
            "target/qualification-tool/ng-gateway-xtask",
            "verify",
            "job",
            "engineering",
        ])
    });
    let (index, invocation) = invocations
        .next()
        .context("Missing engineering job invocation")?;
    let mut seals = job
        .steps
        .iter()
        .enumerate()
        .filter(|(_, step)| step.id.as_deref() == Some("verifier"));
    let (after, seal) = seals
        .next()
        .context("Missing engineering terminal producer")?;
    let producer = root.join(SEAL);
    ensure!(
        producer.canonicalize()? == producer
            && producer.is_file()
            && producer.metadata()?.len() > 0,
        "Missing or redirected engineering output script"
    );
    let binding = |key: &str, field: &str| {
        job.outputs
            .get(key)
            .and_then(|value| value.trim().strip_prefix("${{")?.strip_suffix("}}"))
            .is_some_and(|reference| reference.trim() == field)
    };
    ensure!(
        workflow
            .defaults
            .iter()
            .chain(job.defaults.iter())
            .all(|config| config.run.working_directory.is_none()
                && config
                    .run
                    .shell
                    .as_deref()
                    .is_none_or(|shell| shell == "bash"))
            && job.condition.is_none()
            && !job.continue_on_error
            && invocation.mandatory()
            && invocations.next().is_none()
            && after > index
            && seals.next().is_none()
            && seal.mandatory()
            && seal.invokes(&["bash", SEAL])
            && binding(
                "engineering-terminal",
                "steps.verifier.outputs.engineering-terminal"
            )
            && binding("verifier", "steps.verifier.outputs.sha256")
            && binding("verifier-manifest", "steps.verifier.outputs.manifest"),
        "Conditional, duplicate or unsealed engineering invocation"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::verify;
    use crate::workspace_root;
    use anyhow::Result as AnyhowResult;

    #[test]
    fn engineering_is_a_required_step_in_its_own_job() -> AnyhowResult<()> {
        let root = workspace_root()?;
        let document = r#"jobs:
  engineering:
    outputs:
      verifier: '${{ steps.verifier.outputs.sha256 }}'
      verifier-manifest: '${{ steps.verifier.outputs.manifest }}'
      engineering-terminal: '${{ steps.verifier.outputs.engineering-terminal }}'
    steps:
      - run: |
          target/qualification-tool/ng-gateway-xtask   verify job engineering
      - id: verifier
        run: bash scripts/seal-engineering.sh
"#;
        verify(&root, document.as_bytes())?;
        for changed in [
            document.replace("  engineering:", "  ignored:"),
            document.replace("  engineering:", "  engineering:\n    if: false"),
            document.replace("      - run: |", "      - if: false\n        run: |"),
            document.replace(
                "      - run: |",
                "      - continue-on-error: true\n        run: |",
            ),
            document.replace("target/qualification-tool", "# target/qualification-tool"),
            document.replace(
                "target/qualification-tool",
                "echo target/qualification-tool",
            ),
            document.replace("target/qualification-tool", "target/debug"),
            document.replace("verify job engineering", "verify job system-collection"),
            document.replace("steps.verifier", "steps.foreign"),
            document.replace("outputs.manifest", "outputs.sha256"),
            document.replace("outputs.engineering-terminal", "outputs.sha256"),
            document.replace(
                "    outputs:",
                "    defaults: {run: {working-directory: elsewhere}}\n    outputs:",
            ),
            document.replace("bash scripts/seal-engineering.sh", "echo no-output"),
            document.replace(
                "bash scripts/seal-engineering.sh",
                "echo bash scripts/seal-engineering.sh",
            ),
            document.replace("bash scripts/seal-engineering.sh", "bash scripts/other.sh"),
            document.replace("    steps:", "    steps: []\n    steps:"),
        ] {
            assert!(verify(&root, changed.as_bytes()).is_err(), "{changed}");
        }
        Ok(())
    }
}
