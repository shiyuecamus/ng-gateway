//! Reconcile terminal CI results from one immutable checkout and one workflow attempt.
use super::{
    abi::digest,
    checkout,
    evidence::{read_json, valid_hash},
    gateway::coverage,
    performance, qualification, system, terminal,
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
        json!({"head":head,"gitlink":link,"checkout":checkout::current(root)?,"tree":rev(root,"HEAD^{tree}")?,"ui_tree":rev(&ui,"HEAD^{tree}")?,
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
                && data["toolchain"] == identity["rustc"]
                && data["ui_checkout"]["source_sha256"]
                    == identity["checkout"]["ui"]["source_sha256"],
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
                && valid_hash(&data["report_sha256"])
                && valid_hash(&data["ui_tree"])
                && data["cargo_lock_sha256"] == identity["cargo_lock"]
                && data["toolchain"] == identity["rustc"]
                && data["checkout"] == identity["checkout"],
            "Incomplete Playwright suite"
        );
        system::journeys_receipt(root, data)?;
        system::cohort(&data["cohort"])?;
        return Ok(());
    }
    if job == "components" {
        for domain in ["collection", "delivery"] {
            let record = &data[domain];
            completed(record)?;
            ensure!(
                record["suite"] == "components"
                    && record["toolchain"] == identity["rustc"]
                    && record["domain"] == domain
                    && record["cargo_lock_sha256"] == identity["cargo_lock"]
                    && record["checkout"] == identity["checkout"]
                    && valid_hash(&record["cargo_events_sha256"]),
                "Missing {domain} benchmark coordinates"
            );
            performance::inspect(record, domain)?;
        }
        return Ok(());
    }
    completed(data)?;
    ensure!(
        data["cargo_lock_sha256"] == identity["cargo_lock"]
            && data["checkout"] == identity["checkout"]
            && data["toolchain"] == identity["rustc"],
        "Unbound {job} checkout"
    );
    if let Some(name) = job.strip_prefix("system-") {
        ensure!(
            data["state"] == "PASSED"
                && terminal::outcome(data)? == "PASSED"
                && data["suite"] == name
                && valid_hash(&data["cargo_events_sha256"]),
            "Failed or interrupted system job: {name}"
        );
        system::registered(name, data)?;
        system::external(name, &data["external"])?;
    } else {
        let name = job
            .strip_prefix("gateway-")
            .context("Unknown gateway comparison")?;
        ensure!(
            data["domain"] == name
                && data["suite"] == "gateway"
                && data["profile"] == "release"
                && coverage::verify(root, name, &data["host_measurements"], true)?
                    == data["workloads"],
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
    let (data, result) = match report {
        Ok(data) if status.success() => {
            let verdict = inspect(&root, &before, job, &data);
            (data, verdict)
        }
        Ok(data) if data["coverage"] == "incomplete" => {
            let problem = anyhow::anyhow!(
                "Job {job} exited {status}: {} {}",
                data["diagnostic"],
                data["remaining"]
            );
            (data, Err(problem))
        }
        Ok(_) => (
            Value::Null,
            Err(anyhow::anyhow!(
                "Job {job} exited {status} without a matching failure record"
            )),
        ),
        Err(error) => (
            Value::Null,
            Err(anyhow::anyhow!(
                "Job {job} exited {status}, failed to read its terminal report: {error:#}"
            )),
        ),
    };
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
    ensure!(
        report("browser")?["ui_tree"] == report("engineering")?["release"]["ui_tree"],
        "Browser and Release used different UI artifact trees"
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
    use super::{fingerprint, inspect, inventory, invocation, JOBS};
    use crate::{
        verify::gateway::{
            pairs::compare,
            windows::{binding, files},
        },
        workspace_root,
    };
    use anyhow::Result as AnyhowResult;
    use serde_json::{json, Value};
    use std::path::Path;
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

    fn sample(metric: &str, size: usize, role: &str, start: u64) -> AnyhowResult<Value> {
        let raw = |value: u64| format!("{value:064x}");
        let resource = |at: u64| json!({"monotonic_ns":at.to_string(),"thermal_state":"nominal","rss_bytes":64,"threads":2,"open_file_descriptors":7});
        let resources = json!({"start":resource(start),"end":resource(start+20_000_000_000)});
        if metric == "ingress" {
            return Ok(
                json!({"state":"OBSERVED","process":resources,"ingress":{"accepted":200,"duration_ns":20_000_000_000u64,"p99_ns":100}}),
            );
        }
        let mut row = json!({"state":"PASSED","exit_code":0,"accepted_points":200,"window_ns":20_000_000_000u64,"resources":resources});
        if metric == "slow" || metric == "fanout" {
            row["destinations"] = json!([{"accepted":200},{"accepted":90}]);
            return Ok(row);
        }
        let source = raw(if role == "baseline" { 21 } else { 22 });
        let mut products = json!({"host":raw(1),"image":raw(2)});
        if metric == "websocket" {
            let clients=(0..size).map(|n|json!({"client":n,"generation":n+1,"accepted":100,"distinct_values":100,"disconnects":0,
                "encoded_body_bytes":500,"encoded_body_capacity":900,"ack_ns":{"p50_ns":1,"p95_ns":2,"p99_ns":2,"p100_ns":3},
                "final_sequence":135,"received_batches":135,"acked_batches":135,"measured_received":100,"measured_acks":100,
                "subscribed":true,"unsubscribed":true,"transport_retired":true,"close_code":1000})).collect::<Vec<_>>();
            row["clients"] = json!(clients);
            row["accepted_points"] = json!(if size == 0 { 200 } else { size * 100 });
            row["published_points"] = json!(200);
            row["ingress"] = json!({"accepted":200,"failed":0,"duration_ns":20_000_000_000u64});
        } else {
            products["kafka"] = json!(raw(3));
            row["compilation_source"] = json!(if role == "candidate" {
                "activation"
            } else {
                "encoder"
            });
            row["delivery_coverage"] =
                json!({"routes":{"a":{"final_points":size},"b":{"final_points":size}}});
        }
        row["source_sha256"] = json!(source);
        row["observations_sha256"] = json!({});
        for (index, file) in files(metric, role)?.iter().enumerate() {
            row["observations_sha256"][file] = json!(raw(start + index as u64));
        }
        row["window_proof"] = json!({"coordinate":size,"workload":metric,"role":role,"source_sha256":source,
            "products":products,"start_ns":start-1,"end_ns":start+20_000_000_001,"elapsed_seconds":20.000000002,
            "terminal_sha256":raw(start+100),"schedule_sha256":raw(102),"exit_code":0});
        row["window_sha256"] = json!(binding(&row["window_proof"], &row)?);
        Ok(row)
    }

    fn delivery(root: &Path) -> AnyhowResult<Value> {
        let policy = json!({"minimum_pairs":5,"throughput_retained_percent_minimum":95,"historical_zero_rules_ingress_p99_ratio_percent_maximum":105,"zero_rules_ingress_p99_optimization_target_percent":110});
        let mut data = json!({});
        let mut clock = 1_000_000_000u64;
        for (workload, field, values) in [
            ("zero_rules", "points", &[1000, 10000, 100000][..]),
            ("mapped_json", "points", &[1, 100, 1000][..]),
            ("websocket", "subscribers", &[0, 1, 32, 128][..]),
            ("delivery", "destinations", &[1, 4, 16, 2][..]),
        ] {
            let mut rows = Vec::new();
            for &size in values {
                let metric = match workload {
                    "zero_rules" => "ingress",
                    "delivery" if size == 2 => "slow",
                    "delivery" => "fanout",
                    other => other,
                };
                let mut pairs = Vec::new();
                for i in 1..=5 {
                    let order = if i % 2 == 1 {
                        ["baseline", "candidate"]
                    } else {
                        ["candidate", "baseline"]
                    };
                    let mut results = json!({});
                    for role in order {
                        results[role] = sample(metric, size, role, clock)?;
                        clock += 30_000_000_000;
                    }
                    let mut pair = json!({"pair":i,"order":order});
                    pair[if metric == "ingress" {
                        "measured"
                    } else {
                        "results"
                    }] = results;
                    pairs.push(pair);
                }
                let kind = match metric {
                    "slow" | "ingress" => metric,
                    _ => "accepted",
                };
                let mut row = compare(root, json!({"metric":kind,"pairs":pairs,"policy":policy}))?;
                row[field] = json!(size);
                if field == "destinations" {
                    row["scope"] = json!(if size == 2 { "slow_sink" } else { "fan_out" });
                    row["slow_ack_delay_ms"] = json!(if size == 2 { 500 } else { 0 });
                }
                rows.push(row);
            }
            let mut group = json!({"complete":true,"suite":"foundation","source_sha256":format!("{:064x}",22),"baseline_source_sha256":format!("{:064x}",21)});
            group["products"] = json!({});
            for role in ["baseline", "candidate"] {
                group["products"][role] =
                    rows[0]["pairs"][0]["results"][role]["window_proof"]["products"].clone();
            }
            group[if workload == "delivery" {
                "observations"
            } else {
                "scales"
            }] = json!(rows);
            data[workload] = group;
        }
        Ok(
            json!({"coverage":"complete","remaining":[],"profile":"release","domain":"delivery","suite":"gateway",
            "cargo_lock_sha256":"lock","toolchain":"rustc","checkout":{"host":{"head":"head"},"ui":{"head":"ui"}},
            "workloads":["fan_out","mapped_json","slow_sink","websocket","zero_rules"],"host_measurements":data}),
        )
    }

    #[test]
    fn identical_metrics_require_independent_windows_and_retired_readers() -> AnyhowResult<()> {
        let root = workspace_root()?;
        let identity = json!({"attempt":"1","head":"head","gitlink":"ui","cargo_lock":"lock","rustc":"rustc","checkout":{"host":{"head":"head"},"ui":{"head":"ui"}}});
        let source = delivery(&root)?;
        inspect(&root, &identity, "gateway-delivery", &source)?;
        let mut rows = Vec::new();
        for name in JOBS {
            rows.push(json!({"job":name,"command":invocation(name)?,"arguments":if name=="sdk"{vec!["--local-archive","stage.tar"]}else{vec![]},
                "elapsed_ms":1,"exit_code":0,"error":null,"identity":identity,"verifier_sha256":"b".repeat(64),"report":null,"report_sha256":fingerprint(&Value::Null)?}));
        }
        for problem in [
            "all copies",
            "one side",
            "swap roles",
            "missing",
            "empty clients",
            "duplicate client",
            "wrong generation",
            "ACK",
            "close",
            "inflation",
            "reorder",
            "cross scale",
            "reuse traces",
            "wrong zero",
        ] {
            let mut changed = source.clone();
            let samples = &mut changed["host_measurements"];
            let mapping = &mut samples["mapped_json"]["scales"];
            let mut pairs = mapping[0]["pairs"].take();
            match problem {
                "all copies" => {
                    for i in 1..5 {
                        pairs[i]["results"] = pairs[0]["results"].clone();
                    }
                }
                "one side" => {
                    pairs[1]["results"]["candidate"] = pairs[0]["results"]["candidate"].clone()
                }
                "swap roles" => {
                    pairs[0]["results"]["candidate"] = pairs[0]["results"]["baseline"].clone()
                }
                "missing" => {
                    pairs[1]["results"]["baseline"].take();
                }
                "reorder" => pairs[1]["order"] = pairs[0]["order"].clone(),
                "cross scale" => pairs[2]["results"] = mapping[1]["pairs"][2]["results"].clone(),
                "reuse traces" => {
                    let traces = pairs[0]["results"]["candidate"]["observations_sha256"].clone();
                    let candidate = &mut pairs[2]["results"]["candidate"];
                    candidate["observations_sha256"] = traces;
                    candidate["window_sha256"] =
                        json!(binding(&candidate["window_proof"], candidate)?);
                }
                _ => {}
            }
            mapping[0]["pairs"] = pairs;
            let websocket = &mut samples["websocket"]["scales"];
            let first = &mut websocket[1]["pairs"][0]["results"]["candidate"];
            match problem {
                "ACK" => first["clients"][0]["measured_acks"] = json!(99),
                "close" => first["clients"][0]["unsubscribed"] = json!(false),
                "wrong generation" => first["clients"][0]["generation"] = json!(2),
                "inflation" => first["accepted_points"] = json!(101),
                "wrong zero" => {
                    websocket[0]["pairs"][1]["results"]["baseline"]["accepted_points"] = json!(1)
                }
                "duplicate client" => {
                    websocket[2]["pairs"][1]["results"]["baseline"]["clients"][1]["client"] =
                        json!(0)
                }
                "empty clients" => {
                    for i in 0..5 {
                        for side in ["baseline", "candidate"] {
                            websocket[1]["pairs"][i]["results"][side]["clients"] = json!([]);
                        }
                    }
                }
                _ => {}
            }
            let job = rows
                .iter_mut()
                .find(|r| r["job"] == "gateway-delivery")
                .expect("delivery job");
            job["report_sha256"] = json!(fingerprint(&changed)?);
            job["report"] = changed;
            inventory(&rows, &identity)?;
            let report = &rows
                .iter()
                .find(|r| r["job"] == "gateway-delivery")
                .expect("delivery job")["report"];
            let error = inspect(&root, &identity, "gateway-delivery", report).expect_err(problem);
            let text = format!("{error:#}");
            assert!(
                text.contains("pair ")
                    && (text.contains("mapped_json points=")
                        || text.contains("websocket subscribers=")),
                "{problem}: {text}"
            );
        }
        Ok(())
    }
}
