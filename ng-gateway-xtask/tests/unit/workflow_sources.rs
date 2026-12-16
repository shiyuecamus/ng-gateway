//! The workflow declaration itself supplies the inputs. Empty, renamed and cross-run
//! artifacts must fail even when every claimed result and inner report looks successful.
use super::{check_platforms, Outputs, GROUPS};
use crate::{verify::ci::Job, workspace_root};
use anyhow::{Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::fs;

/// Follow the declared step, matrix label and original file to the actual output.
fn producer(block: &str, workflow: &str, role: &str, expression: &str) -> AnyhowResult<()> {
    let step = expression
        .strip_prefix("${{ steps.")
        .and_then(|s| s.split_once(".outputs."))
        .context("Missing producer step")?
        .0;
    let owner = format!("        id: {step}");
    let mut body = block
        .lines()
        .take_while(|line| !line.starts_with("  ") || line.starts_with("    "))
        .skip_while(|line| *line != owner)
        .skip(1)
        .take_while(|line| !line.starts_with("      - "));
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
    for entry in &mut body {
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
    let text = fs::read_to_string(workspace_root()?.join(".github/workflows/check-build.yml"))?;
    let (_, source) = text
        .split_once("\n  full-qualification:\n")
        .context("No signoff job")?;
    let mut declared = source.lines().filter_map(|s| s.strip_prefix("    needs: "));
    let names: Vec<String> =
        serde_json::from_str(declared.next().context("No direct prerequisites")?)?;
    assert!(declared.next().is_none());
    let mut expected = GROUPS.to_vec();
    expected.sort_unstable();
    let mut ordered = names.clone();
    ordered.sort_unstable();
    assert_eq!(ordered, expected);
    assert!(source.contains(&format!(
        "keys == {} and all(.[]; .result == \"success\")",
        serde_json::to_string(&expected)?
    )));
    let mut needs = json!({});
    let mut ordinal = 0;
    for key in names {
        let (_, block) = text
            .split_once(&format!("\n  {key}:\n"))
            .with_context(|| format!("Missing job {key}"))?;
        let mut outputs = json!({});
        for line in block
            .lines()
            .take_while(|line| !line.starts_with("  ") || line.starts_with("    "))
        {
            let Some((name, variable)) =
                line.strip_prefix("      ").and_then(|l| l.split_once(": "))
            else {
                continue;
            };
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
