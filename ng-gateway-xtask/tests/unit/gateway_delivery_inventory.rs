//! Independent compact inventory for the delivery CI and signoff counterexamples.
use super::{tests as ci_tests, Job};
use crate::{
    package::native::Target,
    verify::{
        evidence,
        gateway::{
            driver, mapping::round::verify_revisions, windows::binding,
            workbook::tests as workbook_tests,
        },
        schema_probe::SchemaProbe,
        Comparison,
    },
};
use anyhow::{Context, Result as AnyhowResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;

pub(super) const THERMAL: &str =
    r#"linux-throttle [["cpu0","0","0","0","0"],["cpu2","3","200","4","320"]]"#;

const BASE: &str = "945ae12fdf8b9ec5b86669a280e51521da9d4260b908098c9dd95a5b60e93e64";
const COMMIT: &str = "4a60f5659dea89761e947d323e8a271a7924fef1";
const BROKER: &str =
    "eclipse-mosquitto@sha256:49175e3b4f7609389193c86525f3f235b236b0843cae27960a62fad6649eeebf";
const COMPILER: &str = "rustc test compiler\nhost: x86_64-unknown-linux-gnu";

fn hash(n: u64) -> String {
    format!("{n:064x}")
}

fn process(term: bool) -> Value {
    json!({"exit_code":0,"termination_signal":null,"term_sent":term,"kill_sent":false,"external_signal":null,
        "environment_stop":null,"runner_error":null,"cleanup_error":null,"unretired_group_members_after_leader_exit":[]})
}

pub(super) fn identity() -> Value {
    let head = "1".repeat(40);
    let link = "2".repeat(40);
    json!({"attempt":"1","run":"8","verifier_source":"engineering","head":head,"gitlink":link,"cargo_lock":hash(8),"rustc":COMPILER,
        "verifier_sha256":hash(10),"checkout":{"host":{"head":head,"source_sha256":hash(6)},"ui":{"head":link,"source_sha256":hash(7)}},
        "engineering":{"workspace_head":head,"materialized_sha256":hash(6),"toolchain":COMPILER,"verifier_sha256":hash(10),
            "ui_checkout":{"clean":true,"gitlink":link,"head":link,"source_sha256":hash(7)},
            "source_sha256":hash(22),"source_bindings_sha256":hash(26),"verification_inputs_sha256":hash(9)}})
}

fn product(n: u64, plugin: Option<&str>, source: Option<&str>) -> Value {
    let mut value = json!({"role":if source.is_some(){"baseline"}else{"candidate"},"products":{"host":hash(n),"image":hash(n+1)},
        "metadata_sha256":hash(n+3),"events_sha256":hash(n+4),"terminal_sha256":hash(n+5)});
    if let Some(name) = plugin {
        value["products"][name] = json!(hash(n + 2));
    }
    if let Some(overlay) = source {
        value["source_sha256"] = json!(overlay);
    }
    value
}

#[test]
fn installed_revisions_require_canonical_decimal_text_and_the_next_sqlite_version(
) -> AnyhowResult<()> {
    let row =
        |r: Value| json!({"configurationState":"active","desiredRevision":r,"appliedRevision":r});
    let check = |a, b| verify_revisions(&json!([row(a), row(b)]));
    check(json!("9007199254740992"), json!("9007199254740993"))?;
    check(json!("9223372036854775806"), json!("9223372036854775807"))?;
    let mut object = row(json!("1"));
    object["configurationState"] = json!({"active":null});
    assert!(verify_revisions(&json!([object, row(json!("2"))])).is_err());
    let mut accepted = Vec::new();
    for (first, next) in [
        (json!(1), json!(2)),
        (json!("0"), json!("1")),
        (json!("+1"), json!("2")),
        (json!("01"), json!("02")),
        (json!("1"), json!("3")),
        (json!("9223372036854775807"), json!("9223372036854775808")),
    ] {
        if check(first.clone(), next).is_ok() {
            accepted.push(first);
        }
    }
    assert!(
        accepted.is_empty(),
        "Unbound revision transition {accepted:?}"
    );
    Ok(())
}

fn mapping(row: &mut Value, points: u64, stamp: u64, candidate: bool) -> AnyhowResult<()> {
    let key = format!("00000000000040008000{stamp:012x}");
    let image = format!("sha256:{}", hash(950));
    row["broker"] = json!({"version":"4.2.1","startup":"2026-11-01T00:00:00Z","topic":format!("foundation-mapped-{key}"),
       "identity":{"broker":"kafka","image":"apache/kafka@sha256:9916d60eca5d599550e2c320230808fda342124ba550bb4ac4ea8591803262a0",
       "image_id":image,"container":hash(960),"host_port":39092,"owner":key,"name":format!("ng-reference-{key}")}});
    row["broker_image"] = json!(image);
    row["offsets"] = json!([101, 102]);
    row["revisions"] = json!([{"configurationState":"active","desiredRevision":"1","appliedRevision":"1"},
        {"configurationState":"active","desiredRevision":"2","appliedRevision":"2"}]);
    row["observed_revisions_sha256"] = json!(hash(stamp + 119));
    let requests = points.div_ceil(125);
    row["physical_coverage"] =
        json!({"reads":200*requests,"complete_scans":200,"physical_observations":200});
    for (n, key) in ["a", "b"].into_iter().enumerate() {
        let last = (n as u64 + 1) * 100 * requests;
        let ms = 1000 + n as u64 * 35;
        row["input_fences"][key] = json!({"first_read":last-requests+1,"last_read":last,
            "first_request_ms":ms,"next_scan_ms":ms+10,"confirmed_timestamp_ms":ms+5,"acknowledged_operations":"100"});
        if candidate {
            row["delivery_coverage"]["broker_fragments"] = json!(203);
            row["delivery_coverage"]["routes"][key] = json!({"physical_publications":100,"complete_publications":100,"final_points":points,
                "published_points":100*points,"broker_physical_points":100*points,"broker_retained_points":0,
                "superseded_at_source":0,"superseded_in_ledger":0,"final_source_version":100,
                "final_source_timestamp_ms":ms+5,"final_readback_sha256":hash(stamp+200+n as u64),"replacement_sha256":hash(stamp+355+n as u64)});
        }
    }
    if !candidate {
        row.as_object_mut()
            .context("Missing generated mapping")?
            .remove("delivery_coverage");
        row["physical_records"] = json!({"a":100,"b":100});
        row["newer_retained_observations"] = json!(0);
    }
    Ok(())
}

fn mqtt(row: &mut Value, n: usize, stamp: u64) {
    let prefix = format!("foundation{stamp:016x}");
    let mut queues = Vec::new();
    let mut lanes = Vec::new();
    let mut destinations = Vec::new();
    for lane in 0..n {
        let accepted = if n == 2 && lane == 1 { 90 } else { 200 };
        destinations.push(json!({"lane":lane,"accepted":accepted}));
        lanes.push(json!({"client":format!("{prefix}-{lane}"),"records":accepted,"connections":1,"bytes":50000,
            "sha256":hash(stamp+50+lane as u64),"wire_sha256":hash(stamp+100+lane as u64)}));
        let usage = json!({"limit":"128","used":"64","peak":"96","available":"64"});
        queues.push(json!({"app":lane+1,"owner":format!("d2295a85-3194-4782-987a-{:012x}",lane+1),"revision":"1",
            "broker_completions":[1,accepted,accepted],"retained":[usage,usage,usage],
            "refusals":{"refusals":{"latestSlots":"0","ordinaryEvents":"0","ordinaryRetainedBytes":"0","lifecycleDevices":"0","replySlots":"0","replyRetainedBytes":"0"},
            "ordinaryAdmissionRefusals":{"mailboxFull":"0","mailboxWaitElapsed":"0","disconnectedBufferFull":"0"}}}));
    }
    row["mqtt"] = json!({"server":{"container":hash(stamp+21),"image_id":format!("sha256:{}",hash(45)),"image":BROKER,"port":1883},
        "observation":{"observer_sha256":hash(11),"consumer_sha256":hash(stamp+22),"broker_log_sha256":hash(stamp+23),
            "relay_terminal_sha256":hash(stamp+24),"client_terminal_sha256":hash(stamp+25),"client_prefix":prefix,"lanes":lanes,
            "subscriber":process(false),"relay":process(true)}});
    row["delivery_sha256"] = json!(hash(stamp + 26));
    row["ingress_sha256"] = json!(hash(stamp + 27));
    row["queues"] = json!(queues);
    row["destinations"] = json!(destinations);
}

pub(super) fn bind(root: &Path, report: &mut Value) -> AnyhowResult<()> {
    let policy: Value = evidence::read_json(
        &root.join("ng-gateway-xtask/verification/performance/workloads.json"),
    )?;
    let mut state = identity();
    for key in ["checkout", "verifier_sha256"] {
        report[key] = state[key].take();
    }
    report["toolchain"] = json!(COMPILER);
    report["git_head"] = state["head"].take();
    report["schema_version"] = json!(4);
    report["state"] = json!("PASSED");
    let output = format!("{THERMAL}\n");
    report["thermal"] = json!({"state":THERMAL,"sha256":hex::encode(Sha256::digest(&output)),"platform":"linux","arch":"x86_64",
        "command":["node","ng-gateway-xtask/verification/performance/admit-workbooks.mjs","--check-thermal"],
        "online_before":"0,2\n","online_after":"0,2\n","output":output,"process":process(false)});
    for (name, n) in [
        ("cargo_lock_sha256", 8),
        ("verification_inputs_sha256", 9),
        ("source_sha256", 22),
        ("observer_sha256", 11),
        ("modbus_peer_sha256", 13),
    ] {
        report[name] = json!(hash(n));
    }
    // Construct an independently framed one-file UI and one worker receipt per candidate.
    let page = Sha256::digest(b"ok");
    let mut tree = Sha256::new();
    tree.update(b"ng-gateway-public-ui-tree-v1\0");
    tree.update(10u64.to_le_bytes());
    tree.update(b"index.html");
    tree.update(2u64.to_le_bytes());
    tree.update(page);
    tree.update(1u64.to_le_bytes());
    report["ui_tree"] = json!(hex::encode(tree.finalize()));
    let header = json!({"schema":2,"tree_id":report["ui_tree"],"files":1,"bytes":2});
    let entry = json!({"path":"index.html","bytes":2,"sha256":hex::encode(page)});
    let probe = |id| SchemaProbe::example(&hash(id), Target::LinuxIntel);
    let probes = json!({"collector":probe(100), "mapping":probe(110), "mqtt":probe(120)});
    report["external_inputs"] = json!({"ui_manifest":format!("{header}\n{entry}\n"),"iec_schema_probes":probes,"modbus_peer_sha256":hash(13)});
    report["workbooks"] = workbook_tests::inventory(COMPILER, false)?;
    let build = json!({"candidate":{"collector":product(100,None,None),"mapping":product(110,Some("kafka"),None),"mqtt":product(120,Some("thingsboard"),None)},
        "baseline":{"zero":product(200,None,Some("e42848416ac95520b09db4c67a8bf3900eb5a9b7086ec5a0562fdb4ba877464d")),
        "zero-repaired":product(210,None,Some("265f3cbe1fb37f0abfd5fde90c1e51fa13106e1661894ca9a2d2c224053daf74")),
        "fanout":product(220,Some("thingsboard"),Some("c427f0014ddabaeb9983d61c092a73c891cad676992ff641f33452de92a78445")),
        "mapped-json":product(230,Some("kafka"),Some("610c511a5e9eb2bf07458e0be278a18c0ceef44d0b416b07ab08aed9619741de")),
        "websocket":product(240,None,Some("c7cfd745e0361ab62556babda574aa198d8efa41cd57fddef835bb8b080dab12"))},
        "baseline_source_sha256":BASE,"baseline_commit":COMMIT,"profile":"release","candidate_source_sha256":hash(22),
        "approval_sha256":"a01be93b8bc2a21c0b53674115f28c642d973e4ca2091afcd5739d469e302cc6"});
    let mut stamp = 1_000_000_000u64;
    for (group, graph, reference) in [
        ("zero_rules", "collector", "zero"),
        ("delivery", "mqtt", "fanout"),
        ("websocket", "collector", "websocket"),
        ("mapped_json", "mapping", "mapped-json"),
    ] {
        let data = &mut report["host_measurements"][group];
        data["scope"] = json!(group);
        data["suite"] = json!("delivery");
        data["baseline_commit"] = json!(COMMIT);
        data["profile"] = policy["host_profile"].clone();
        data["baseline_source_sha256"] = json!(BASE);
        data["baseline_overlay_sha256"] = build["baseline"][reference]["source_sha256"].clone();
        for (side, entry) in [
            ("candidate", &build["candidate"][graph]),
            ("baseline", &build["baseline"][reference]),
            ("baseline-repaired", &build["baseline"]["zero-repaired"]),
        ] {
            if group != "zero_rules" && side == "baseline-repaired" {
                continue;
            }
            data["products"][side] = entry["products"].clone();
            data["cargo_events_sha256"][side] = entry["events_sha256"].clone();
        }
        let zero = group == "zero_rules";
        let mapped = group == "mapped_json";
        for scale in data[if group == "delivery" {
            "observations"
        } else {
            "scales"
        }]
        .as_array_mut()
        .context("Missing test scale")?
        {
            let reference = if zero && scale["points"] == 100000 {
                "zero-repaired"
            } else {
                reference
            };
            let points = if zero || mapped {
                scale["points"].as_u64().context("Missing scale")?
            } else {
                1
            };
            if zero {
                let channels = points.div_ceil(10_000);
                scale["workbook_sha256"] = json!((1..=channels)
                    .map(|i| hex::encode(Sha256::digest(format!("dense-{points}-{i}.xlsx"))))
                    .collect::<Vec<_>>());
            }
            let n = scale["destinations"].as_u64().unwrap_or_default() as usize;
            for (index, pair) in scale["pairs"]
                .as_array_mut()
                .context("Missing test pairs")?
                .iter_mut()
                .enumerate()
            {
                for role in if index % 2 == 0 {
                    ["baseline", "candidate"]
                } else {
                    ["candidate", "baseline"]
                } {
                    let row = &mut pair[if zero { "measured" } else { "results" }][role];
                    let cohort = if role == "candidate" {
                        &build[role][graph]
                    } else {
                        &build[role][reference]
                    };
                    row["source_sha256"] = if role == "candidate" {
                        json!(hash(22))
                    } else if zero {
                        cohort["source_sha256"].clone()
                    } else {
                        json!(BASE)
                    };
                    row["products"] = cohort["products"].clone();
                    row["cargo_events_sha256"] = cohort["events_sha256"].clone();
                    row[if mapped { "process" } else { "actor" }] = process(false);
                    row["exit_code"] = json!(0);
                    let times = &mut row[if zero { "process" } else { "resources" }];
                    times["start"]["cpu_time_ns"] = json!(0);
                    times["end"]["cpu_time_ns"] = json!(1);
                    let timing = json!({"start_ns":stamp-1,"end_ns":stamp+20_000_000_001,"terminal_sha256":hash(stamp+1)});
                    if !mapped {
                        row["execution"] = timing.clone();
                        let count = if zero && reference == "zero-repaired" {
                            10
                        } else {
                            1
                        };
                        let units = points.min(10_000).div_ceil(1000);
                        let bank = points.min(1000);
                        let reads = 210 * bank.div_ceil(125);
                        let stations=(1..=units).map(|unit|json!({"unit":unit,"registers":bank,"reads":reads,"register_values":bank*210,"complete_scans":210})).collect::<Vec<_>>();
                        row["real_modbus_reads"]=Value::Array((1..=count).map(|i|{
                            let name=if zero{format!("dense-{points}-{i}.xlsx")}else{"named-single-1.xlsx".to_owned()};
                            json!({"channel":i,"channel_id":i+50,"workbook_sha256":hex::encode(Sha256::digest(name.as_bytes())),
                                "stations":stations,"reads":units*reads,"complete_scans":210,"trace_sha256":hash(stamp+200+i)})
                        }).collect());
                    }
                    if zero {
                        row["ingress_sha256"] = json!(hash(stamp + 19));
                        for (k, n) in [
                            ("coverage_checks", 200),
                            ("coverage_dispositions", 200),
                            ("allocation_requests", 5),
                            ("allocated_bytes", 100),
                            ("point_key_copy_bytes", 0),
                            ("failed", 0),
                        ] {
                            row["ingress"][k] = json!(n);
                        }
                    } else if group == "delivery" {
                        mqtt(row, n, stamp);
                    } else {
                        if mapped {
                            mapping(row, points, stamp, role == "candidate")?;
                        }
                        for key in ["terminal_sha256", "start_ns", "end_ns"] {
                            row["window_proof"][key] = timing[key].clone();
                        }
                        for key in ["products", "source_sha256"] {
                            row["window_proof"][key] = row[key].clone();
                        }
                        row["window_sha256"] = json!(binding(&row["window_proof"], row)?);
                    }
                    stamp += 30_000_000_000;
                }
            }
        }
    }
    report["assembly"] = build;
    Ok(())
}

#[test]
fn rewriting_a_receipt_and_its_outer_digest_does_not_hide_an_unowned_delivery() -> AnyhowResult<()>
{
    let root = crate::workspace_root()?;
    let original = ci_tests::delivery(&root)?;
    let current = identity();
    let check = |changed: &Value, pass: bool, case: &str| -> AnyhowResult<()> {
        let mut seal = json!({"job":"gateway-delivery","command":Job::GatewayDelivery.invocation(),
            "arguments":[],"identity":current,"verifier_sha256":current["verifier_sha256"],"elapsed_ms":1,"exit_code":0,
            "error":null,"report_sha256":super::fingerprint(changed)?,"report":changed});
        ci_tests::bind_process(&mut seal)?;
        for (path, result) in [
            (
                "readback",
                driver::inspect(&root, Comparison::Delivery, changed),
            ),
            (
                "CI",
                super::inspect(&root, &current, Job::GatewayDelivery, changed, &[]),
            ),
            ("signoff", super::received(&root, &current, &seal).map(drop)),
        ] {
            assert_eq!(result.is_ok(), pass, "{case} {path} {result:?}");
            if case.starts_with("Ingress allocations ") && !pass {
                let error = result.err().context("Expected allocation mismatch")?;
                assert!(
                    format!("{error:#}").contains("Invalid actual allocator counters"),
                    "{path} {case} {error:#}"
                );
            }
        }
        Ok(())
    };
    check(&original, true, "complete")?;
    // A source version may skip ahead. One partial batch can deliver p-1
    // physical points while the remaining point is retained or replaced.
    let mut partial = original.clone();
    let candidate = &mut partial["host_measurements"]["mapped_json"]["scales"][2]["pairs"][0]
        ["results"]["candidate"];
    let route = &mut candidate["delivery_coverage"]["routes"]["b"];
    route["final_source_version"] = json!(137);
    route["complete_publications"] = json!(99);
    route["broker_physical_points"] = json!(99_999);
    route["broker_retained_points"] = json!(1);
    candidate["window_sha256"] = json!(binding(&candidate["window_proof"], candidate)?);
    check(
        &partial,
        true,
        "legitimate version gap and partial delivery",
    )?;
    let mut weak = Vec::new();
    let positional = |row: &mut Value, names: &[&str]| {
        *row = Value::Array(names.iter().map(|name| row[*name].take()).collect());
    };
    for case in [
        "positional physical coverage",
        "positional delivery",
        "positional route",
        "positional cutoff",
        "read capacity",
        "wrong broker",
        "earlier switch",
        "repeated topic",
        "completed and superseded",
        "omitted confirmations",
        "inconsistent published total",
        "zero physical version",
        "undercounted complete publications",
        "regressed version",
    ] {
        let mut altered = original.clone();
        let sides =
            &mut altered["host_measurements"]["mapped_json"]["scales"][2]["pairs"][0]["results"];
        let topic = sides["baseline"]["broker"]["topic"].clone();
        let sample = &mut sides["candidate"];
        match case {
            "positional physical coverage" => positional(
                &mut sample["physical_coverage"],
                &["complete_scans", "reads", "physical_observations"],
            ),
            "positional delivery" => positional(
                &mut sample["delivery_coverage"],
                &["broker_fragments", "routes"],
            ),
            "positional route" => positional(
                &mut sample["delivery_coverage"]["routes"]["b"],
                &[
                    "published_points",
                    "broker_physical_points",
                    "broker_retained_points",
                    "superseded_at_source",
                    "superseded_in_ledger",
                    "physical_publications",
                    "complete_publications",
                    "final_points",
                    "final_source_version",
                    "final_source_timestamp_ms",
                    "final_readback_sha256",
                    "replacement_sha256",
                ],
            ),
            "positional cutoff" => positional(
                &mut sample["input_fences"]["b"],
                &[
                    "first_read",
                    "last_read",
                    "first_request_ms",
                    "next_scan_ms",
                    "confirmed_timestamp_ms",
                    "acknowledged_operations",
                ],
            ),
            "read capacity" => sample["physical_coverage"]["complete_scans"] = json!(201),
            "wrong broker" => sample["broker"]["identity"]["broker"] = json!("pulsar"),
            "earlier switch" => sample["input_fences"]["b"]["confirmed_timestamp_ms"] = json!(1036),
            "repeated topic" => sample["broker"]["topic"] = topic,
            "completed and superseded" => {
                sample["delivery_coverage"]["routes"]["a"]["superseded_in_ledger"] = json!(1)
            }
            "omitted confirmations" => {
                sample["delivery_coverage"]["routes"]["b"]
                    .as_object_mut()
                    .context("Missing route b")?
                    .remove("broker_retained_points");
            }
            "inconsistent published total" => {
                sample["delivery_coverage"]["routes"]["b"]["published_points"] = json!(1)
            }
            "undercounted complete publications" => {
                sample["delivery_coverage"]["routes"]["b"]["complete_publications"] = json!(1)
            }
            "regressed version" => {
                sample["delivery_coverage"]["routes"]["b"]["final_source_version"] = json!(1)
            }
            "zero physical version" => {
                sample["delivery_coverage"]["routes"]["b"]["final_source_version"] = json!(0)
            }
            _ => anyhow::bail!("Unknown mapping case"),
        }
        sample["window_sha256"] = json!(binding(&sample["window_proof"], sample)?);
        if driver::inspect(&root, Comparison::Delivery, &altered).is_ok() {
            weak.push(case);
        } else {
            check(&altered, false, case)?;
        }
    }
    assert!(weak.is_empty(), "Unbound mapping record {weak:?}");
    let head = "/host_measurements/zero_rules/scales/0/pairs/0/measured/candidate";
    for (requests, bytes, pass) in [
        (0, 0, true),
        (3, 3, true),
        (88888, 0, false),
        (0, 24, false),
        (12, 11, false),
    ] {
        let mut sample = original.clone();
        let ingress = &mut sample.pointer_mut(head).context("Missing zero-rule role")?["ingress"];
        ingress["allocation_requests"] = json!(requests);
        ingress["allocated_bytes"] = json!(bytes);
        check(
            &sample,
            pass,
            &format!("Ingress allocations {requests}/{bytes}"),
        )?;
    }
    for role in ["baseline", "candidate"] {
        for field in ["allocation_requests", "allocated_bytes"] {
            for value in [
                None,
                Some(Value::Null),
                Some(json!("1")),
                Some(json!(-1)),
                Some(serde_json::from_str("18446744073709551616")?),
            ] {
                let mut changed = original.clone();
                let ingress = changed["host_measurements"]["zero_rules"]["scales"][0]["pairs"][0]
                    ["measured"][role]["ingress"]
                    .as_object_mut()
                    .context("Missing ingress proof")?;
                let description = format!("Malformed {role} {field} {value:?}");
                if let Some(value) = value {
                    ingress.insert(field.to_owned(), value);
                } else {
                    ingress
                        .remove(field)
                        .context("No original allocator field")?;
                }
                check(&changed, false, &description)?;
            }
        }
    }
    for name in [
        "command too short",
        "sampler too short",
        "all stations one read",
        "empty paired thermal",
        "no thermal command",
        "invented thermal state",
        "null worker error",
        "null window error",
        "failure on success",
        "different ui",
        "different worker",
        "compile reused as run",
    ] {
        let mut changed = original.clone();
        let window = changed.pointer_mut(head).context("Missing zero window")?;
        match name {
            "command too short" => {
                window["execution"]["end_ns"] =
                    json!(window["execution"]["start_ns"].as_u64().context("Start")? + 1)
            }
            "sampler too short" => {
                window["process"]["end"]["monotonic_ns"] = json!((window["process"]["start"]
                    ["monotonic_ns"]
                    .as_str()
                    .context("Clock")?
                    .parse::<u64>()?
                    + 1)
                .to_string())
            }
            "all stations one read" => {
                for lane in changed["host_measurements"]["zero_rules"]["scales"][2]["pairs"][0]
                    ["measured"]["candidate"]["real_modbus_reads"]
                    .as_array_mut()
                    .context("No lanes")?
                {
                    lane["reads"] = json!(1);
                    lane["complete_scans"] = json!(1);
                }
            }
            "empty paired thermal" => {
                for side in ["baseline", "candidate"] {
                    for edge in ["start", "end"] {
                        changed["host_measurements"]["zero_rules"]["scales"][0]["pairs"][0]
                            ["measured"][side]["process"][edge]["thermal_state"] =
                            json!("linux-throttle []");
                    }
                }
            }
            "no thermal command" => changed["thermal"]["command"] = json!(["echo", "none"]),
            "invented thermal state" => changed["thermal"]["state"] = json!("not measured"),
            "null worker error" => changed["error"] = Value::Null,
            "null window error" => {
                changed["host_measurements"]["zero_rules"]["scales"][0]["error"] = Value::Null
            }
            "failure on success" => changed["error"] = json!("still failed"),
            "different ui" => changed["ui_tree"] = json!(hash(890)),
            "different worker" => {
                changed["external_inputs"]["iec_schema_probes"]["mqtt"]["host_sha256"] =
                    json!(hash(891))
            }
            "compile reused as run" => {
                window["execution"]["terminal_sha256"] =
                    original["assembly"]["candidate"]["collector"]["terminal_sha256"].clone()
            }
            _ => anyhow::bail!("Unknown test"),
        }
        check(&changed, false, name)?;
    }
    for invalid in [
        r#"linux-throttle [["cpu0","0","0","0","0"]]"#,
        r#"linux-throttle [["cpu0","0","0","0","0"],["cpu0","0","0","0","0"]]"#,
        r#"linux-throttle [["cpu0","0","0","0"],["cpu2","0","0","0","0"]]"#,
        r#"linux-throttle [["cpu0","0","0","0","0"],["cpu2","-1","0","0","0"]]"#,
    ] {
        let mut changed = original.clone();
        let raw = format!("{invalid}\n");
        changed["thermal"]["state"] = json!(invalid);
        changed["thermal"]["output"] = json!(raw);
        changed["thermal"]["sha256"] = json!(hex::encode(Sha256::digest(raw)));
        check(&changed, false, "invalid topology even after rehash")?;
    }
    let mut changed = original.clone();
    let lane = &mut changed["host_measurements"]["zero_rules"]["scales"][2]["pairs"][0]["measured"]
        ["candidate"]["real_modbus_reads"][3];
    lane["reads"] = json!(16_799);
    lane["stations"][5]["reads"] = json!(1679);
    check(
        &changed,
        false,
        "a single short station with a consistent channel sum",
    )?;
    let mut changed = original.clone();
    let probes = &mut changed["external_inputs"]["iec_schema_probes"];
    probes["mqtt"] = probes["mapping"].clone();
    check(
        &changed,
        false,
        "reused worker evidence from another candidate",
    )?;
    let mut changed = original.clone();
    let manifest = changed["external_inputs"]["ui_manifest"]
        .as_str()
        .context("No UI manifest")?
        .replace("index.html", "admin.html");
    changed["external_inputs"]["ui_manifest"] = json!(manifest);
    check(&changed, false, "same UI header over substituted file")?;
    let mut incomplete = original.clone();
    incomplete["external_inputs"]["iec_schema_probes"]
        .as_object_mut()
        .context("No schema probe map")?
        .remove("mqtt");
    check(&incomplete, false, "missing MQTT host worker")?;
    let mut stale = original.clone();
    stale["schema_version"] = json!(3);
    check(&stale, false, "earlier detached process inventory")?;
    // Reject the obsolete flat layout separately. Mutations of the current
    // layout must deserialize and reach the independent semantic check.
    let mut flat = original.clone();
    flat["external_inputs"]["iec_schema_probes"]["mapping"]["cases"][3]["rejected"]["code"] =
        json!(0);
    check(&flat, false, "additional result outside its assessment")?;

    let mapping = &original["external_inputs"]["iec_schema_probes"]["mapping"];
    let original_cases = mapping["cases"].as_array().context("Missing IEC cases")?;
    let mut shortened = original_cases.clone();
    shortened.remove(3);
    for (path, replacement, reason) in [
        ("/cases/3/rejected/result/code", json!(0), "negative probe"),
        ("/cases/3/rejected/result/code", json!(80), "negative probe"),
        (
            "/cases/3/rejected/result/marker",
            json!("V"),
            "negative probe",
        ),
        (
            "/cases/3/rejected/diagnostic_sha256",
            json!(hex::encode(Sha256::digest(
                b"cvc-complex-type.4 Header/1/1 @uuid"
            ))),
            "Schema diagnostic does not match",
        ),
        ("/cases/3/profile", json!("2007B"), "Expected schema"),
        ("/cases/3", original_cases[1].clone(), "Expected schema"),
        (
            "/cases",
            Value::Array(shortened),
            "Incomplete schema probes",
        ),
        (
            "/cases/3/accepted/result/input_sha256",
            original_cases[1]["accepted"]["result"]["input_sha256"].clone(),
            "positive probe",
        ),
        (
            "/host_sha256",
            json!(hash(120)),
            "Schema execution does not match",
        ),
        (
            "/target",
            json!(Target::LinuxArm),
            "Schema execution does not match",
        ),
    ] {
        let mut changed = original.clone();
        let evidence = &mut changed["external_inputs"]["iec_schema_probes"]["mapping"];
        let field = evidence
            .pointer_mut(path)
            .context("Missing IEC observation")?;
        assert_ne!(*field, replacement, "{path}");
        *field = replacement;
        let probe: SchemaProbe = serde_json::from_value(evidence.clone())?;
        let cause = probe
            .verify(&hash(110), Target::LinuxIntel)
            .err()
            .context("Altered IEC observation was accepted")?;
        assert!(format!("{cause:#}").contains(reason), "{path} {cause:#}");
        check(&changed, false, path)?;
    }
    for (pointer,value) in [
      ("/host_measurements/zero_rules/scales/0/complete",json!(false)),
      ("/host_measurements/zero_rules/scales/0/workbook_sha256/0",json!(hash(781))),
      ("/host_measurements/delivery/observations/0/pairs/0/results/candidate/window_ns",json!(1)),
      ("/host_measurements/delivery/observations/1/pairs/0/results/candidate/mqtt/observation/relay_terminal_sha256",original["assembly"]["candidate"]["mqtt"]["terminal_sha256"].clone()),
      ("/external_inputs/iec_schema_probes/collector/target",json!("aarch64-unknown-linux-gnu")),
      ("/thermal/online_after",json!("0-2\n")),
      ("/thermal/arch",json!("aarch64")),
      ("/host_measurements/zero_rules/scales/2/pairs/0/measured/candidate/real_modbus_reads/2/channel_id",json!(51)),
      ("/host_measurements/zero_rules/scales/2/pairs/0/measured/candidate/real_modbus_reads/0/stations/1/unit",json!(1)),
      ("/host_measurements/zero_rules/scales/2/pairs/0/measured/candidate/real_modbus_reads/3/workbook_sha256",json!(hash(1234))),
      ("/host_measurements/delivery/observations/0/pairs/0/results/candidate/execution/end_ns",json!(original["host_measurements"]["delivery"]["observations"][0]["pairs"][0]["results"]["candidate"]["execution"]["start_ns"].as_u64().context("No command")?+1)),
      ("/workbooks/generator/terminal/kill_sent",json!(true)),("/assembly/baseline/fanout/source_sha256",json!(hash(28))),
      ("/host_measurements/delivery/observations/1/pairs/1/results/baseline/mqtt/observation/lanes/0/records",json!(1)),
      ("/host_measurements/delivery/observations/0/pairs/0/results/candidate/mqtt/observation/relay/term_sent",json!(false)),
      ("/host_measurements/delivery/observations/3/pairs/1/results/candidate/queues/0/broker_completions/2",json!(1)),
      ("/host_measurements/delivery/observations/2/pairs/1/results/baseline/mqtt/observation/lanes/0/connections",json!(0)),
      ("/host_measurements/zero_rules/scales/0/pairs/1/measured/baseline/actor/exit_code",json!(1)),
      ("/host_measurements/zero_rules/scales/0/pairs/1/matching_thermal_observations",json!(false)),
      ("/host_measurements/zero_rules/scales/0/comparison/meets_minimum_throughput",json!(false)),
      ("/host_measurements/delivery/observations/0/pairs/1/thermal_match",json!(false)),
      ("/host_measurements/delivery/observations/0/meets_minimum_throughput",json!(false)),
    ]{
        let mut changed=original.clone();
        *changed.pointer_mut(pointer).context("Unknown mutation")?=value;
        check(&changed,false,pointer)?;
    }
    Ok(())
}

/// A complete report cannot substitute for an independently identified source selection.
#[test]
fn mismatched_qualification_sources_cannot_authorize_a_gateway_job() -> AnyhowResult<()> {
    let root = crate::workspace_root()?;
    let current = identity();
    let data = ci_tests::delivery(&root)?;
    let inspect = |selected: &Value, value: &Value| {
        super::inspect(&root, selected, Job::GatewayDelivery, value, &[])
    };
    inspect(&current, &data)?;
    let mut admitted = Vec::new();
    for (field, replacement) in [
        ("/engineering/workspace_head", json!("8".repeat(40))),
        ("/engineering/verifier_sha256", json!(hash(700))),
        ("/engineering/materialized_sha256", json!(hash(701))),
        ("/engineering/toolchain", json!("another compiler")),
        ("/engineering/source_bindings_sha256", json!(false)),
        ("/engineering/ui_checkout/clean", json!(false)),
        ("/engineering/ui_checkout/gitlink", json!("7".repeat(40))),
        ("/engineering/ui_checkout/source_sha256", json!(hash(702))),
        ("/checkout/ui/head", Value::Null),
        ("/checkout/host/head", json!("HEAD")),
    ] {
        let mut selected = current.clone();
        *selected
            .pointer_mut(field)
            .context("Invalid fixture selection")? = replacement;
        let mut reused = data.clone();
        reused["checkout"] = selected["checkout"].clone();
        if inspect(&selected, &reused).is_ok() {
            admitted.push(field);
        }
    }
    assert!(admitted.is_empty(), "Accepted {admitted:?}");
    Ok(())
}
