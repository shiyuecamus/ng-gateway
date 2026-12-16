//! A complete control-window report cannot be assembled by repeating one successful cell.
use super::{Image, Timeline, Windows};
use crate::verify::evidence::Fingerprint;
use anyhow::Result as AnyhowResult;
use serde::Deserialize;
use serde_json::{json, Value};

fn build(size: u8) -> Value {
    json!({"window":size,"commit":"a13961110b8238d2d8ea577c1fb7592ba3017ad8",
        "source_archive_sha256":"a".repeat(64),"library_sha256":format!("{size:064x}"),
        "hal_sha256":"b".repeat(64),"header_sha256":format!("{size:064x}"),
        "steps":[],"fixtures":{"control_peer_driver.c":"c".repeat(64)},"tls":null,"programs":{"control_peer_driver":format!("{size:064x}")}})
}

fn windows(record: &Value, program: &Value, original: &Value) -> AnyhowResult<()> {
    let results = Windows::deserialize(record)?;
    results.verify(
        Fingerprint::try_from(program)?,
        &Image::deserialize(original)?,
        &mut Timeline::default(),
    )
}

#[test]
fn slots_editions_and_service_outputs_are_independent_obligations() -> AnyhowResult<()> {
    let program = json!("e".repeat(64));
    let mut cells = Vec::new();
    for size in [1, 2] {
        for edition in ["ed1", "ed2", "ed21"] {
            for test in [
                "tests::reference_peer_window_matrix_poll_never_sends_past_the_negotiated_window",
                "tests::reference_peer_window_matrix_rcb_health_respects_the_last_control_slot",
            ] {
                let id = cells.len() + 1;
                let sha = format!("{id:064x}");
                cells.push(json!({"window":size,"edition":edition,
                    "case":{"test":test,"artifact_sha256":program,"state":"PASSED","exit_code":0,
                    "stdout_sha256":sha,"terminal_sha256":sha,"monotonic_ns":{"start":id*10+2,"end":id*10+3}},
                    "servers":[{"binding":"NG_IEC61850_OPERATE_MANY_PEER_ADDR","pid":id+50,"port":44000+id,
                    "terminal":{"exit_code":0,"external_signal":null,"termination_signal":null,"environment_stop":null,
                        "runner_error":null,"cleanup_error":null,"unretired_group_members_after_leader_exit":[],"term_sent":true,"kill_sent":false},
                    "program":"control_peer_driver","arguments":["server-operate-many",edition,(44000+id).to_string()],
                    "image_sha256":format!("{size:064x}"),"events":[],"terminal_sha256":format!("{:064x}",100 + id),"monotonic_ns":{"start":id*10,"end":id*10+9},"stdout_sha256":sha,"stderr_sha256":sha}]}));
            }
        }
    }
    let original = build(5);
    let complete = json!({"cases":cells,"builds":[build(1),build(2)]});
    windows(&complete, &program, &original)?;
    for (path, replacement) in [
        (
            "/cases/0/servers/0",
            complete["cases"][1]["servers"][0].clone(),
        ),
        (
            "/cases/0/case/terminal_sha256",
            complete["cases"][1]["case"]["terminal_sha256"].clone(),
        ),
        ("/cases/0/case/monotonic_ns/end", json!(21)),
        ("/cases/0", complete["cases"][1].clone()),
        ("/cases/2/servers/0/arguments/1", json!("ed1")),
        ("/cases/3/servers/0/terminal/kill_sent", json!(true)),
        ("/cases/4/window", json!(5)),
        ("/cases/1/case/state", json!("FAILED")),
        (
            "/cases/0/servers/0/image_sha256",
            json!(format!("{:064x}", 5)),
        ),
        ("/builds/0", original.clone()),
        (
            "/builds/1/header_sha256",
            complete["builds"][0]["header_sha256"].clone(),
        ),
    ] {
        let mut data = complete.clone();
        *data
            .pointer_mut(path)
            .expect("registered test evidence member") = replacement;
        assert!(windows(&data, &program, &original).is_err(), "{path}");
    }
    let mut switched = complete.clone();
    switched["cases"][0]["servers"] = complete["cases"][1]["servers"].clone();
    switched["cases"][1]["servers"] = complete["cases"][0]["servers"].clone();
    let wrong = windows(&switched, &program, &original).expect_err("Crossed processes");
    assert!(wrong.to_string().contains("lifetime"));
    let mut absent = complete.clone();
    absent["cases"][0]
        .as_object_mut()
        .expect("case")
        .remove("window");
    assert!(windows(&absent, &program, &original).is_err());
    let mut removed = complete;
    removed["cases"]
        .as_array_mut()
        .expect("complete list")
        .remove(6);
    assert!(windows(&removed, &program, &original).is_err());
    Ok(())
}
