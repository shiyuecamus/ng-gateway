//! The original lease is required even when the process reports successful shutdown.
use super::{measure, Role, Window};
use anyhow::Result as AnyhowResult;
use serde_json::json;
use std::fs;

const WINDOW: Window = Window {
    warmup_seconds: 5,
    measurement_seconds: 20,
};
const END: u64 = 25_000_000_100;

fn records(legacy: bool) -> Vec<String> {
    let (visitor, visits, bytes) = if legacy { (0, 0, 0) } else { (10, 1, 8000) };
    [100, 5_000_000_100, END]
        .into_iter()
        .enumerate()
        .flat_map(|(n, commit)| {
            let id = n + 1;
            [
                format!("entry\t{}\t1\t1\t{id}\t5\t0\n", commit - 2),
                format!(
                    "receive\t{}\t1\t1\t{id}\t{visitor}\t{visits}\t1\t1000\t16000\t{bytes}\n",
                    commit - 1
                ),
                format!("commit\t{commit}\t1\t1\t{id}\t1000\t1000\n"),
                format!("release\t{}\t1\t1\t{id}\t0\n", commit + 1),
            ]
        })
        .collect()
}

/// R007. A missing owner or a shortened commit cannot be repaired by matching ingress totals.
#[test]
fn measured_native_commit_and_final_release_share_the_original_identity() -> AnyhowResult<()> {
    let tmp = tempfile::tempdir()?;
    let trace = tmp.path().join("native-abi.tsv");
    let frames = json!({"accepted":1000,"committed_batch_ids":[1],"point_key_copy_bytes":8000});
    let read = || measure(&trace, Role::Candidate, 1000, WINDOW, &frames, false);
    let mut rows = records(false);
    fs::write(&trace, rows.concat())?;
    let sample = read()?;
    assert_eq!(sample["batch_and_lease_ids"], json!([[1, 1, 2]]));
    assert_eq!(sample["retirements"], 1);
    fs::write(&trace, rows[..7].concat() + &rows[8..].concat())?;
    assert!(read().is_err_and(|e| format!("{e:#}").contains("withheld a returned owner")));
    rows[6] = rows[6].replace("\t1000\n", "\t999\n");
    fs::write(&trace, rows.concat())?;
    assert!(read().is_err_and(|e| format!("{e:#}").contains("batch or receiving lease differs")));
    Ok(())
}

/// R008. Only the frozen dynamic role may discard an outcome strictly outside the window.
#[test]
fn legacy_disposition_cannot_justify_a_refused_c_release() -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("native-abi.tsv");
    let frames = json!({"accepted":1000,"committed_batch_ids":[1],"point_key_copy_bytes":0});
    let read = |role| measure(&file, role, 1000, WINDOW, &frames, false);
    let original = records(true).concat();
    let extra = |t| {
        format!("entry\t{t}\t1\t1\t4\t5\t0\nreceive\t{t}\t1\t1\t4\t0\t0\t1\t1000\t16000\t0\nrelease\t{}\t1\t1\t4\t1\n",END+3)
    };
    fs::write(&file, original.clone() + &extra(END + 2))?;
    assert_eq!(
        read(Role::Baseline)?["discarded_legacy_outcomes_outside_window"],
        1
    );
    let reason = "refused release or lost a measured disposition";
    assert!(read(Role::Candidate).is_err_and(|e| format!("{e:#}").contains(reason)));
    fs::write(&file, original + &extra(END - 2))?;
    assert!(read(Role::Baseline).is_err_and(|e| format!("{e:#}").contains(reason)));
    Ok(())
}
