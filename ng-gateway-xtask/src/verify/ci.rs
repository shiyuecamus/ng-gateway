//! Reconcile terminal CI results from one immutable checkout and one workflow attempt.
use super::{
    abi::digest,
    evidence::{read_json, valid_hash},
    gateway::coverage,
    qualification, system,
};
use crate::{sdk::contract, workspace_root};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

const JOBS: [&str; 11] = [
    "engineering",
    "system-lifecycle",
    "system-collection",
    "browser",
    "system-delivery",
    "components",
    "gateway-foundation",
    "gateway-lifecycle",
    "gateway-collection",
    "gateway-delivery",
    "sdk",
];

fn output(root: &Path, command: &str, args: &[&str]) -> AnyhowResult<String> {
    let result = Command::new(command)
        .current_dir(root)
        .args(args)
        .output()?;
    ensure!(
        result.status.success(),
        "{} failed: {}",
        command,
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(String::from_utf8(result.stdout)?.trim().to_owned())
}

fn identity(root: &Path) -> AnyhowResult<Value> {
    let ui = root.join("ng-gateway-ui");
    let rev =
        |dir: &Path, reference: &str| output(dir, "git", &["rev-parse", "--verify", reference]);
    let head = rev(root, "HEAD")?;
    let link = rev(root, "HEAD:ng-gateway-ui")?;
    ensure!(rev(&ui, "HEAD")? == link, "Different UI gitlink");
    for dir in [root, ui.as_path()] {
        ensure!(
            output(
                dir,
                "git",
                &[
                    "status",
                    "--porcelain=v1",
                    "--untracked-files=all",
                    "--ignore-submodules=none"
                ]
            )?
            .is_empty(),
            "Qualification requires an unchanged checkout at {}",
            dir.display()
        );
    }
    let attempt = env::var("GITHUB_RUN_ATTEMPT").unwrap_or_else(|_| "local".to_string());
    let run = env::var("GITHUB_RUN_ID")
        .or_else(|_| env::var("NG_GATEWAY_QUALIFICATION_RUN"))
        .context("Missing qualification run identity")?;
    ensure!(
        !run.trim().is_empty() && !attempt.trim().is_empty(),
        "Missing qualification batch"
    );
    if let Ok(sha) = env::var("GITHUB_SHA") {
        ensure!(sha == head, "Wrong checkout for this job");
    }
    Ok(
        json!({"head":head,"gitlink":link,"tree":rev(root,"HEAD^{tree}")?,"ui_tree":rev(&ui,"HEAD^{tree}")?,
        "cargo_lock":digest(&root.join("Cargo.lock"))?,"semantic_lock":digest(&root.join("ng-gateway-xtask/semantic/Cargo.lock"))?,
        "ui_lock":digest(&ui.join("pnpm-lock.yaml"))?,"workflow":digest(&root.join(".github/workflows/check-build.yml"))?,
        "rustc":output(root,"rustc",&["-vV"])?,"cargo":output(root,"cargo",&["-V"])?,"run":run,"attempt":attempt}),
    )
}

fn invocation(job: &str) -> AnyhowResult<Vec<&str>> {
    ensure!(JOBS.contains(&job), "Unknown qualification job {job}");
    Ok(match job {
        "engineering" => vec!["verify", "engineering"],
        "browser" => vec!["verify", "browser"],
        "sdk" => vec!["sdk", "verify"],
        "components" => vec!["verify", "performance", "--suite", "components"],
        _ if job.starts_with("system-") => vec!["verify", "system", "--suite", &job[7..]],
        _ => vec![
            "verify",
            "performance",
            "--suite",
            "gateway",
            "--comparison",
            &job[8..],
        ],
    })
}

fn completed(value: &Value) -> AnyhowResult<()> {
    ensure!(
        value["coverage"] == "complete" && value["remaining"] == json!([]),
        "Missing or incomplete coverage: {}",
        value["remaining"]
    );
    Ok(())
}

fn inspect(root: &Path, identity: &Value, job: &str, data: &Value) -> AnyhowResult<()> {
    if job == "engineering" {
        let mut current = json!({});
        for key in [
            "source_sha256",
            "toolchain",
            "ui_checkout",
            "source_bindings_sha256",
            "verification_inputs_sha256",
        ] {
            current[key] = data[key].clone();
        }
        ensure!(
            data["ui_checkout"]["head"] == identity["gitlink"]
                && data["toolchain"] == identity["rustc"],
            "Engineering checkout mismatch"
        );
        qualification::structure(data, &current, "engineering")?;
        return qualification::finish(root, data, "engineering");
    }
    if job == "sdk" {
        ensure!(
            data["commit"] == identity["head"] && data["ui_commit"] == identity["gitlink"],
            "SDK release checkout mismatch"
        );
        return contract::staged(root, data);
    }
    if job == "browser" {
        ensure!(
            data["scope"] == "gateway_browser"
                && data["exit_code"] == 0
                && data["executed"] == 90
                && valid_hash(&data["report_sha256"])
                && data["cargo_lock_sha256"] == identity["cargo_lock"]
                && data["checkout"]["host"]["head"] == identity["head"]
                && data["checkout"]["ui"]["head"] == identity["gitlink"]
                && data["files"]
                    .as_array()
                    .is_some_and(|items| items.len() == 37)
                && ["flaky", "skipped", "unexpected"]
                    .iter()
                    .all(|&k| data["stats"][k] == 0),
            "Incomplete Playwright suite"
        );
        system::cohort(&data["cohort"])?;
        return Ok(());
    }
    if job == "components" {
        for (domain, count) in [("collection", 14), ("delivery", 23)] {
            let record = &data[domain];
            completed(record)?;
            ensure!(
                record["suite"] == "components"
                    && record["profile"] == "release"
                    && record["domain"] == domain
                    && record["cargo_lock_sha256"] == identity["cargo_lock"]
                    && record["checkout"]["host"]["head"] == identity["head"]
                    && record["checkout"]["ui"]["head"] == identity["gitlink"]
                    && record["runs_per_coordinate"] == 5
                    && valid_hash(&record["cargo_events_sha256"])
                    && record["measurements"]
                        .as_array()
                        .map(Vec::len)
                        .or_else(|| record["measurements"].as_object().map(|o| o.len()))
                        == Some(count),
                "Missing {domain} benchmark coordinates"
            );
        }
        return Ok(());
    }
    completed(data)?;
    ensure!(
        data["cargo_lock_sha256"] == identity["cargo_lock"]
            && data["checkout"]["host"]["head"] == identity["head"]
            && data["checkout"]["ui"]["head"] == identity["gitlink"],
        "Unbound {job} checkout"
    );
    if let Some(name) = job.strip_prefix("system-") {
        let expected = match name {
            "collection" => 57,
            "delivery" => 52,
            "lifecycle" => 68,
            _ => anyhow::bail!("Unknown system scope"),
        };
        let cases = data["component_cases"]
            .as_object()
            .context("Missing actual system case identities")?;
        ensure!(
            data["state"] == "PASSED"
                && data["exit_code"] == 0
                && data["suite"] == name
                && data["passed"] == expected
                && cases.len() == expected
                && cases
                    .values()
                    .all(|r| r["state"] == "PASSED" && valid_hash(&r["artifact_sha256"]))
                && valid_hash(&data["cargo_events_sha256"]),
            "System cases incomplete: {name}"
        );
        system::external(name, &data["external"])?;
    } else {
        let name = job
            .strip_prefix("gateway-")
            .context("Unknown gateway comparison")?;
        ensure!(
            data["domain"] == name
                && data["suite"] == "gateway"
                && data["profile"] == "release"
                && coverage::verify(root, name, &data["host_measurements"])? == data["workloads"],
            "Incomplete gateway workload coverage {name}"
        );
    }
    Ok(())
}

fn artifact(root: &Path, job: &str, args: &[String]) -> AnyhowResult<Value> {
    let perf = |name: &str, mode: &str| {
        root.join(format!(
            "target/{name}-performance/{mode}/current-summary.json"
        ))
    };
    let path = match job {
        "browser" => {
            root.join("ng-gateway-xtask/verification/results/browser/current-results.json")
        }
        "engineering" => root.join("target/engineering/current-results.json"),
        "components" => {
            return Ok(
                json!({"collection":read_json::<Value>(&perf("collection","components"))?,"delivery":read_json::<Value>(&perf("delivery","components"))?}),
            )
        }
        "sdk" => {
            let output = args
                .windows(2)
                .find(|w| w[0] == "--output")
                .context("Missing SDK output")?;
            let directory = Path::new(&output[1]);
            let proposal: Value = read_json(&directory.join("staged-consumption.json"))?;
            ensure!(
                proposal["journey_evidence"]["sha256"]
                    == digest(&directory.join("journey-results.json"))?,
                "SDK journey replaced"
            );
            return Ok(proposal);
        }
        _ if job.starts_with("gateway-") => perf(&job[8..], "gateway"),
        _ => root.join(format!(
            "ng-gateway-xtask/verification/results/{}-system/current-results.json",
            &job[7..]
        )),
    };
    read_json(&path)
}

fn fingerprint(value: &Value) -> AnyhowResult<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(value)?)))
}

