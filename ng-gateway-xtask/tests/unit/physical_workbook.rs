//! Verify fixed old bytes and physically edited ZIPs with new, internally consistent manifests.
use super::{Batch, Input, Manifest, Workbook, MEMBERS};
use crate::verify::abi::digest;
use anyhow::{ensure, Result as AnyhowResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};
use zip::{write::SimpleFileOptions, CompressionMethod, DateTime, ZipArchive, ZipWriter};

fn original(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/workloads")
        .join(name)
}

/// Every content edit receives a fresh CRC and external SHA, so the row verifier must reject it.
fn edit(output: &Path, member: &str, from: &str, to: &str) -> AnyhowResult<()> {
    let mut source = ZipArchive::new(File::open(original("dense-1-1.xlsx"))?)?;
    let mut writer = ZipWriter::new(File::create_new(output)?);
    for (name, _) in MEMBERS {
        if member == name && to == "omit" {
            continue;
        }
        let options = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(6))
            .last_modified_time(DateTime::from_date_and_time(1980, 1, 1, 0, 0, 0)?)
            .unix_permissions(0o600);
        writer.start_file(name, options)?;
        let mut content = String::new();
        source.by_name(name)?.read_to_string(&mut content)?;
        if name == member {
            ensure!(content.contains(from), "No matching original field");
            content = content.replacen(from, to, 1);
        }
        writer.write_all(content.as_bytes())?;
    }
    writer.finish()?.sync_all()?;
    Ok(())
}

fn index(dir: &Path, kind: Input) -> AnyhowResult<()> {
    let name = kind.path(1);
    let file = dir.join(&name);
    let (_, count) = kind.layout()?;
    let entry = json!({"input":kind,"channel":1,"point_rows":count,"path":name,"bytes":file.metadata()?.len(),"sha256":digest(&file)?});
    fs::write(
        dir.join("manifest.json"),
        serde_json::to_vec(&json!({"schema_version":1,"files":[entry]}))?,
    )?;
    Ok(())
}

#[test]
fn original_rows_and_same_key_on_distinct_devices_have_one_physical_owner() -> AnyhowResult<()> {
    for (kind, sha) in [
        (
            Input::Dense { points: 1 },
            "66bb358439c34532ec667f849e164a368c942a86f6087e7f3e88d072efab07e8",
        ),
        (
            Input::Snapshot {},
            "a6e85f2306748a1df4887aef7aaa8f0f2c3cb6bdd90b1321c2c5c444beb0036c",
        ),
    ] {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let file = base.join(kind.path(1));
        fs::copy(original(&kind.path(1)), &file)?;
        assert_eq!(digest(&file)?, sha);
        index(&base, kind)?;
        let batch = Batch::open(&base, &BTreeSet::from([kind]))?;
        assert_eq!(batch.channels(kind)?[0]["sha256"], sha);
        assert!(Batch::open(&base, &BTreeSet::from([Input::NamedSingle {}])).is_err());
        fs::write(&file, "one-sided replacement")?;
        assert!(batch.channels(kind).is_err());
        fs::remove_file(&file)?;
        symlink(original(&kind.path(1)), &file)?;
        assert!(Batch::open(&base, &BTreeSet::from([kind])).is_err());
    }
    Ok(())
}

#[test]
fn approved_compression_changes_cannot_hide_a_different_register_or_column() -> AnyhowResult<()> {
    let (data, _) = MEMBERS[4];
    let input = Input::Dense { points: 1 };
    for (part, old, new) in [
        (data, "<v>0</v>", "<v>1</v>"),
        (data, "UInt16", "Float32"),
        (data, "<t>Key</t>", "<t>Name</t>"),
        (data, "r=\"I1\"", "r=\"J1\""),
        (data, "<v>1</v>", "<v>2</v>"),
        (data, "p1-0-0", "p1-0-1"),
        (data, "t=\"inlineStr\"", "t=\"s\""),
        (MEMBERS[2].0, "state=\"hidden\"", "state=\"visible\""),
        (MEMBERS[5].0, "", "omit"),
        (MEMBERS[5].0, "en-US", "zh-CN"),
        (MEMBERS[3].0, "sheet2.xml", "sheet1.xml"),
        (data, "UInt16", "UInt16"),
    ] {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        edit(&base.join(input.path(1)), part, old, new)?;
        index(&base, input)?;
        let observed = Batch::open(&base, &BTreeSet::from([input]));
        if old == new {
            observed?;
        } else {
            assert!(observed.is_err(), "{part}: {old} -> {new}");
        }
    }
    Ok(())
}

/// Model the public record only. The ZIP tests above independently open and corrupt real files.
pub(in crate::verify) fn inventory(toolchain: &str, snapshot: bool) -> AnyhowResult<Value> {
    let inputs = [1, 100, 1000, 10_000, 100_000]
        .into_iter()
        .map(|points| Input::Dense { points })
        .chain([Input::NamedSingle {}])
        .chain(snapshot.then_some(Input::Snapshot {}))
        .collect::<BTreeSet<_>>();
    let mut files = Vec::new();
    for &input in &inputs {
        let size = match input {
            Input::Dense { points } => points,
            Input::NamedSingle {} => 1,
            Input::Snapshot {} => 100,
        };
        for channel in 1..=size.div_ceil(10_000) {
            let name = input.path(channel);
            let sha256 = hex::encode(Sha256::digest(name.as_bytes()));
            files.push(Workbook {
                input,
                channel,
                point_rows: size.min(10_000),
                path: name,
                bytes: 3500,
                sha256,
            });
        }
    }
    let batch = Manifest {
        schema_version: 1,
        files,
    };
    let mut index = serde_json::to_vec(&batch)?;
    index.push(b'\n');
    let sha = hex::encode(Sha256::digest(index));
    let request = format!(
        "{{\"schema_version\":1,\"inputs\":{}}}",
        serde_json::to_string(&inputs)?
    );
    Ok(json!({"manifest_sha256":sha,"files":batch.files,
        "generator":{"program":"gateway_workload","feature":"modbus","profile":"release","toolchain":toolchain,
        "executable_sha256":"4".repeat(64),"events_sha256":"8".repeat(64),"stdout_sha256":sha,
        "request_sha256":hex::encode(Sha256::digest(request.as_bytes())),
        "terminal":{"exit_code":0,"termination_signal":null,"external_signal":null,"environment_stop":null,"runner_error":null,
            "cleanup_error":null,"unretired_group_members_after_leader_exit":[],"term_sent":false,"kill_sent":false}}}))
}
