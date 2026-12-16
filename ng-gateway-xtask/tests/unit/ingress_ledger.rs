//! Recover ingress from the original window, including real allocator and collector counters.
use super::{measure, Window};
use crate::verify::gateway::admission;
use anyhow::Result as AnyhowResult;
use serde_json::json;
use std::{collections::BTreeSet, fs};

const WINDOW: Window = Window {
    warmup_seconds: 5,
    measurement_seconds: 20,
};
const HEADER: &str = "publication_offset_ns\tingress_latency_ns\taccepted\tfailed";
const ALLOCATOR: &str = "allocation_requests\tallocated_bytes";
const SCANS: &str = "coverage_checks\tcoverage_dispositions\tpoint_key_copy_bytes";

/// R033. A failed-only batch contributes failures but no latency quantile.
#[test]
fn publication_times_are_left_closed_and_right_open() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("ingress.tsv");
    let read = |body: &str| {
        fs::write(&path, format!("{HEADER}\n{body}"))?;
        measure(&path, WINDOW)
    };
    let good=read("5000000001\t15\t1\t1\n5000000000\t10\t2\t0\n5000000002\t999\t0\t3\n24999999999\t25\t7\t0\n")?;
    assert_eq!(
        good,
        json!({"accepted":10,"failed":4,"duration_ns":20_000_000_000u64,"p50_ns":15,"p95_ns":25,"p99_ns":25,"p100_ns":25})
    );
    for (input, reason) in [
        ("4999999999\t10\t1\t0\n", "invalid publication time"),
        ("25000000000\t10\t1\t0\n", "invalid publication time"),
        (
            "5000000000\t10\t0\t0\n",
            "invalid publication time or count",
        ),
        ("5000000000\t10\t-1\t0\n", "Invalid ingress observation"),
        ("5000000000\t10\t1\t0", "Invalid ingress observation"),
        ("5000000000\t10\t0\t3\n", "no accepted batches"),
        ("", "no accepted batches"),
    ] {
        let error = read(input).expect_err("Invalid sample");
        assert!(format!("{error:#}").contains(reason), "{input:?} {error:#}");
    }
    Ok(())
}

/// R034. Retain the original allocation evidence and all actual visits.
#[test]
fn allocator_and_coverage_fields_require_measured_pairs() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("ingress.tsv");
    let read = |body: &str| {
        fs::write(&path, format!("{HEADER}\t{ALLOCATOR}{body}"))?;
        measure(&path, WINDOW)
    };
    let first = "\n5000000001\t15\t1\t0\t4\t512\n";
    let report = read(&format!("{first}5000000002\t20\t2\t0\t3\t192\n"))?;
    let historical = path.with_file_name("four-column-archive.tsv");
    fs::write(&historical, format!("{HEADER}\n5000000001\t15\t1\t0\n"))?;
    let legacy = measure(&historical, WINDOW)?;
    assert!(legacy.get("allocation_requests").is_none() && legacy.get("allocated_bytes").is_none());
    for (requests, bytes, accepted) in [
        (0, 0, true),
        (3, 3, true),
        (88888, 0, false),
        (0, 16, false),
        (9, 8, false),
    ] {
        let result = read(&format!("\n5000000001\t15\t1\t0\t{requests}\t{bytes}\n"));
        assert_eq!(result.is_ok(), accepted, "{requests} / {bytes}");
    }
    for (requests, bytes) in [(u64::MAX, u64::MAX), (1, u64::MAX)] {
        let maximum = format!("\n5000000001\t15\t1\t0\t{requests}\t{bytes}\n");
        assert_eq!(read(&maximum)?["allocated_bytes"], u64::MAX);
        let overflow = read(&format!("{maximum}5000000002\t16\t1\t0\t1\t1\n"))
            .expect_err("The accumulated counter must not wrap");
        assert!(format!("{overflow:#}").contains("Counter overflow"));
    }
    for pair in ["1", "1\t", "\t1", "1\t18446744073709551616", "1\tinvalid"] {
        let body = format!("\n5000000001\t15\t1\t0\t{pair}\n");
        let error = read(&body).expect_err("Malformed allocator observation");
        assert!(format!("{error:#}").contains("Invalid ingress observation"));
    }
    assert_eq!(report["allocation_requests"], 7);
    assert_eq!(report["allocated_bytes"], 704);
    let missing = read(&format!("{first}5000000002\t20\t2\t0\t0\t192\n")).expect_err("No requests");
    assert!(format!("{missing:#}").contains("Invalid actual allocator counters"));
    let report = read(&format!(
        "\t{SCANS}\n5000000000\t10\t2\t1\t2\t64\t3\t3\t12\n"
    ))?;
    assert_eq!(report["coverage_checks"], 3);
    assert_eq!(report["coverage_dispositions"], 3);
    assert_eq!(report["point_key_copy_bytes"], 12);
    let missing = read(&format!(
        "\t{SCANS}\n5000000000\t10\t2\t1\t2\t64\t2\t3\t12\n"
    ))
    .expect_err("Missing visit");
    assert!(format!("{missing:#}").contains("Actual coverage visits disagree"));
    Ok(())
}