fn accepted_args(job: &str, args: &[String]) -> bool {
    match job {
        "sdk" => {
            args.windows(2)
                .any(|args| args[0] == "--local-archive" && !args[1].is_empty())
                && !args
                    .iter()
                    .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
        }
        "system-lifecycle" => {
            args.is_empty()
                || matches!(args,[flag,name] if flag=="--systemd-machine"&& !name.starts_with('-')&&!name.is_empty())
        }
        _ => args.is_empty(),
    }
}

pub(super) fn run(job: &str, args: &[String]) -> AnyhowResult<()> {
    let root = workspace_root()?;
    let command = invocation(job)?;
    ensure!(
        accepted_args(job, args),
        "Unexpected qualification arguments for {job}"
    );
    let directory = root.join("target/qualification");
    fs::create_dir_all(&directory)?;
    let path = directory.join(format!("{job}.json"));
    ensure!(
        !path.try_exists()?,
        "A terminal already exists for {job} in this output directory"
    );
    let before = identity(&root)?;
    let start = Instant::now();
    let exe = env::current_exe()?;
    let tool = digest(&exe)?;
    let status = Command::new(&exe)
        .current_dir(&root)
        .args(&command)
        .args(args)
        .status()?;
    let elapsed = start.elapsed().as_millis();
    let after = identity(&root)?;
    ensure!(
        before == after && digest(&exe)? == tool,
        "Qualification inputs changed in {job}"
    );
    let report = artifact(&root, job, args);
    let result = report
        .as_ref()
        .map_err(|error| anyhow::anyhow!("{error:#}"))
        .and_then(|r| inspect(&root, &before, job, r));
    let data = report.unwrap_or(Value::Null);
    let row = json!({"job":job,"command":command,"arguments":args,"exit_code":status.code(),"elapsed_ms":elapsed,
        "verifier_sha256":tool,"identity":before,"report":data,"report_sha256":fingerprint(&data)?,
        "error":result.as_ref().err().map(|e|format!("{e:#}"))});
    let encoded = serde_json::to_vec(&row)?;
    ensure!(
        encoded.len() <= 20 * 1024 * 1024,
        "Oversized qualification summary"
    );
    fs::write(&path, encoded)?;
    ensure!(status.success(), "Job {job} exited {status}");
    result
}

