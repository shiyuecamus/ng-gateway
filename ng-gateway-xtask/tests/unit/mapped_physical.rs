//! The collection floor and the two terminal Kafka groups have separate physical witnesses.
use super::{Pause, RangeCut, Reply, Scans};
use anyhow::Result as AnyhowResult;
use serde_json::{json, Value};
use std::{fs, path::Path};

fn frame(address: u32, count: u32, read: u64) -> Value {
    json!({"function":3,"unit":1,"address":address,"quantityOrValue":count,"reads":read,"writes":0,"atNs":read*13})
}

fn trace(file: &Path, frames: &[Value]) -> AnyhowResult<()> {
    let mut bytes = String::from("{\"mode\":\"tcp\",\"library\":\"3.2.0\",\"port\":20901}\n");
    for row in frames {
        bytes += &format!("{row}\n");
    }
    bytes += &format!("{}\n", json!({"active":0,"writes":0,"reads":frames.len()}));
    fs::write(file, bytes)?;
    Ok(())
}

/// R038. Coverage is the minimum over the individual registers, not a sum of lengths.
#[test]
fn register_overlap_cannot_fill_the_last_register() -> AnyhowResult<()> {
    let owner = tempfile::tempdir()?;
    let file = owner.path().join("peer.jsonl");
    trace(&file, &[frame(0, 125, 1), frame(125, 1, 2)])?;
    let result = Scans::load(&file, 126)?;
    assert_eq!(
        result.coverage(1)?,
        json!({"reads":2,"complete_scans":1,"physical_observations":1})
    );
    trace(&file, &[frame(0, 125, 1), frame(124, 1, 2)])?;
    let missing = Scans::load(&file, 126)?
        .coverage(1)
        .expect_err("Last register was missing");
    assert!(missing
        .to_string()
        .contains("0 complete scans for 1 physical observations"));
    for (field, value) in [
        ("unit", 2),
        ("writes", 1),
        ("reads", 1),
        ("function", 4),
        ("quantityOrValue", 126),
    ] {
        let mut row = frame(125, 1, 2);
        row[field] = json!(value);
        trace(&file, &[frame(0, 125, 1), row])?;
        assert!(Scans::load(&file, 126).is_err(), "{field}");
    }
    Ok(())
}

/// R076. Both final scans must agree with their source generation and complete physical broker group.
#[test]
fn both_physical_cutoffs_have_an_exact_complete_delivery() -> AnyhowResult<()> {
    let owner = tempfile::tempdir()?;
    let file = owner.path().join("peer.jsonl");
    let mut reads = [0, 2, 0, 2, 0, 2]
        .into_iter()
        .enumerate()
        .map(|(i, addr)| frame(addr, if addr == 0 { 2 } else { 1 }, i as u64 + 1))
        .collect::<Vec<_>>();
    let mut cuts = json!({});
    let mut sample = json!({"observed_revisions":{},"delivery_coverage":{"routes":{}}});
    for (route, first, start) in [("a", 1, 10), ("b", 5, 20)] {
        cuts[route] = json!({"first_read":first,"last_read":first+1,"first_request_ms":start,"next_scan_ms":start+10,"confirmed_timestamp_ms":start+2,"acknowledged_operations":"3"});
        sample["observed_revisions"][route] = json!([1, 2].map(
            |points| json!({"physical_observation":true,"timestamp_ms":start+2,"points":points})
        ));
        sample["delivery_coverage"]["routes"][route] = json!({"final_source_timestamp_ms":start+2});
    }
    trace(&file, &reads)?;
    let physical = Scans::load(&file, 3)?;
    let fences = RangeCut::both(&cuts)?;
    physical.final_scans(&fences, &sample)?;
    let mut stale = sample.clone();
    stale["delivery_coverage"]["routes"]["b"]["final_source_timestamp_ms"] = json!(23);
    assert!(physical
        .final_scans(&fences, &stale)
        .is_err_and(|e| e.to_string().contains("earlier publication")));
    let mut partial = sample.clone();
    partial["observed_revisions"]["b"][0]["physical_observation"] = json!(false);
    assert!(physical
        .final_scans(&fences, &partial)
        .is_err_and(|e| e.to_string().contains("complete terminal input")));
    reads.push(frame(0, 2, 7));
    trace(&file, &reads)?;
    assert!(Scans::load(&file, 3)?
        .final_scans(&fences, &sample)
        .is_err_and(|e| e.to_string().contains("another physical read")));
    reads.pop();
    reads[5]["address"] = json!(1);
    trace(&file, &reads)?;
    assert!(Scans::load(&file, 3)?
        .final_scans(&fences, &sample)
        .is_err_and(|e| e.to_string().contains("final scan has a hole")));
    cuts["b"]["acknowledged_operations"] = json!("+1");
    assert!(RangeCut::both(&cuts).is_err());
    Ok(())
}

#[test]
fn only_ordered_complete_scans_during_pause_count_as_progress() -> AnyhowResult<()> {
    let mut pause = Pause::default();
    for i in 1..=12 {
        for n in 0..8 {
            let row = serde_json::from_value::<Reply>(frame(
                n * 125,
                125,
                (i - 1) * 8 + u64::from(n) + 1,
            ))?;
            pause.push(row, 1000)?;
        }
        assert_eq!(pause.complete(), i == 12);
    }
    let mut missing = Pause::default();
    missing.push(serde_json::from_value(frame(0, 125, 2))?, 1000)?;
    assert!(missing
        .push(serde_json::from_value(frame(875, 125, 3))?, 1000)
        .is_err());
    Ok(())
}