/// R035. A missing series, reset, failure, or timeout cannot count as healthy progress.
#[test]
fn all_three_collector_series_are_monotonic() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let metrics = |values: [usize; 3]| {
        ["success","failed","timeout"].into_iter().zip(values)
        .map(|(state,count)|format!("ng_gateway_southward_collect_cycle_seconds_count{{driver=\"modbus\",channel_id=\"7\",result=\"{state}\"}} {count}\n"))
        .collect::<String>()
    };
    let start = dir.path().join("start.prom");
    let end = dir.path().join("end.prom");
    fs::write(start, metrics([8, 3, 2]))?;
    let inspect = || {
        admission::collect(
            dir.path(),
            &BTreeSet::from([7]),
            admission::Counters::Normal,
        )
    };
    fs::write(&end, metrics([18, 3, 2]))?;
    let observed = inspect()?;
    assert_eq!(observed["success"], 10);
    assert_eq!(observed["failed"], 0);
    assert_eq!(observed["timeout"], 0);
    for row in [[18, 4, 2], [18, 3, 3], [7, 3, 2], [8, 3, 2]] {
        fs::write(&end, metrics(row))?;
        assert!(inspect().is_err_and(|e| e
            .to_string()
            .contains("collectors failed, timed out, stalled, or reset")));
    }
    fs::write(
        &end,
        metrics([18, 3, 2]).lines().take(1).collect::<String>() + "\n",
    )?;
    assert!(inspect().is_err_and(|e| e.to_string().contains("Missing collection cycle series")));
    Ok(())
}

/// R036. Non-canonical, reused and missing batch numbers cannot mask a gap.
#[test]
fn counted_ingress_keeps_its_exact_original_batch_sequence() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("ingress.tsv");
    let row = "5000000000\t105\t10\t0\t2\t64\t10\t10\t12\n";
    let inspect = |number: &str| {
        fs::write(
            &file,
            format!("batch_id\t{HEADER}\t{ALLOCATOR}\t{SCANS}\n1\t{row}{number}\t{row}"),
        )?;
        measure(&file, WINDOW)
    };
    assert_eq!(inspect("2")?["committed_batch_ids"], json!([1, 2]));
    for bad in ["1", "02", "3", "+2", "", " 2", "18446744073709551616"] {
        let error = inspect(bad).expect_err("Wrong batch identity");
        assert!(
            format!("{error:#}").contains("Ingress batch identity differs"),
            "{error:#}"
        );
    }
    Ok(())
}

/// A failed batch is still part of the physical sequence but cannot earn a committed ID.
#[test]
fn mixed_ingress_keeps_the_original_ids_for_successful_batches() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("batch.tsv");
    let accepted = "5000000000\t30\t1\t0\t1\t64\t1\t1\t0\n";
    let failed = "5000000000\t90\t0\t1\t0\t0\t1\t1\t0\n";
    fs::write(
        &path,
        format!("batch_id\t{HEADER}\t{ALLOCATOR}\t{SCANS}\n1\t{accepted}2\t{failed}3\t{accepted}"),
    )?;
    let data = measure(&path, WINDOW)?;
    assert_eq!(data["committed_batch_ids"], json!([1, 3]));
    assert_eq!(data["failed"], 1);
    assert_eq!(data["p100_ns"], 30);
    fs::write(&path,format!("batch_id\t{HEADER}\t{ALLOCATOR}\t{SCANS}\n1\t{failed}2\t{failed}3\t{accepted}4\t{failed}5\t{accepted}6\t{failed}"))?;
    let holes = measure(&path, WINDOW)?;
    assert_eq!(holes["committed_batch_ids"], json!([3, 5]));
    assert_eq!(holes["failed"], 4);
    Ok(())
}