fn inventory(rows: &[Value], current: &Value) -> AnyhowResult<()> {
    let mut pending = BTreeSet::from(JOBS);
    for row in rows {
        let name = row["job"].as_str().context("Missing qualification job")?;
        ensure!(pending.remove(name), "Unknown or repeated job {name}");
        let args: Vec<String> = serde_json::from_value(row["arguments"].clone())?;
        ensure!(accepted_args(name, &args), "Unbound job inputs: {name}");
        ensure!(
            row["identity"] == *current
                && row["command"] == json!(invocation(name)?)
                && row["exit_code"] == 0
                && row.get("error") == Some(&Value::Null)
                && row["elapsed_ms"].as_u64().is_some_and(|n| n > 0)
                && valid_hash(&row["verifier_sha256"])
                && row["report_sha256"] == fingerprint(&row["report"])?,
            "Incomplete, substituted or mismatched job {name}"
        );
    }
    ensure!(pending.is_empty(), "Missing qualification jobs {pending:?}");
    Ok(())
}

pub(super) fn signoff(directory: PathBuf) -> AnyhowResult<()> {
    let root = workspace_root()?;
    let current = identity(&root)?;
    let mut rows = Vec::new();
    for entry in fs::read_dir(&directory)? {
        let path = entry?.path();
        ensure!(
            path.is_file() && !path.is_symlink() && path.metadata()?.len() <= 20 * 1024 * 1024,
            "Invalid qualification file"
        );
        let row: Value = read_json(&path)?;
        ensure!(
            row["job"].as_str() == path.file_stem().and_then(|n| n.to_str()),
            "Mislabeled qualification result"
        );
        rows.push(row);
    }
    inventory(&rows, &current)?;
    let report = |name: &str| {
        rows.iter()
            .find(|r| r["job"] == name)
            .map(|r| &r["report"])
            .context("Missing job")
    };
    ensure!(
        report("browser")?["cohort"] == report("system-collection")?["external"]["cohort"],
        "Browser and collection used different native products"
    );
    for row in &rows {
        inspect(
            &root,
            &current,
            row["job"].as_str().context("No job")?,
            &row["report"],
        )?;
    }
    ensure!(
        current == identity(&root)?,
        "Checkout changed during signoff"
    );
    println!(
        "{} jobs verified on {} and UI {}",
        rows.len(),
        current["head"],
        current["gitlink"]
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{fingerprint, inventory, invocation, JOBS};
    use anyhow::Result as AnyhowResult;
    use serde_json::{json, Value};
    #[test]
    fn incomplete_attempt_or_other_version_cannot_qualify() -> AnyhowResult<()> {
        let identity = json!({"attempt":"1","head":"candidate"});
        let report = json!({"fact":123});
        let hash = fingerprint(&report)?;
        let mut rows = Vec::new();
        for job in JOBS {
            rows.push(json!({"job":job,"exit_code":0,"error":null,"elapsed_ms":10,"identity":identity,
                "command":invocation(job)?,"arguments":if job=="sdk"{vec!["--local-archive","stage.tar"]}else{vec![]},"report":report,"report_sha256":hash,"verifier_sha256":"c".repeat(64)}));
        }
        inventory(&rows, &identity)?;
        assert!(inventory(&rows[1..], &identity).is_err());
        for (name, value) in [
            ("exit_code", json!(1)),
            ("exit_code", Value::Null),
            ("identity", json!({"attempt":"2"})),
            ("report", json!({})),
            ("job", rows[1]["job"].clone()),
        ] {
            let mut invalid = rows.clone();
            invalid[0][name] = value;
            assert!(inventory(&invalid, &identity).is_err());
        }
        Ok(())
    }
}
