//! Receipt claims cannot change the SDK, the coordinate, or either throughput floor.
use super::{compare, Metric, Scope, Shape};
use crate::workspace_root;
use anyhow::{Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::fs;

/// R098. Only SDK 0.3.0 at fixed 1000/100 admits a supported 90% terminal.
#[test]
fn ack_floor_requires_its_own_version_and_a_majority_of_the_actual_pairs() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let policy = "ng-gateway-xtask/verification/performance/mqtt-confirmation-tolerance.json";
    fs::create_dir_all(root.join(policy).parent().context("No policy folder")?)?;
    fs::copy(workspace_root()?.join(policy), root.join(policy))?;
    fs::create_dir(root.join("ng-gateway-sdk"))?;
    let sdk = root.join("ng-gateway-sdk/Cargo.toml");
    let release = |v: &str| fs::write(&sdk, format!("[package]\nversion = \"{v}\"\n"));
    release("0.3.0")?;
    let run = |baseline: &[u64],
               candidate: &[u64],
               points: u64,
               changed: u64,
               current: bool,
               host: u64|
     -> AnyhowResult<Value> {
        assert_eq!(baseline.len(), candidate.len());
        let sample = |acks: u64, committed: u64| {
            json!({"accepted_points":committed,"confirmed_dirty_points":acks,
            "state":"PASSED","window_ns":1_000_000_000u64,"resources":{"start":{"thermal_state":"nominal"},"end":{"thermal_state":"nominal"}}})
        };
        let pairs = baseline
            .iter()
            .zip(candidate)
            .enumerate()
            .map(|(i, (&a, &b))| {
                json!({
            "pair":i+1,"order":if i%2==0{["baseline","candidate"]}else{["candidate","baseline"]},
            "results":{"baseline":sample(a,10000),"candidate":sample(b,host)}})
            })
            .collect::<Vec<_>>();
        let shape = Shape {
            scope: Scope::FixedDirty,
            points: points.try_into()?,
            changed: changed.try_into()?,
        };
        let metric = if current {
            Metric::Changes(shape)
        } else {
            Metric::ArchivedChanges
        };
        Ok(compare(
            &root,
            metric,
            &json!({"minimum_pairs":5,"throughput_retained_percent_minimum":95}),
            &pairs,
        )?
        .summary)
    };
    let base = [10000; 5];
    for (acks, verdict, accepted) in [
        (9500, "target_met", true),
        (9436, "within_release_tolerance", true),
        (9000, "within_release_tolerance", true),
        (8999, "below_minimum", false),
    ] {
        let actual = run(&base, &[acks; 5], 1000, 100, true, 10000)?;
        assert_eq!(actual["mqtt_confirmation_policy"]["verdict"], verdict);
        assert_eq!(actual["complete"], accepted);
        assert_eq!(actual["confirmed_throughput_ratio"], acks as f64 / 10000.0);
    }
    let varying = [9000, 9000, 10000, 11000, 11000];
    let supported = run(&varying, &[9000; 5], 1000, 100, true, 10000)?;
    assert_eq!(supported["mqtt_confirmation_policy"]["pairs_at_minimum"], 3);
    assert_eq!(supported["complete"], true);
    let short = run(
        &varying,
        &[9000, 9000, 8999, 9000, 9000],
        1000,
        100,
        true,
        10000,
    )?;
    assert_eq!(short["mqtt_confirmation_policy"]["pairs_at_minimum"], 2);
    assert_eq!(
        short["mqtt_confirmation_policy"]["verdict"],
        "insufficient_pair_support"
    );
    assert_eq!(short["complete"], false);
    assert_eq!(
        run(&base, &[9500; 5], 1000, 100, true, 9499)?["complete"],
        false
    );
    assert_eq!(
        run(&base, &[9499; 5], 10000, 100, true, 10000)?["complete"],
        false
    );
    assert_eq!(
        run(&base, &[9500; 5], 10000, 100, true, 10000)?["complete"],
        true
    );
    assert_eq!(
        run(&base, &[9499; 5], 1000, 1, true, 10000)?["complete"],
        false
    );
    assert_eq!(
        run(&base[..4], &[9400; 4], 1000, 100, true, 10000)?["complete"],
        false
    );
    assert_eq!(
        run(&[0; 5], &[0; 5], 1000, 100, true, 10000)?["complete"],
        false
    );
    let past = run(&base, &[8900; 5], 1000, 100, false, 10000)?;
    assert_eq!(past["complete"], true);
    assert!(past.get("mqtt_confirmation_policy").is_none());
    for v in ["0.2.0", "0.4.0", "0.5.0"] {
        release(v)?;
        let other = run(&base, &[9499; 5], 1000, 100, true, 10000)?;
        assert_eq!(other["mqtt_confirmation_policy"]["minimum_percent"], 95);
        assert_eq!(other["complete"], false);
    }
    Ok(())
}
