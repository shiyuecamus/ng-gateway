//! R042 exercises all original business, budget and per-platform rejection paths.
use super::Qualification;
use anyhow::{Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};

const HEADER: &str = "#define NG_STATUS_RESOURCE_LIMIT 3\n#define NG_STATUS_RESOURCE_RETIRED 4\n";

fn hash(n: usize) -> String {
    format!("{n:064x}")
}

fn example() -> Value {
    let mut builds = json!({});
    let mut runs = Vec::new();
    for (ordinal, arch) in ["amd64", "arm64"].into_iter().enumerate() {
        let mut owners = json!({});
        let host = ordinal * 100 + 1;
        for (i, name) in ["budget", "southward", "northward"].into_iter().enumerate() {
            owners[name] = json!({"module_sha256":hash(host+i+1),"lock_sha256":hash(9),"staged":true,
                     "inputs":{"release":{},"compiled":{}},"serde":{"version":"1.0.0","source":"registry","checksum":hash(8)},
                     "compiler":{"reference":"rust","index":hash(1),"manifest":hash(2),"config":hash(3),"rust":"1.0.0",
                         "engine":"aarch64","execution":"native","buildx_sha256":hash(4)},
                     "artifact":{"reason":"compiler-artifact","package_id":name,"manifest_path":"/source/Cargo.toml",
                         "target":{"name":name,"src_path":"/source/src/lib.rs","kind":["cdylib"],"crate_types":["cdylib"]},
                         "profile":{"test":false,"debug_assertions":false},"fresh":false,"filenames":[]},
                     "cargo_lock":"","cargo_events_sha256":hash(2),"machine":arch,"toolchain":"test","empty_cache":true,"commands":[]});
        }
        owners["southward"]["admission"] = json!("independent admission");
        owners["southward"]["admission_sha256"] = json!(hash(host + 30));
        owners["budget"]["budget"] = json!({"source_sha256":hash(7),"header_sha256":hash(8),"host_sha256":hash(host+40),
            "trace":{"observed":2169,"charged":2169,"released":2169,"retained":1,"dropped":1,"limited":3,"retired":4,
            "exact_limit":2169,"exact_observed":2169,"exact_charged":2169,"exact_released":2169,
            "short_limit":2168,"short_status":3,"short_charged":64,"short_released":64}});
        owners["budget"]["callback"] = json!(owners["budget"]["budget"]["trace"].to_string());
        let deliveries=[(0,1,11),(13,2,542),(0,1,542)].into_iter().enumerate().map(|(i,(before,matched,value))| {
            let owner=host+usize::from(i==2);
            json!({"app":6,"owner":format!("15a4bd2d-4766-446c-b757-{owner:012}"),"revision":1,"before":before,
            "after":before+12,"matched":matched,"value":value,"subscription_sha256":hash(i+1)})
        }).collect::<Vec<_>>();
        runs.push(json!({"deliveries":deliveries,"platform":format!("linux/{arch}"),"image_config":format!("sha256:{}",hash(host+9)),
            "init_run_id":hash(host+12),"prior_database_sha256":hash(host+13),"broker_confirmations":37,
            "peer_process":{"exit_code":-15,"termination_signal":15,"external_signal":null,"term_sent":true,"kill_sent":false,
                "environment_stop":null,"runner_error":null,"cleanup_error":null,"unretired_group_members_after_leader_exit":[]},
            "host_sha256":hash(host+5),"host_run_id":hash(host),"rollback_run_id":hash(host+6),"installation_sha256":hash(host+7),
            "installed":{"southward":owners["southward"]["module_sha256"],"northward":owners["northward"]["module_sha256"]},
            "samples":[1,2,1],"physical_writes":1,"broker_acknowledged":true,"driver_duplicate_refused":true,
            "driver_reference_observed":true,"same_sqlite":true,"operation_id":format!("96c9f1d9-88d6-4021-b26a-{host:012}"),
            "same_operation_on_replay":true,"restore_matched_installation":true}));
        builds[arch] = owners;
    }
    json!({"builds":builds,"runs":runs,"staged":true})
}

fn verify(source: &Value) -> AnyhowResult<()> {
    Qualification::deserialize(source)?.verify(HEADER, &hash(8), &hash(7))
}

#[test]
fn both_platforms_require_independent_builds_and_their_own_journey() -> AnyhowResult<()> {
    let source = example();
    verify(&source)?;
    for (attr, value) in [
        ("samples", json!([1, 0, 1])),
        ("physical_writes", json!(2)),
        ("broker_confirmations", json!(35)),
        ("peer_process", json!({"exit_code":0})),
        ("broker_acknowledged", json!(false)),
        ("same_sqlite", json!(false)),
        ("same_operation_on_replay", json!(false)),
        ("restore_matched_installation", json!(false)),
        ("platform", json!("linux/arm64")),
    ] {
        let mut altered = source.clone();
        altered["runs"][0][attr] = value;
        assert!(verify(&altered).is_err(), "{attr}");
    }
    for (step, key, value) in [
        (0, "after", json!(0)),
        (1, "before", json!(5)),
        (1, "value", json!(11)),
        (1, "matched", json!(0)),
        (1, "revision", json!(3)),
        (2, "app", json!(9)),
        (
            2,
            "owner",
            source["runs"][0]["deliveries"][0]["owner"].clone(),
        ),
    ] {
        let mut wrong = source.clone();
        wrong["runs"][0]["deliveries"][step][key] = value;
        assert!(verify(&wrong).is_err(), "Invalid {step} {key}");
    }
    for (role, field, value) in [
        ("budget", "error", json!("link failed")),
        ("northward", "budget", Value::Null),
        ("southward", "callback", json!("foreign host")),
        ("northward", "admission_sha256", json!(hash(31))),
    ] {
        let mut invalid = source.clone();
        invalid["builds"]["amd64"][role][field] = value;
        assert!(verify(&invalid).is_err(), "Unexpected {role}/{field}");
    }
    let mut missing = source.clone();
    missing["builds"]["arm64"]
        .as_object_mut()
        .context("Missing platform")?
        .remove("budget");
    assert!(verify(&missing).is_err_and(|e| e.to_string().contains("three SDK consumers")));
    let mut leaked = source.clone();
    leaked["builds"]["amd64"]["budget"]["budget"]["trace"]["released"] = json!(2168);
    assert!(verify(&leaked).is_err_and(|e| e.to_string().contains("recover")));
    let mut admission = source.clone();
    admission["builds"]["amd64"]["southward"]
        .as_object_mut()
        .context("Missing fixture")?
        .remove("admission_sha256");
    assert!(verify(&admission).is_err_and(|e| e.to_string().contains("plan boundary")));
    let mut substitution = source.clone();
    substitution["builds"]["amd64"]["northward"]["module_sha256"] = json!(hash(99));
    assert!(verify(&substitution).is_err_and(|e| e.to_string().contains("differs")));
    for key in [
        "host_run_id",
        "rollback_run_id",
        "init_run_id",
        "installation_sha256",
        "image_config",
        "operation_id",
    ] {
        let mut borrowed = source.clone();
        borrowed["runs"][1][key] = source["runs"][0][key].clone();
        assert!(verify(&borrowed).is_err(), "Reused {key}");
    }
    Ok(())
}
