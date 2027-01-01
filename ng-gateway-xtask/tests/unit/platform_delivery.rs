//! Direct substitutions must fail before any package manager can run.
use super::{
    aggregate, check_startup, filenames, linux::verify_runtime, same_checkout, Artifact, Package,
    Target,
};
use crate::verify::{
    receipts,
    schema_probe::{SchemaProbe, LINUX_PAIR},
};
use anyhow::{Context, Result as AnyhowResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fs, os::unix::fs::symlink};

#[test]
fn the_platform_owner_publishes_while_an_independent_writer_is_excluded() -> AnyhowResult<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let output = root.join("result.json");
    let result = json!({"target":"aarch64-apple-darwin","resources_retired":true});
    let observed = receipts::single_result(&root, || {
        let competitor = receipts::terminal(&output, &json!({"substitution":true})).unwrap_err();
        assert!(format!("{competitor:#}").contains("Result directory is busy"));
        assert!(!output.exists());
        Ok(result.clone())
    })?;
    assert_eq!(observed, result);
    assert_eq!(fs::read(&output)?, serde_json::to_vec(&result)?);
    assert_eq!(fs::read_dir(&root)?.count(), 1);
    let retry = receipts::single_result(&root, || Ok(Value::Null)).unwrap_err();
    assert!(format!("{retry:#}").contains("empty"));
    assert_eq!(fs::read(&output)?, serde_json::to_vec(&result)?);
    Ok(())
}

#[test]
fn a_platform_capture_cannot_follow_a_swapped_directory_or_take_over_foreign_files(
) -> AnyhowResult<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let output = base.join("output");
    let original = base.join("original");
    fs::create_dir(&output)?;
    let changed = receipts::single_result(&output, || {
        fs::rename(&output, &original)?;
        fs::create_dir(&output)?;
        Ok(true)
    })
    .unwrap_err();
    assert!(changed.to_string().contains("directory changed"));
    for dir in [&output, &original] {
        assert!(fs::read_dir(dir)?.next().is_none());
    }
    let alias = base.join("redirected");
    symlink(&original, &alias)?;
    let redirected = receipts::single_result(&alias, || Ok(true)).unwrap_err();
    assert!(redirected
        .to_string()
        .contains("Redirected result directory"));
    for name in ["other.json", "result.json"] {
        let file = output.join(name);
        let collision = receipts::single_result(&output, || {
            fs::write(&file, b"existing")?;
            Ok(true)
        })
        .unwrap_err();
        assert!(collision.to_string().contains("empty"));
        assert_eq!(fs::read(&file)?, b"existing");
        assert_eq!(fs::read_dir(&output)?.count(), 1);
        fs::remove_file(file)?;
    }
    Ok(())
}

#[test]
fn a_failed_platform_capture_preserves_the_error_and_allows_a_fresh_attempt() -> AnyhowResult<()> {
    let temp = tempfile::tempdir()?;
    let output = temp.path().canonicalize()?;
    let failure = receipts::single_result(&output, || -> AnyhowResult<bool> {
        anyhow::bail!("installation refused")
    })
    .unwrap_err();
    assert_eq!(failure.to_string(), "installation refused");
    assert!(fs::read_dir(&output)?.next().is_none());
    let report = receipts::single_result(&output, || Ok([1_u64, 2]))?;
    assert_eq!(report, [1, 2]);
    assert_eq!(fs::read(output.join("result.json"))?, b"[1,2]");
    Ok(())
}

#[test]
fn only_four_direct_platform_receipts_can_form_a_matrix() -> AnyhowResult<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let dir = root.join("receipts");
    fs::create_dir(&dir)?;
    assert!(aggregate(&root, &Value::Null, &dir).is_err());
    for target in [
        Target::MacArm,
        Target::MacIntel,
        Target::LinuxArm,
        Target::LinuxIntel,
    ] {
        let work = dir.join(target.triple());
        fs::create_dir(&work)?;
        fs::write(work.join("result.json"), r#"{"passed":true}"#)?;
        assert!(aggregate(&root, &Value::Null, &dir).is_err());
    }
    fs::write(dir.join("extra.json"), "{}")?;
    assert!(aggregate(&root, &Value::Null, &dir).is_err());
    fs::remove_file(dir.join("extra.json"))?;
    let source = dir.join(Target::MacArm.triple()).join("result.json");
    let path = dir.join(Target::MacIntel.triple()).join("result.json");
    fs::remove_file(&path)?;
    symlink(&source, &path)?;
    assert!(aggregate(&root, &Value::Null, &dir).is_err());
    Ok(())
}

