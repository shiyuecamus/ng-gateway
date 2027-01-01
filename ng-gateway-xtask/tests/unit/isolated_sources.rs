//! Equal counts and identical child bytes are legal only with independent hosts.
use super::{Environment, Origin};
use anyhow::Result as AnyhowResult;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn original(v: &Value, newline: bool) -> AnyhowResult<String> {
    let mut recorded = serde_json::to_vec(v)?;
    if newline {
        recorded.push(b'\n');
    }
    Ok(hex::encode(Sha256::digest(recorded)))
}

fn bind(row: &mut Value) -> AnyhowResult<()> {
    let mut observation = row.clone();
    let object = observation
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("Missing observed body"))?;
    object.remove("station");
    object.remove("origin");
    row["origin"]["core_sha256"] = json!(original(&row["core"], false)?);
    row["origin"]["observed_sha256"] = json!(original(&observation, true)?);
    row["origin"]["station_sha256"] = json!(original(&row["station"], true)?);
    Ok(())
}

fn inputs(mode: Environment) -> AnyhowResult<Value> {
    let (core, station, image) = match mode {
        Environment::Plain => ("1", "2", "a"),
        Environment::Control => ("3", "4", "b"),
    };
    let role = mode.name();
    let verifier = "8".repeat(64);
    let instance = |name: &str, suffix: &str, user: &str| {
        json!({
        "container":name.repeat(64),"hostname":name.repeat(12),"label":format!("67-2-{role}{suffix}"),
        "network":"none","user":user,"status":"exited","oom_killed":false,"exit_code":0,"image":format!("sha256:{}",image.repeat(64))})
    };
    let trace = |phase: &str, owner: &str| {
        json!({"phase":phase,"environment":mode,"instance":owner.repeat(12),
        "observer_sha256":verifier,"traces":1,"processes":1,"attempts":1,"completed":1,
        "interpreter_attempts":0,"interpreter_execs":0,"inspected":1,"programs":{"example":1},"iec_worker":null,
        "original_sha256":"7".repeat(64),"links_sha256":"6".repeat(64),"images_sha256":"5".repeat(64)})
    };
    let mut row = json!({"environment":mode,"bootstrap":trace("bootstrap",core),
        "execution":trace("execution",core),"probe":trace("probe",core),
        "core":{"verifier_sha256":verifier,"commands":{"regressions":{"behavior":{"observations":{"compiler_sha256":"c".repeat(64)}}}}},
        "station":{"environment":mode,"selection":{"verifier":verifier},"trace":trace("station",station)},
        "origin":{"verifier_sha256":verifier,"core":instance(core,"","verifier"),"station":instance(station,"-station","0:0")}});
    bind(&mut row)?;
    Ok(row)
}

#[test]
fn a_trace_belongs_to_its_actual_host_even_if_a_second_guest_prints_the_same_bytes(
) -> AnyhowResult<()> {
    let plain = inputs(Environment::Plain)?;
    let control = inputs(Environment::Control)?;
    let first = Origin::deserialize(&plain["origin"])?;
    first.verify(&plain, Environment::Plain, "67", "2")?;
    let check = |sample: &Value| -> AnyhowResult<()> {
        let other = Origin::deserialize(&sample["origin"])?;
        other.verify(sample, Environment::Control, "67", "2")?;
        first.independent(&other)
    };
    check(&control)?;
    assert!(first.independent(&first).is_err());
    for changed in [
        "bootstrap",
        "execution",
        "probe",
        "station",
        "trace",
        "owner",
        "observer",
        "label",
        "attempt",
        "state",
        "network",
        "image",
        "phase",
        "unknown field",
        "missing attempts",
        "wrong process count type",
    ] {
        let mut row = control.clone();
        match changed {
            "bootstrap" | "execution" | "probe" => row[changed] = plain[changed].clone(),
            "station" => {
                row["station"] = plain["station"].clone();
                row["station"]["environment"] = json!("control");
            }
            "trace" => row["station"]["trace"] = plain["station"]["trace"].clone(),
            "owner" => row["execution"]["instance"] = row["origin"]["station"]["hostname"].clone(),
            "observer" => row["bootstrap"]["observer_sha256"] = json!("2".repeat(64)),
            "label" => row["origin"]["station"]["label"] = json!("67-2-plain-station"),
            "attempt" => row["origin"]["core"]["label"] = json!("67-1-control"),
            "state" => row["origin"]["core"]["exit_code"] = json!(1),
            "network" => row["origin"]["core"]["network"] = json!("bridge"),
            "image" => row["origin"]["core"]["image"] = plain["origin"]["core"]["image"].clone(),
            "phase" => row["bootstrap"] = row["execution"].clone(),
            "unknown field" => row["execution"]["foreign"] = json!(false),
            "missing attempts" => {
                row["execution"]
                    .as_object_mut()
                    .expect("trace")
                    .remove("attempts");
            }
            "wrong process count type" => row["execution"]["processes"] = json!("1"),
            _ => anyhow::bail!("Unknown substitution"),
        }
        bind(&mut row)?;
        assert!(check(&row).is_err(), "{changed}");
    }
    let mut row = control;
    row["core"]["commands"]["regressions"]["behavior"]["observations"]["compiler_sha256"] =
        json!("f".repeat(64));
    assert!(check(&row).is_err());
    row["origin"]["observed_sha256"] = json!(original(&json!({"replacement":"consumer"}), true)?);
    assert!(check(&row).is_err());
    Ok(())
}
