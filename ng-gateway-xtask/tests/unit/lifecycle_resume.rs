//! A historical artifact cannot select a weaker execution path.
use super::{
    disjoint, failed_coordinate, Admission, Entry, Request, Role, COLLECTOR_FAILURE, FIXED, MODBUS,
    PREPARATION, RESUME, WORKER, ZERO,
};
use crate::verify::{Comparison, Performance};
use anyhow::Result as AnyhowResult;
use serde_json::{json, Value};
use std::ffi::OsString;

#[test]
fn external_receipts_are_read_only_and_cannot_mix_with_a_continuation() -> AnyhowResult<()> {
    let gateway = Entry::Diagnostic(Performance::Gateway, Some(Comparison::Lifecycle));
    let supplied = |entry: Entry, vars: &[&str]| {
        entry.resolve(|name| {
            vars.contains(&name)
                .then(|| OsString::from(format!("/work/{name}")))
        })
    };
    assert_eq!(supplied(Entry::Formal, &[])?, Request::Current);
    for name in [ZERO, FIXED, MODBUS, PREPARATION, RESUME, WORKER] {
        for entry in [
            Entry::Formal,
            Entry::Diagnostic(Performance::All, None),
            Entry::Diagnostic(Performance::Components, None),
            Entry::Diagnostic(Performance::Gateway, None),
        ] {
            assert!(supplied(entry, &[name]).is_err());
        }
        assert!(supplied(gateway, &[name, MODBUS, PREPARATION]).is_err());
    }
    for name in [ZERO, FIXED, RESUME, WORKER] {
        assert!(supplied(gateway, &[name]).is_err());
    }
    assert!(matches!(supplied(gateway, &[MODBUS])?, Request::Modbus(_)));
    assert!(matches!(
        supplied(gateway, &[PREPARATION])?,
        Request::Preparation(_)
    ));
    assert!(matches!(
        supplied(gateway, &[WORKER, RESUME])?,
        Request::Lifecycle { .. }
    ));
    for name in [ZERO, FIXED, MODBUS, PREPARATION] {
        assert!(supplied(gateway, &[WORKER, RESUME, name]).is_err());
    }
    for contract in [
        Comparison::Collection,
        Comparison::Delivery,
        Comparison::Foundation,
    ] {
        assert!(supplied(
            Entry::Diagnostic(Performance::Gateway, Some(contract)),
            &[WORKER, RESUME]
        )
        .is_err());
    }
    assert!(gateway
        .resolve(|name| match name {
            WORKER => Some("/work/a/new".into()),
            RESUME => Some("/work/a".into()),
            _ => None,
        })
        .is_err());
    assert!(gateway
        .resolve(|name| (name == MODBUS).then(OsString::new))
        .is_err());
    Ok(())
}

fn cohort(begin: u64, failed: bool) -> Value {
    let mut pairs = Vec::new();
    let mut now = begin;
    for i in 1..=if failed { 2 } else { 5 } {
        let mut results = json!({});
        let order = Role::order(i);
        for role in order {
            let hash = |n| format!("{:064x}", now + n);
            let stamp = json!({"start_ns":now,"end_ns":now+20,"terminal_sha256":hash(1)});
            let content = if failed && i == 2 && role == Role::Baseline {
                let mut raw = json!({});
                for (n, key) in Admission::Collector.required().iter().enumerate() {
                    raw[*key] = json!(hash(10 + n as u64));
                }
                raw["terminal.json"] = stamp["terminal_sha256"].clone();
                json!({"state":"FAILED","exit_code":0,"detail":COLLECTOR_FAILURE,"execution":stamp,
                    "ingress_sha256":raw["ingress.tsv"], "broker_sha256":hash(3),"dirty_sha256":hash(4),
                    "source_sha256":"079e2026862408a500e9764b23f5524ee31be86fed53627731fd6c3226681975",
                    "collectors":{"success":8,"failed":1,"timeout":0,"scrapes_sha256":{"start":hash(6),"end":hash(7)}},
                    "real_modbus_reads":[{"reads":99,"trace_sha256":hash(8)}],"raw_sha256":raw})
            } else {
                json!({"state":"PASSED","exit_code":0,"execution":stamp,"ingress_sha256":hash(2),"broker_sha256":hash(3),"dirty_sha256":hash(4)})
            };
            results[role.name()] = content;
            now += 30;
        }
        pairs.push(json!({"pair":i,"attempt":1,"order":order,"thermal_match":!failed||i!=2,"results":results}));
    }
    json!({"scope":"fixed_dirty","points":1000,"changed":100,"pairs":pairs,"baseline_variant":"baseline","complete":!failed,"thermally_matched_pairs":if failed{1}else{5}})
}

#[test]
fn only_an_isolated_baseline_fault_allows_a_new_complete_lifecycle_cohort() -> AnyhowResult<()> {
    let prior = cohort(10, true);
    let row = json!({"complete":false,"observations":[prior,{"complete":true}]});
    let fresh = cohort(500, false);
    let rejected = failed_coordinate(&row)?;
    disjoint(&rejected, &fresh, 200)?;
    let rejects =
        |item: Value| failed_coordinate(&json!({"complete":false,"observations":[item]})).is_err();
    for (key, value) in [
        ("points", json!(10000)),
        ("scope", json!("sparse_dirty")),
        ("baseline_variant", json!("baseline-native-wait")),
        ("complete", json!(true)),
    ] {
        let mut bad = prior.clone();
        bad[key] = value;
        assert!(rejects(bad), "{key}");
    }
    let mut other = row.clone();
    other["observations"][1]["complete"] = json!(false);
    assert!(failed_coordinate(&other).is_err());
    for key in ["candidate", "baseline"] {
        let mut old = prior.clone();
        old["pairs"][0]["results"][key]["state"] = json!("FAILED");
        assert!(rejects(old));
        let mut borrowed = fresh.clone();
        borrowed["pairs"][4]["results"][key]["ingress_sha256"] =
            prior["pairs"][0]["results"][key]["ingress_sha256"].clone();
        assert!(disjoint(&rejected, &borrowed, 200).is_err());
        let mut missing = fresh.clone();
        missing["pairs"][1]["results"][key].take();
        assert!(disjoint(&rejected, &missing, 200).is_err());
    }
    let mut wrong = prior.clone();
    wrong["pairs"][1]["results"]["baseline"]["collectors"]["failed"] = json!(0);
    assert!(rejects(wrong));
    let mut borrowed = fresh.clone();
    borrowed["pairs"][1]["results"]["third"] = borrowed["pairs"][1]["results"]["candidate"].clone();
    assert!(
        disjoint(&rejected, &borrowed, 200).is_err(),
        "A new role escaped the recovery roster"
    );
    let mut wrong = prior.clone();
    wrong["pairs"][0]["results"]["baseline"]["ingress_sha256"] =
        wrong["pairs"][0]["results"]["candidate"]["broker_sha256"].clone();
    assert!(rejects(wrong), "Reused traces reached the recovery path");
    let mut extra = prior.clone();
    extra["resumption"] = json!(null);
    assert!(rejects(extra));
    let mut partial = fresh.clone();
    partial["pairs"]
        .as_array_mut()
        .expect("Original five trials")
        .pop();
    assert!(disjoint(&rejected, &partial, 200).is_err());
    assert!(disjoint(&rejected, &fresh, 501).is_err());
    Ok(())
}