#[test]
fn linux_architecture_names_and_compiler_hosts_are_not_exchangeable() -> AnyhowResult<()> {
    let mut all = BTreeSet::new();
    for target in [
        Target::MacArm,
        Target::MacIntel,
        Target::LinuxArm,
        Target::LinuxIntel,
    ] {
        let files = filenames(target, &"1.5.0-rc.2".parse()?);
        for name in files.values() {
            assert!(all.insert(name.clone()));
        }
        if target.linux() {
            assert!(files.contains_key(&Artifact::Runtime));
            assert_eq!(files.len(), 3);
        } else {
            assert_eq!(
                files.keys().copied().collect::<Vec<_>>(),
                [Artifact::Homebrew]
            );
        }
    }
    assert_eq!(all.len(), 8);
    let mut source = json!({});
    for field in [
        "head",
        "gitlink",
        "checkout",
        "tree",
        "ui_tree",
        "cargo_lock",
        "semantic_lock",
        "ui_lock",
        "workflow",
        "release_workflow",
        "run",
        "attempt",
    ] {
        source[field] = json!("original");
    }
    let version="rustc 1.99.1 (58cf8f9c3 2026-10-13)\nbinary: rustc\ncommit-hash: 58cf8f9c35b355199727627d07ae34a4e2846d67\ncommit-date: 2026-10-13\nhost: x86_64-unknown-linux-gnu\nrelease: 1.99.1\nLLVM version: 23.1.1";
    source["rustc"] = json!(version);
    source["cargo"] = json!("cargo 1.99.1 (5f94df478 2026-08-27)");
    same_checkout(&source, &source, Target::LinuxIntel)?;
    let mut mac = source.clone();
    mac["rustc"] = json!(version.replace("x86_64-unknown-linux-gnu", "aarch64-apple-darwin"));
    same_checkout(&source, &mac, Target::MacArm)?;
    for (key, replaced) in [
        ("rustc", version.replace("58cf8f9c3", "18cf8f9c3")),
        ("cargo", "cargo 1.99.1 (123456789 2026-08-27)".to_owned()),
        ("rustc", version.replace("23.1.1", "23.1.0")),
        (
            "rustc",
            format!("{version}\nhost: x86_64-unknown-linux-gnu"),
        ),
    ] {
        let mut foreign = source.clone();
        foreign[key] = json!(replaced);
        assert!(
            same_checkout(&source, &foreign, Target::LinuxIntel).is_err(),
            "{key}"
        );
    }
    assert!(same_checkout(&source, &source, Target::LinuxArm).is_err());
    for field in [
        "cargo_lock",
        "semantic_lock",
        "workflow",
        "ui_lock",
        "release_workflow",
        "head",
        "gitlink",
        "run",
        "attempt",
    ] {
        let mut changed = source.clone();
        changed[field] = json!("different");
        assert!(same_checkout(&source, &changed, Target::LinuxIntel).is_err());
    }
    Ok(())
}

fn restricted_worker(host: &str) -> Value {
    let id = "c".repeat(64);
    let assessment = |accepted: bool| {
        let (xml, stem, verdict, code, state, start) = if accepted {
            (LINUX_PAIR.valid, "iec-accepted", "V", 0, "PASSED", 1_u64)
        } else {
            (LINUX_PAIR.invalid, "iec-rejected", "R", 3, "FAILED", 3_u64)
        };
        let length = xml.len().to_string();
        let argv = [
            "/usr/bin/docker",
            "--host",
            "unix:///var/run/docker.sock",
            "exec",
            "--interactive",
            &id,
            "/usr/bin/env",
            "-i",
            "/usr/bin/timeout",
            "--kill-after=2s",
            "8s",
            "/usr/bin/prlimit",
            "--as=268435456:268435456",
            "--cpu=9:9",
            "--core=0:0",
            "--fsize=0:0",
            "--nofile=64:64",
            "--nproc=1:1",
            "--",
            "/opt/ng-gateway/bin/ng-gateway-bin",
            "--iec-xsd-v1",
            "2017B6",
            &length,
            "16777216",
            "134217728",
            "16384",
        ];
        let stream = |extension: &str, data: &str| {
            json!({
            "path":format!("/lab/{stem}.{extension}"),
            "sha256":hex::encode(Sha256::digest(data)), "bytes":data.len()})
        };
        json!({"input_sha256":hex::encode(Sha256::digest(xml)),"process":{
            "argv":argv,"cwd":"/lab/engine","at_utc":"2026-12-01T00:00:00Z",
            "monotonic_ns":{"start":start*1_000_000_000,"end":(start+1)*1_000_000_000},
            "elapsed_seconds":1.0,"free_bytes_at_start":null,"minimum_free_bytes":null,
            "state":state,"exit_code":code,"termination_signal":null,"external_signal":null,
            "environment_stop":null,"runner_error":null,"cleanup_error":null,"term_sent":false,
            "kill_sent":false,"unretired_group_members_after_leader_exit":[],
            "log":stream("stdout",verdict),"stderr":stream("stderr",if accepted { "" } else { "cvc-datatype-valid @version/1" })}})
    };
    json!({"container":id,"before_sha256":host,"after_sha256":host,
        "accepted":assessment(true),"rejected":assessment(false)})
}

