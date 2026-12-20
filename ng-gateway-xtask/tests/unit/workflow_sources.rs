//! The workflow declaration itself supplies the inputs. Empty, renamed and cross-run
//! artifacts must fail even when every claimed result and inner report looks successful.
use super::{check_platforms, Outputs, GROUPS};
use crate::{
    verify::{
        abi::digest,
        ci::Job,
        execution::{CommandSpec, RunContext},
        terminal::TerminalState,
    },
    workspace_root,
};
use anyhow::{Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use serde_saphyr::{from_slice_with_options, options, MergeKeyPolicy};
use std::{collections::BTreeMap, fs, time::Duration};

#[derive(Deserialize)]
struct Workflow {
    jobs: BTreeMap<String, Declaration>,
}

#[derive(Deserialize)]
struct Declaration {
    #[serde(default)]
    outputs: BTreeMap<String, String>,
    #[serde(default)]
    needs: Value,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
struct Step {
    id: Option<String>,
    run: Option<String>,
}

/// Run the workflow's independent hash producer on original bytes outside the repository.
#[test]
fn engineering_exports_bind_each_original_before_any_output_is_appended() -> AnyhowResult<()> {
    let script = workspace_root()?.join("scripts/seal-engineering.sh");
    let owner = tempfile::tempdir()?;
    let root = owner.path().canonicalize()?;
    let tools = root.join("target/qualification-tool");
    let records = root.join("target/qualification");
    fs::create_dir_all(&tools)?;
    fs::create_dir_all(&records)?;
    let tool = tools.join("ng-gateway-xtask");
    let manifest = tools.join("manifest.json");
    let terminal = records.join("engineering.json");
    let outputs = root.join("outputs");
    fs::write(&tool, b"verifier")?;
    fs::write(&manifest, b"{\"source\":1}\n")?;
    fs::write(&terminal, b"{\"job\":\"engineering\"}\n")?;
    let expected = digest(&tool)?;
    let run = RunContext::install()?;
    let seal = |name: &str| -> AnyhowResult<_> {
        let mut command = CommandSpec::tool("bash", &root, Duration::from_secs(15))?;
        command
            .command()
            .arg(&script)
            .env("GITHUB_RUN_ID", "67")
            .env("GITHUB_RUN_ATTEMPT", "3")
            .env("NG_GATEWAY_QUALIFICATION_TOOL_SHA256", &expected)
            .env("GITHUB_OUTPUT", &outputs);
        command.run(&run, &root.join(name), &[])
    };
    seal("positive")?.require_success()?;
    let lines = fs::read_to_string(&outputs)?;
    let expected_lines = format!(
        "engineering-terminal=67/3/engineering/{}\nsha256={expected}\nmanifest={}\n",
        digest(&terminal)?,
        digest(&manifest)?
    );
    assert_eq!(lines, expected_lines);
    for (name, path) in [
        ("terminal", &terminal),
        ("manifest", &manifest),
        ("verifier", &tool),
    ] {
        let original = fs::read(path)?;
        if path == &tool {
            fs::write(path, b"foreign")?;
        } else {
            fs::remove_file(path)?;
        }
        assert_eq!(seal(name)?.state, TerminalState::Failed);
        assert_eq!(fs::read_to_string(&outputs)?, lines);
        fs::write(path, original)?;
    }
    owner.close()?;
    Ok(())
}

/// Follow the declared step, matrix label and original file to the actual output.
fn producer(block: &Declaration, workflow: &str, role: &str, expression: &str) -> AnyhowResult<()> {
    let step = expression
        .strip_prefix("${{ steps.")
        .and_then(|s| s.split_once(".outputs."))
        .context("Missing producer step")?
        .0;
    let mut producers = block
        .steps
        .iter()
        .filter(|entry| entry.id.as_deref() == Some(step));
    let script = producers
        .next()
        .and_then(|entry| entry.run.as_deref())
        .context("Missing terminal producer")?;
    assert!(producers.next().is_none(), "Duplicate producer {step}");
    if workflow == "engineering" {
        assert_eq!(step, "verifier");
        assert_eq!(role, "engineering");
        assert!(script
            .split_ascii_whitespace()
            .eq(["bash", "scripts/seal-engineering.sh"]));
        return Ok(());
    }
    let body = script.lines();
    let label = match workflow {
        "gateway" => "gateway-$SUITE",
        "system-qualification" if role != "browser" => "system-$SUITE",
        "package-matrix" => "$TARGET",
        _ => role,
    };
    let file = match workflow {
        "package-matrix" => "$output/result.json".to_owned(),
        "isolation" => "$RUNNER_TEMP/receipt.json".to_owned(),
        _ => format!("target/qualification/{label}.json"),
    };
    let mut prior = "";
    let mut checked = false;
    let mut found = 0;
    let line = format!(
        r#"echo "{label}-terminal=$GITHUB_RUN_ID/$GITHUB_RUN_ATTEMPT/{label}/$digest" >> "$GITHUB_OUTPUT""#
    );
    for entry in body {
        let entry = entry.trim();
        checked |= entry == "set -euo pipefail";
        if entry == line {
            let computation = prior.replace('"', "");
            let program = if workflow == "isolation" {
                "sha256sum"
            } else {
                "shasum -a 256"
            };
            assert!(checked, "{workflow} must propagate missing files");
            assert_eq!(
                computation,
                format!("digest=$({program} {file} | cut -c1-64)"),
                "{role} must read its own original before publication"
            );
            found += 1;
        }
        prior = entry;
    }
    assert_eq!(
        found, 1,
        "Unresolved or duplicate output for {workflow} {role}"
    );
    Ok(())
}

#[test]
fn every_required_upstream_and_original_terminal_has_a_distinct_owner() -> AnyhowResult<()> {
    let text = fs::read(workspace_root()?.join(".github/workflows/check-build.yml"))?;
    let workflow: Workflow =
        from_slice_with_options(&text, options! {merge_keys:MergeKeyPolicy::Error})?;
    let source = workflow
        .jobs
        .get("full-qualification")
        .context("No signoff job")?;
    let names = Vec::<String>::deserialize(&source.needs)?;
    let mut expected = GROUPS.to_vec();
    expected.sort_unstable();
    let mut ordered = names.clone();
    ordered.sort_unstable();
    assert_eq!(ordered, expected);
    let approval = format!(
        "keys == {} and all(.[]; .result == \"success\")",
        serde_json::to_string(&expected)?
    );
    assert!(source
        .steps
        .iter()
        .filter_map(|s| s.run.as_ref())
        .any(|script| script.contains(&approval)));
    let mut needs = json!({});
    let mut ordinal = 0;
    for key in names {
        let block = workflow
            .jobs
            .get(&key)
            .with_context(|| format!("Missing job {key}"))?;
        let mut outputs = json!({});
        for (name, variable) in &block.outputs {
            if let Some(role) = name.strip_suffix("-terminal") {
                assert!(
                    variable.starts_with("${{ steps.")
                        && variable.ends_with(&format!(".outputs.{name} }}}}")),
                    "{name} {variable}"
                );
                producer(block, &key, role, variable)?;
                ordinal += 1;
                outputs[name] = json!(format!("67/3/{role}/{ordinal:064x}"));
            }
        }
        needs[&key] = json!({"result":"success","outputs":outputs});
    }
    let current = json!({"run":"67","attempt":"3","verifier_sha256":"a".repeat(64),"verifier_manifest_sha256":"b".repeat(64)});
    let engineering = &mut needs["engineering"]["outputs"];
    engineering["verifier"] = current["verifier_sha256"].clone();
    engineering["verifier-manifest"] = current["verifier_manifest_sha256"].clone();
    engineering["ui-tree"] = json!("c".repeat(64));
    engineering["ui-archive"] = json!("d".repeat(64));
    let approved = Outputs::review(&needs, &current)?;
    for owner in GROUPS {
        let mut extra = needs.clone();
        extra[owner]["outputs"]["unregistered-terminal"] =
            json!(format!("67/3/unknown/{:064x}", 97));
        assert!(
            Outputs::review(&extra, &current).is_err(),
            "Unregistered seal in {owner}"
        );
    }
    for (key, wrong) in [
        ("run", json!("067")),
        ("attempt", json!(3)),
        ("run", json!(null)),
        ("attempt", json!("0")),
        ("run", json!("18446744073709551616")),
    ] {
        let mut wrong_identity = current.clone();
        wrong_identity[key] = wrong;
        assert!(Outputs::review(&needs, &wrong_identity).is_err());
    }
    assert_eq!(approved.jobs.len(), 12);
    assert!(approved.jobs.contains_key(&Job::Sdk));
    assert_eq!(approved.packages.len(), 4);
    assert_eq!(ordinal, 17);
    let mut report = json!({"targets":{}});
    for (arch, sha) in &approved.packages {
        report["targets"][arch.triple()] = json!({"input_sha256":sha.digest});
    }
    check_platforms(&approved.packages, &report)?;
    for arch in approved.packages.keys() {
        let mut swapped = report.clone();
        swapped["targets"][arch.triple()]["input_sha256"] = json!("e".repeat(64));
        assert!(check_platforms(&approved.packages, &swapped).is_err());
    }
    for group in GROUPS {
        for status in ["cancelled", "skipped", "failure"] {
            let mut row = needs.clone();
            row[group]["result"] = json!(status);
            assert!(Outputs::review(&row, &current).is_err());
        }
        let mut row = needs.clone();
        row.as_object_mut().context("No groups")?.remove(group);
        assert!(Outputs::review(&row, &current).is_err());
        row["replacement"] = json!({"result":"success","outputs":{}});
        assert!(Outputs::review(&row, &current).is_err());
        for (key, digest) in needs[group]["outputs"]
            .as_object()
            .context("Missing output map")?
        {
            if !key.ends_with("-terminal") {
                continue;
            }
            let seal = digest.as_str().context("No seal")?;
            for wrong in [
                Value::Null,
                json!(""),
                json!(seal.replace("67/3/", "68/3/")),
                json!(seal.replace("67/3/", "67/2/")),
                json!(seal.replace("67/3/", "67/3/replacement/")),
            ] {
                let mut broken = needs.clone();
                broken[group]["outputs"][key] = wrong;
                assert!(Outputs::review(&broken, &current).is_err(), "{key}");
            }
        }
    }
    let mut exchanged = needs.clone();
    exchanged["gateway"]["outputs"]["gateway-delivery-terminal"] =
        needs["gateway"]["outputs"]["gateway-lifecycle-terminal"].clone();
    assert!(Outputs::review(&exchanged, &current).is_err());
    Ok(())
}
