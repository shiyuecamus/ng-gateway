//! A standalone delivery job and the combined system invocation consume the same two peer roles.
use super::{
    digest, fingerprint, modbus, preparation, Audience, Protocol, Record, References, Target,
};
use anyhow::Result as AnyhowResult;
use clap::ValueEnum;
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[test]
fn delivery_projects_two_programs_only_after_authenticating_the_whole_publication(
) -> AnyhowResult<()> {
    let stage = tempfile::tempdir()?;
    let target = Target::host()?.triple();
    let verifier = "7".repeat(64);
    let mut evidence = BTreeMap::new();
    for (i, &role) in Protocol::value_variants().iter().enumerate() {
        let files = role
            .members(Target::host()?)
            .iter()
            .enumerate()
            .map(|(n, key)| (key.clone(), format!("{:064x}", 32 * i + n)))
            .collect::<BTreeMap<_, _>>();
        evidence.insert(
            role,
            json!({"receipt_sha256":format!("{i:064x}"),"files":files}),
        );
    }
    let published = preparation(target, &verifier, &evidence);
    let expected = fingerprint(&published)?;
    let mut consumer = References {
        root: stage.path().into(),
        directory: stage.path().into(),
        expected,
        verifier,
        evidence,
        audience: Audience::Delivery,
    };
    let projected = consumer.projection()?;
    assert_ne!(fingerprint(&projected)?, consumer.expected);
    super::inspect_index(Audience::Delivery, &projected, &consumer.verifier)?;
    assert!(consumer.report().is_err());
    assert!(super::inspect_report(
        stage.path(),
        Audience::Delivery,
        &projected,
        &consumer.verifier
    )
    .is_err());
    assert_eq!(
        projected["prepared"].as_object().map(|items| items.len()),
        Some(2)
    );
    assert!(consumer.claim(Protocol::Dnp3).is_err());
    consumer.evidence.remove(&Protocol::S7);
    assert!(consumer.projection().is_err());
    consumer
        .evidence
        .retain(|key, _| Protocol::for_audience(Audience::Delivery).contains(key));
    assert!(consumer.projection().is_err());
    consumer.expected = fingerprint(&projected)?;
    assert_eq!(consumer.projection()?, projected);
    consumer.audience = Audience::Collection;
    assert!(consumer.projection().is_err());
    Ok(())
}

fn measured(argv: Value, stem: &str, shutdown: bool) -> Value {
    let sha = "2".repeat(64);
    json!({"argv":argv,"at_utc":"2026-01-01T01:20:33Z","cwd":"/builder/src",
        "state":if shutdown {"FAILED"} else {"PASSED"},
        "elapsed_seconds":1.0,"monotonic_ns":{"start":0,"end":1_000_000_000},
        "exit_code":if shutdown {-15} else {0}, "external_signal":null,
        "termination_signal":shutdown.then_some(15),"environment_stop":null,
        "runner_error":null,"cleanup_error":null,"unretired_group_members_after_leader_exit":[],
        "term_sent":shutdown,"kill_sent":false,"minimum_free_bytes":null,"free_bytes_at_start":null,
        "log":{"path":format!("/builder/steps/{stem}.stdout"),"bytes":8,"sha256":sha},
        "stderr":{"path":format!("/builder/steps/{stem}.stderr"),"bytes":8,"sha256":sha}})
}

/// Two Modbus programs share a library and must keep distinct input owners.
#[test]
fn a_new_outer_receipt_does_not_authorize_a_different_reference_or_startup() -> AnyhowResult<()> {
    let root = crate::workspace_root()?;
    let target = Target::host()?;
    let verifier = "a".repeat(64);
    let mut build = json!({"programs":{},"version":"3.2.0","compiler":"test cc",
        "source":"https://github.com/stephane/libmodbus/releases/download/v3.2.0/libmodbus-3.2.0.tar.gz",
        "archive_sha256":"72239f319b9b8483e3d393c5a60865d734fcff18a8abbb2486e389834a2f6ef1",
        "library_sha256":"8".repeat(64),
        "license_sha256":"dc626520dcd53a22f727af3ee42c770e56c97a64fe3adb063799d8ab032fe551"});
    let mut steps = Vec::new();
    let mut step = |name: &str, args: Value| {
        let mut result = measured(args, &format!("{}-{name}", steps.len()), false);
        result["name"] = json!(name);
        steps.push(result);
    };
    step("download", json!(["/usr/bin/curl", build["source"]]));
    step("configure", json!(["/work/configure", "--enable-static"]));
    step("compile-library", json!(["/usr/bin/make", "-j", "1"]));
    step("cc-version", json!(["/usr/bin/cc", "--version"]));
    let mut files = BTreeMap::new();
    for (name, fixture, sha) in [
        (
            "libmodbus-3.2.0-peer",
            "ng-gateway-xtask/tests/fixtures/peers/modbus_tcp.c",
            "3".repeat(64),
        ),
        (
            "modbus-driver-peer",
            "ng-gateway-southward/modbus/tests/fixtures/reference_peer.c",
            "4".repeat(64),
        ),
    ] {
        let executable = format!("/builder/staging/{name}");
        step(
            "compile-application",
            json!([
                "/usr/bin/cc",
                format!("/builder/src/{fixture}"),
                "-o",
                executable
            ]),
        );
        build["programs"][name] = json!({"sha256":sha,"fixture":fixture,
            "fixture_sha256":digest(&root.join(fixture))?,
            "startup":{"library":"3.2.0","port":51037,"termination":measured(json!([executable]),"ready",true)}});
        files.insert(name.to_owned(), sha);
    }
    build["steps"] = Value::Array(steps);
    let record = Record {
        schema_version: 1,
        protocol: Protocol::Modbus,
        target: target.triple().to_owned(),
        verifier_sha256: verifier.clone(),
        files,
        build,
    };
    record.review(Protocol::Modbus, &root, target, &verifier)?;
    let bytes = serde_json::to_vec(&record)?;
    for change in [
        "fixture",
        "startup",
        "signal",
        "source",
        "empty",
        "kill",
        "wrong program",
        "version",
        "missing link",
    ] {
        let mut altered: Record = serde_json::from_slice(&bytes)?;
        let evidence = &mut altered.build;
        let app = &mut evidence["programs"][modbus::DRIVER];
        match change {
            "fixture" => {
                app["fixture"] = json!("Cargo.lock");
                app["fixture_sha256"] = json!(digest(&root.join("Cargo.lock"))?);
            }
            "startup" => app["startup"] = Value::Null,
            "signal" => app["startup"]["termination"]["termination_signal"] = Value::Null,
            "source" => evidence["source"] = json!("file:///other-release"),
            "empty" => evidence["steps"] = json!([]),
            "kill" => evidence["steps"][1]["kill_sent"] = json!(true),
            "wrong program" => {
                app["startup"]["termination"]["argv"][0] =
                    json!("/builder/staging/libmodbus-3.2.0-peer")
            }
            "version" => evidence["version"] = json!("3.2.01"),
            "missing link" => evidence["steps"][5]["argv"] = evidence["steps"][4]["argv"].clone(),
            _ => anyhow::bail!("Unregistered scenario"),
        }
        let fresh: Record = serde_json::from_slice(&serde_json::to_vec(&altered)?)?;
        assert!(
            fresh
                .review(Protocol::Modbus, &root, target, &verifier)
                .is_err(),
            "{change}"
        );
    }
    Ok(())
}