#[test]
fn a_fresh_database_or_unready_restart_cannot_replace_reopening() -> AnyhowResult<()> {
    let index = "d".repeat(64);
    let first = json!({"role":"installed","container":"c".repeat(64),"ready":200,"exit_code":0,"index_sha256":index,
        "database":[12,34],"configuration_sha256":"b".repeat(64),"log_sha256":"a".repeat(64)});
    let mut second = first.clone();
    second["role"] = json!("reopened");
    let product = "1.2.3".parse()?;
    let host = "f".repeat(64);
    let mut valid = json!({"sessions":[first,second],"binary_version":"ng-gateway 1.2.3"});
    let check = |row: &Value| check_startup(row, &index, &product, Artifact::Deb, &host);
    assert!(
        check(&valid).is_err(),
        "health does not establish the installed IEC worker"
    );
    valid["guest_worker"] = restricted_worker(&host);
    check(&valid)?;
    assert!(check_startup(&valid, &index, &product, Artifact::Runtime, &host).is_err());
    for (field, replacement) in [
        ("/guest_worker/container", json!("e".repeat(64))),
        ("/guest_worker/after_sha256", json!("e".repeat(64))),
        ("/guest_worker/rejected/input_sha256", json!("e".repeat(64))),
        (
            "/guest_worker/rejected/process/argv/12",
            json!("--as=unlimited"),
        ),
        (
            "/guest_worker/accepted/process/argv/19",
            json!("/tmp/other-host"),
        ),
        ("/guest_worker/rejected/process/exit_code", json!(80)),
        ("/guest_worker/rejected/process/stderr/bytes", json!(0)),
        (
            "/guest_worker/rejected/process/stderr/sha256",
            json!(hex::encode(Sha256::digest("cvc-datatype-valid @release/1"))),
        ),
        ("/guest_worker/accepted/process/stderr/bytes", json!(1)),
        (
            "/guest_worker/rejected/process/log/sha256",
            json!(hex::encode(Sha256::digest(b"V"))),
        ),
        (
            "/guest_worker/rejected/process/cleanup_error",
            json!("unretired"),
        ),
        ("/guest_worker/accepted/process/log/bytes", json!(0)),
    ] {
        let mut changed = valid.clone();
        *changed.pointer_mut(field).context("Missing worker fact")? = replacement;
        assert!(check(&changed).is_err(), "{field}");
    }
    for version in [
        "1.2.3",
        "ng-gateway 1.2.30",
        "ng-gateway v1.2.3",
        "ng-gateway 1.2.3+later",
    ] {
        let mut changed = valid.clone();
        changed["binary_version"] = json!(version);
        assert!(check(&changed).is_err(), "{version}");
    }
    for (key, invalid) in [
        ("container", json!("e".repeat(64))),
        ("database", json!([12, 35])),
        ("index_sha256", json!("e".repeat(64))),
        ("configuration_sha256", json!("c".repeat(64))),
        ("exit_code", json!(-9)),
        ("ready", json!(503)),
        ("role", json!("installed")),
    ] {
        let mut replacement = valid.clone();
        replacement["sessions"][1][key] = invalid;
        assert!(check(&replacement).is_err(), "{key}");
    }
    let mut missing = valid;
    missing["sessions"]
        .as_array_mut()
        .context("No sessions")?
        .pop();
    assert!(check(&missing).is_err());
    Ok(())
}

