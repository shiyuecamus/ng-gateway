//! Keep physical counter limits and process generations separate in the five observations.
use super::Observation;
use anyhow::{Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

fn usage(used: u64, limit: u64) -> Value {
    json!({"used":used.to_string(),"peak":used.to_string(),"limit":limit.to_string(),
        "available":(limit-used).to_string()})
}

fn sample() -> Value {
    let first = Uuid::new_v4();
    let native = Uuid::new_v4();
    let http = Uuid::new_v4();
    let phase = |restart: bool, images, bytes, requests, refused| {
        json!({
            "lifecycle":{"live":true,"management_ready":true,"persistence_ready":true,
                "managed_bytes_limit":"67108864","managed_bytes_used":"13",
                "runtime_bytes_limit":"4096","runtime_bytes_used":"2048",
                "run_id":if restart {Uuid::new_v4()} else {first},
                "previous_run":if restart {json!({"run_id":first,"outcome":"clean"})} else {Value::Null}},
            "native":{"ownerId":if restart {Uuid::new_v4()} else {native},"accepting":true,
                "pluginWorkerThreads":1,"pluginMaxBlockingThreads":2,"bytes":usage(bytes,1024),
                "images":usage(images,2),"runtimes":usage(u64::from(images>0),1),
                "refusedRuntimes":refused},
            "http":{"ownerId":if restart {Uuid::new_v4()} else {http},"requests":usage(requests,4)},
            "rss":{"bytes":"500"}
        })
    };
    let old = "a".repeat(64);
    let new = "b".repeat(64);
    json!({
        "managed_mib":64,"old_role":"driver","next_role":"plugin","old_image":old,"next_image":new,
        "sizes":{"driver":100,"plugin":200},"pending_upload_bytes":{"driver":1,"plugin":10},
        "registered":{"id":1,"sha256":new,"path":format!("./plugins/custom/{}.so",Uuid::new_v4())},
        "initial":phase(false,0,0,0,"0"),"retained":phase(false,1,100,0,"0"),
        "overlap":phase(false,1,100,2,"0"),"blocked":phase(false,2,300,0,"1"),
        "capacity_refusal":{"status":503,"body":{"error":"Service Unavailable",
            "message":"all 1 plugin runtime slots are bound; restart with a larger runtime profile"}},
        "after_restart":phase(true,1,200,0,"0"),
        "terminal":{"products":{"host":"f".repeat(64),"image":old,"thingsboard":new},
            "configuration_sha256":"c".repeat(64),"peer_sha256":"e".repeat(64),
            "managed_mib":64,"database_inode":1,"database_device":0,"processes":{}}
    })
}

#[test]
fn quota_and_restart_must_match_the_same_retained_installation() -> AnyhowResult<()> {
    let review = |input: &Value| Observation::deserialize(input)?.verify();
    let mut original = sample();
    original["retained"]["lifecycle"]["unrelated_api_extension"] = json!(false);
    review(&original)?;
    let prior = &original["initial"]["lifecycle"]["run_id"];
    let next = &original["after_restart"]["lifecycle"]["run_id"];
    for (pointer, value) in [
        ("/registered/path", json!("./drivers/custom/image.so")),
        ("/retained/lifecycle/run_id", next.clone()),
        ("/after_restart/lifecycle/run_id", prior.clone()),
        ("/after_restart/lifecycle/previous_run/run_id", next.clone()),
        ("/after_restart/lifecycle/previous_run", Value::Null),
        ("/retained/native/bytes/available", json!("5")),
        ("/overlap/http/requests", usage(1, 4)),
        ("/blocked/native/refusedRuntimes", json!(1)),
        (
            "/blocked/native/refusedRuntimes",
            json!("18446744073709551616"),
        ),
        ("/blocked/lifecycle/managed_bytes_used", json!("-1")),
        ("/initial/lifecycle/runtime_bytes_used", json!("04096")),
        ("/initial/lifecycle/managed_bytes_used", json!("67108865")),
        ("/initial/rss/bytes", Value::Null),
        ("/capacity_refusal/status", json!(500)),
        (
            "/capacity_refusal/body/message",
            json!("wrong plugin runtime slots are bound; restart"),
        ),
        ("/next_image", original["old_image"].clone()),
        ("/sizes/driver", json!(u64::MAX)),
        ("/pending_upload_bytes/plugin", json!(201)),
    ] {
        let mut changed = original.clone();
        *changed
            .pointer_mut(pointer)
            .context("Test observation missing")? = value;
        assert!(review(&changed).is_err(), "{pointer}");
    }
    let mut missing = original.clone();
    for pointer in [
        "/blocked/lifecycle",
        "/after_restart/lifecycle/previous_run",
    ] {
        missing
            .pointer_mut(pointer)
            .and_then(Value::as_object_mut)
            .context("No lifecycle")?
            .remove("run_id");
    }
    assert!(review(&missing).is_err());
    original["extra"] = json!(true);
    assert!(review(&original).is_err());
    Ok(())
}