fn runtime(indexed: bool) -> AnyhowResult<Package> {
    let sha = |v: &str| hex::encode(Sha256::digest(v.as_bytes()));
    let id = |v: &str| format!("sha256:{}", sha(v));
    let layers = [id("layer-a"), id("layer-b")];
    let diffs = [id("uncompressed-a"), id("uncompressed-b")];
    let config =
        json!({"os":"linux","architecture":"arm64","rootfs":{"type":"layers","diff_ids":diffs},
        "config":{"WorkingDir":"/app","Cmd":["./ng-gateway-bin"],"Labels":{"org.opencontainers.image.version":"1.2.3"}}})
        .to_string();
    let manifest=json!({"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json",
        "config":{"mediaType":"application/vnd.oci.image.config.v1+json","digest":id(&config),"size":config.len()},
        "layers":layers.iter().map(|key|json!({"mediaType":"application/vnd.oci.image.layer.v1.tar+gzip","digest":key,"size":7})).collect::<Vec<_>>()}).to_string();
    let index=indexed.then(||json!({"schemaVersion":2,"mediaType":"application/vnd.oci.image.index.v1+json",
        "manifests":[{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":id(&manifest),"size":manifest.len(),
        "platform":{"os":"linux","architecture":"arm64"}}]}).to_string());
    let top = id(index.as_deref().unwrap_or(&manifest));
    let meta =
        json!({"containerimage.digest":top,"containerimage.config.digest":id(&config)}).to_string();
    let detail = json!({"index":top,"manifest":id(&manifest),"configuration":id(&config),
        "layers":layers,"platform":"linux/arm64","loaded":id(&config),
        "inspection":{"Id":id(&config),"Architecture":"arm64","Os":"linux","RootFS":{"Type":"layers","Layers":diffs}},
        "originals":{"index":index,"manifest":manifest,"config":config,"metadata":meta},
        "buildx_sha256":sha("engine"),"metadata_sha256":sha(&meta),"ui_tree":sha("ui"),"startup":{}});
    Ok(serde_json::from_value(
        json!({"format":"runtime","filename":"ng-gateway-1.2.3-linux-arm64.oci.tar","sha256":sha("archive"),"bytes":1,
        "payload":{"files":{},"build_manifest":"","schema_probe":SchemaProbe::example(&sha("gateway"),Target::LinuxArm)},"validation":detail}),
    )?)
}

#[test]
fn product_changes_with_physical_payload_or_platform_but_not_probe_output() -> AnyhowResult<()> {
    let mut package = runtime(true)?;
    let ui = "a".repeat(64);
    let product = package.product(Target::LinuxArm, &ui)?;
    package.validation = Value::Null;
    assert_eq!(product, package.product(Target::LinuxArm, &ui)?);
    assert_ne!(product, package.product(Target::LinuxIntel, &ui)?);
    assert_ne!(product, package.product(Target::LinuxArm, &"b".repeat(64))?);
    package.payload.build_manifest.push(' ');
    assert_ne!(product, package.product(Target::LinuxArm, &ui)?);
    package.payload.build_manifest.pop();
    package.sha256 = "d".repeat(64);
    assert_ne!(product, package.product(Target::LinuxArm, &ui)?);
    Ok(())
}

#[test]
fn runtime_requires_the_original_descriptor_chain_and_docker_readback() -> AnyhowResult<()> {
    let version = "1.2.3".parse()?;
    let other = format!("sha256:{}", "b".repeat(64));
    let mut accepted = Vec::new();
    for indexed in [false, true] {
        let mut package = runtime(indexed)?;
        verify_runtime(&package, Target::LinuxArm, &version)?;
        assert!(verify_runtime(&package, Target::LinuxIntel, &version).is_err());
        assert!(verify_runtime(&package, Target::LinuxArm, &"1.2.4".parse()?).is_err());
        let original = package.validation.clone();
        for case in [
            "both",
            "layers",
            "reorder",
            "diff",
            "wrong machine",
            "raw",
            "root",
            "metadata",
            "wrong type",
        ] {
            package.validation = original.clone();
            let row = &mut package.validation;
            match case {
                "both" => {
                    row["configuration"] = json!(other);
                    row["loaded"] = json!(other);
                }
                "layers" => row["layers"][0] = json!(other),
                "reorder" => row["layers"]
                    .as_array_mut()
                    .context("Missing layers")?
                    .reverse(),
                "diff" => row["inspection"]["RootFS"]["Layers"][0] = json!(other),
                "wrong machine" => row["inspection"]["Architecture"] = json!("amd64"),
                "raw" => row["originals"]["config"] = json!("{}"),
                "root" => row["index"] = json!(other),
                "metadata" => row["metadata_sha256"] = json!("9".repeat(64)),
                "wrong type" => row["inspection"]["RootFS"]["Type"] = json!("base"),
                _ => anyhow::bail!("Unknown OCI variation"),
            }
            if verify_runtime(&package, Target::LinuxArm, &version).is_ok() {
                accepted.push((case, indexed));
            }
        }
    }
    assert!(accepted.is_empty(), "unbound runtime {accepted:?}");
    Ok(())
}
