//! Different test IDs with the same role and mode cannot cover a missing independent journey.
use super::{
    mc, meters, mms,
    opcua::{self, Readbacks, Stage},
    required, Audience, Child, Freshness, Inputs, Probe, Reference,
};
use crate::{
    package::native::Target,
    verify::{abi::digest, peers::runtime::Selection},
};
use anyhow::{Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;

#[test]
fn missing_or_substituted_registered_service_is_not_a_complete_role_set() -> AnyhowResult<()> {
    let mut windows = json!({
        "one":{"file":"opcua-read-window.spec.ts","title":"OPC UA readWindow retains a bounded original Read journey"},
        "two":{"file":"opcua-read-window.spec.ts","title":"OPC UA tooManyOperations retains a bounded original Read journey"}});
    let select = |rows: &Value| {
        let journeys = rows.as_object().context("Missing browser catalogue")?;
        required(Audience::Collection, journeys)
    };
    let expected = select(&windows)?;
    assert_eq!(expected.len(), 2);
    assert!(expected.contains(&("one".into(), Reference::OpcuaServer, Probe::Service)));
    windows["two"] = windows["one"].clone();
    assert!(select(&windows).is_err_and(|e| e.to_string().contains("Repeated registered")));
    let delivery = json!({"clock":{"file":"time-semantics.spec.ts","title":"native modbus keeps collection, source, state and disconnect times distinct through Core/WebSocket/UI"}});
    let rows = delivery.as_object().context("No time test")?;
    let probes = required(Audience::Delivery, rows)?;
    assert_eq!(probes.len(), 6);
    for role in [Reference::Kafka, Reference::Pulsar, Reference::OpcuaTime] {
        for phase in [Freshness::Current, Freshness::Stale] {
            assert!(probes.contains(&("clock".into(), role, Probe::Time(phase))));
        }
    }
    let mut swapped = delivery;
    swapped["clock"]["title"]=json!("native iec104 keeps collection, source, state and disconnect times distinct through Core/WebSocket/UI");
    assert!(required(
        Audience::Delivery,
        swapped.as_object().context("No time test")?
    )
    .is_err());
    Ok(())
}

/// An independently loaded service still needs its operation and retirement evidence.
#[test]
fn a_successful_service_cannot_omit_its_business_result() -> AnyhowResult<()> {
    let scratch = tempfile::tempdir()?;
    let dir = scratch.path().canonicalize()?;
    let logs = dir.join("observations");
    fs::create_dir(&logs)?;
    fs::create_dir(dir.join("recovery"))?;
    let output = logs.join("owned.stdout");
    let path = logs.join("owned.json");
    let original=b"{\"port\":61234}\n{\"profile\":\"standard2004\",\"fault\":\"normal\",\"reads\":1,\"writes\":0,\"active\":0,\"requests\":[\"6810010000000000000103901f012d16\"]}\n";
    fs::write(&output, original)?;
    let child = json!({"role":"cjt188","args":["--profile","standard2004"],"bytes":original.len()+90,"code":0,
        "journey":"read-2004","reports":["{}"],"pid":174,"signal":null,"stdoutBytes":original.len(),
        "stdoutSha256":crate::verify::abi::digest(&output)?});
    fs::write(&path, serde_json::to_vec(&child)?)?;
    let proof = super::capture(&dir)?;
    let process = Child::deserialize(&child)?;
    let replay = |body: &Value| {
        super::check_service(
            &process,
            "cjt188-kernel.spec.ts",
            "CJ/T188 standard2004 closes native collection",
            body,
            &Value::Null,
        )
    };
    let receipt = &proof["sessions"][0]["payload"];
    replay(receipt)?;
    assert!(replay(&Value::Null).is_err());
    for (key, invalid) in [
        ("reads", json!(0)),
        ("writes", json!(1)),
        ("active", json!(1)),
        ("profile", json!("standard2018")),
        ("requests", json!(["68100100000000000001031f90012d16"])),
    ] {
        let mut forged = receipt.clone();
        forged["terminal"][key] = invalid;
        assert!(replay(&forged).is_err(), "Reused {key}");
    }
    let mut changed = original.to_vec();
    changed[10] = b'0';
    fs::write(&output, &changed)?;
    assert!(super::capture(&dir).is_err());
    fs::remove_file(&output)?;
    assert!(super::capture(&dir).is_err());
    Ok(())
}

/// A present request without its continuation cannot earn a completed read.
/// An observed but unacknowledged reset remains different from a confirmed one.
#[test]
fn meter_continuations_and_control_dispositions_are_not_interchangeable() -> AnyhowResult<()> {
    let storage = tempfile::tempdir()?;
    let path = storage.path().join("meter");
    let input = r#"{"state":"ready","port":7010,"version":2007}
{"state":"read","di":256,"value":"34120000"}
{"state":"continuation","di":256,"sequence":1}
{"state":"rejected","di":4294967295,"control":17}
{"state":"write","di":256,"value":"00100000"}
{"state":"write","di":256,"value":"00150000"}
{"state":"rejected","di":4294967295,"control":20}
{"state":"clearMaximum","control":25,"dataBytes":8,"acknowledged":false,"applied":true,"fault":"silent"}
{"state":"connectionClosed","activeConnections":0}
{"state":"final","reads":1,"writes":2,"activeConnections":0,"controls":{"clearMaximum":1},"values":{"256":"00150000"}}
"#;
    let review = |row: &Value| {
        meters::read_electric(
            &[
                "--version",
                "2007",
                "--port",
                "7010",
                "--control-fault",
                "silent",
            ],
            row,
        )
    };
    fs::write(&path, input)?;
    let mut row = meters::electric(&path)?;
    review(&row)?;
    row["actions"][0][1]["acknowledged"] = json!(true);
    assert!(review(&row).is_err());
    for replaced in [
        input.replace("\"sequence\":1", "\"sequence\":0"),
        input.replace(",\"sequence\":1", ""),
        input.replace("\"state\":\"continuation\"", "\"state\":\"read\""),
        input.replace("\"state\":\"write\"", "\"state\":\"unknown\""),
        input.replace("34120000", "00150000"),
    ] {
        fs::write(&path, &replaced)?;
        assert!(
            meters::electric(&path).is_err(),
            "Changed wire evidence: {replaced}"
        );
    }
    Ok(())
}

/// Only the observed address, value and correlated response may satisfy an MC write.
#[test]
fn mc_serial_and_operation_bind_each_success_and_the_range_refusal() -> AnyhowResult<()> {
    let response = "d4003412000000ffff030002000000";
    let write = |body: &str, reply: &str, status: u16| {
        json!({"family":"4e","implementation":"virtualmelsecr",
        "command":0x1401,"subcommand":0,"status":status,"requestHex":format!("54003412000000ffff03000e00100001140000{body}"),"responseHex":reply})
    };
    let evidence = json!({"port":6789,"family":"4e","addressing":0,"words":1,"bits":1,"refused":1,"closed":1,
        "terminal":{"d100":15,"d120":0,"d121":0,"lt0":"0000000000000000","activeConnections":0},
        "writes":[write("640000a801000a00",response,0),write("640000a801000f00",response,0),
            write("0f2700a801000100","d4003412000000ffff03000b0056c000ffff030001140000",0xc056)]});
    let review = |body: &Value| {
        mc::verify(
            &["--frame", "4e", "--port", "6789"],
            "MC qL/4e native kernel",
            body,
        )
    };
    review(&evidence)?;
    for (field, replacement) in [
        (
            "/writes/0/responseHex",
            json!(response.replace("3412", "3413")),
        ),
        (
            "/writes/1/requestHex",
            evidence["writes"][0]["requestHex"].clone(),
        ),
        ("/writes/0/implementation", json!("manual-1e")),
        (
            "/writes/1/responseHex",
            json!("d4003412000000ffff03000b000000"),
        ),
        ("/writes/2/status", json!(0)),
        ("/terminal/activeConnections", json!(1)),
        ("/terminal/d100", json!(10)),
    ] {
        let mut changed = evidence.clone();
        *changed.pointer_mut(field).context("No MC fixture field")? = replacement;
        assert!(review(&changed).is_err(), "Unbound {field}");
    }
    Ok(())
}

#[test]
fn concurrent_mms_alias_scopes_need_a_distinct_invocation_in_the_same_association(
) -> AnyhowResult<()> {
    let mut session = json!({"variables":2,"queries":[
        {"scope":"vmd","variable":2,"invoke":4},{"scope":"vmd","variable":1,"invoke":5},
        {"scope":"domain","variable":1,"invoke":6},{"scope":"domain","variable":2,"invoke":7},
        {"scope":"association","variable":2,"invoke":8},{"scope":"association","variable":1,"invoke":9}]});
    mms::verify(&json!([session, session]))?;
    session["queries"][1]["invoke"] = json!(4);
    assert!(mms::verify(&json!([session])).is_err());
    session["queries"][1]["invoke"] = json!(5);
    session["queries"][1]["variable"] = json!(2);
    assert!(mms::verify(&json!([session])).is_err());
    Ok(())
}

#[test]
fn native_method_calls_require_the_original_object_typed_arguments_effects_and_outputs(
) -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("events");
    let events = r#"{"event":"ready","library":"1.1.5","namespace":2,"mode":"commissioning"}
{"event":"getEndpoints"}
{"event":"findServers"}
{"event":"browse","nodes":["ns=2;s=PumpA"]}
{"event":"readAttributes","items":[["ns=2;s=First",14],["ns=2;s=First",15],["ns=2;s=First",16],["ns=2;s=First",17],["ns=2;s=First",18],["ns=2;s=First",19],["ns=2;s=Second",14],["ns=2;s=Second",15],["ns=2;s=Second",16],["ns=2;s=Second",17],["ns=2;s=Second",18],["ns=2;s=Second",19]]}
{"event":"readValues","nodes":["ns=2;s=First","ns=2;s=Second"]}
{"event":"writeValues","nodes":["ns=2;s=First"]}
{"event":"methodRequest","object":"ns=2;s=PumpA","method":"ns=2;s=PumpA.Apply","inputs":[["Int32","53"],["Boolean","True"]]}
{"event":"methodApplied","object":"ns=2;s=PumpA","value":53}
{"event":"methodResult","status":0,"outputs":[["UInt64","9007199254740993"],["Int32","53"]]}
{"event":"methodRequest","object":"ns=2;s=PumpA","method":"ns=2;s=PumpA.Reset","inputs":[]}
{"event":"methodApplied","object":"ns=2;s=PumpA","value":0}
{"event":"methodResult","status":0,"outputs":[]}
{"event":"methodRequest","object":"ns=2;s=PumpA","method":"ns=2;s=PumpA.Apply","inputs":[["Int32","99"],["Boolean","False"]]}
{"event":"methodApplied","object":"ns=2;s=PumpA","value":0}
{"event":"methodResult","status":0,"outputs":[["UInt64","9007199254740993"],["Int32","0"]]}
{"event":"methodRequest","object":"ns=2;s=PumpA","method":"ns=2;s=PumpA.Reset","inputs":[]}
{"event":"methodApplied","object":"ns=2;s=PumpA","value":0}
{"event":"methodResult","status":0,"outputs":[]}
"#;
    let check = |stream: &str| -> AnyhowResult<()> {
        fs::write(&file, stream)?;
        opcua::verify(
            &["7780", "commissioning"],
            &json!("1.1.5"),
            &opcua::capture(&file)?,
        )
    };
    check(events)?;
    let browser = events
        .lines()
        .take_while(|line| !line.contains("PumpA.Reset"))
        .collect::<Vec<_>>()
        .join("\n")
        .replace("commissioning", "commissioningUi");
    fs::write(&file, format!("{browser}\n"))?;
    let first = opcua::capture(&file)?;
    assert!(opcua::verify(&["7780", "commissioningUi"], &json!("1.1.5"), &first).is_err());
    let withheld = r#"{"event":"methodRequest","object":"ns=2;s=PumpA","method":"ns=2;s=PumpA.Apply","inputs":[["Int32","71"],["Boolean","True"]]}
{"event":"methodApplied","object":"ns=2;s=PumpA","value":71}
{"event":"methodResult","status":0,"outputs":[["UInt64","9007199254740993"],["Int32","71"]]}
{"event":"withheldCallResponse","request":41,"status":0}
"#;
    for changed in [
        withheld.replace(r#""request":41"#, r#""request":0"#),
        withheld.replace(r#""status":0"#, r#""status":1"#),
        withheld.replace("PumpA.Apply", "PumpB.Apply"),
        withheld.replace("9007199254740993", "9007199254740992"),
        format!("{withheld}{withheld}"),
    ] {
        fs::write(&file, format!("{browser}\n{changed}"))?;
        let altered = opcua::capture(&file)?;
        assert!(opcua::verify(&["7780", "commissioningUi"], &json!("1.1.5"), &altered).is_err());
    }
    fs::write(&file, format!("{browser}\n{withheld}"))?;
    let snapshot = opcua::capture(&file)?;
    opcua::verify(&["7780", "commissioningUi"], &json!("1.1.5"), &snapshot)?;
    assert!(opcua::verify(&["7780", "commissioning"], &json!("1.1.5"), &snapshot).is_err());
    for changed in [
        events.replace(r#"["ns=2;s=First",15]"#, r#"["ns=2;s=First",14]"#),
        events.replace(r#"["ns=2;s=Second",18]"#, r#"["ns=2;s=Second",13]"#),
        events.replace("findServers", "getEndpoints"),
        events.replace("getEndpoints", "findServers"),
        events.replace("PumpA.Apply", "PumpB.Apply"),
        events.replace("False", "True"),
        events.replace("99", "98"),
        events.replace("9007199254740993", "9007199254740992"),
        events.replace("Int32", "UInt32"),
        events.replace(
            r#"["Int32","53"],["Boolean","True"]"#,
            r#"["Boolean","True"],["Int32","53"]"#,
        ),
        events.replace(r#""value":53"#, r#""value":52"#),
        events
            .lines()
            .filter(|line| !line.contains("methodApplied"))
            .map(|line| format!("{line}\n"))
            .collect::<String>(),
        format!(
            "{events}{}\n",
            events
                .lines()
                .find(|line| line.contains("methodRequest"))
                .context("missing method")?
        ),
    ] {
        assert!(
            check(&changed).is_err(),
            "Corrupt or repeated execution was accepted"
        );
    }
    Ok(())
}

#[test]
fn the_stock_malformed_ack_cannot_be_replaced_with_a_success_or_an_empty_request(
) -> AnyhowResult<()> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("events");
    let response = r#"{"event":"ready","library":"1.1.5","namespace":2,"mode":"malformedAckResults"}
{"event":"createItems","nodes":["ns=2;s=First","ns=2;s=Second"]}
{"event":"createdItems","statuses":[0,0]}
{"event":"publishQueue","connection":12,"queued":1}
{"event":"publishAcknowledgements","requestHandle":30,"expectedResultCount":1,"results":[],"stockMalformedResults":true}
"#;
    let check = |stream: &str| -> AnyhowResult<()> {
        fs::write(&file, stream)?;
        opcua::verify(
            &["7780", "malformedAckResults"],
            &json!("1.1.5"),
            &opcua::capture(&file)?,
        )
    };
    check(response)?;
    for altered in [
        response.replace("[]", "[0]"),
        response.replace("Count\":1", "Count\":0"),
        response.replace(":true", ":false"),
        response.replace("ns=2;s=Second", "ns=3;s=Second"),
        response.replace("1.1.5", "1.1.6"),
    ] {
        assert!(check(&altered).is_err(), "Invalid ACK evidence: {altered}");
    }
    Ok(())
}

#[test]
fn commissioned_readback_requires_the_same_gateway_node_and_actual_access() -> AnyhowResult<()> {
    let mut probes = Readbacks::default();
    let mut args = [
        "opc.tcp://127.0.0.1:7878/",
        "urn:ng:commissioning:points",
        "Commissioned pumps/Bench actuators/setpoint",
        "commission-restricted",
    ]
    .map(str::to_owned);
    let mut row = json!({"mode":args[3],"node":args[2],"index":2,
        "namespace":args[1],"status":[0,0,0],"values":[29,1,1]});
    assert_eq!(probes.record(&args, &row)?, Stage::Restricted);
    args[3] = "commission-granted".into();
    row["mode"] = json!(args[3]);
    assert!(probes.record(&args, &row).is_err());
    row["values"] = json!([29, 3, 3]);
    assert_eq!(probes.record(&args, &row)?, Stage::Granted);
    for (key, value) in [
        ("index", json!(3)),
        ("node", json!("feedback")),
        ("status", json!([0, 0, 1])),
        ("values", json!([29, 3, 1])),
        ("mode", json!("commission-revoked")),
    ] {
        let mut forged = row.clone();
        forged[key] = value;
        assert!(probes.record(&args, &forged).is_err());
    }
    args[0] = "opc.tcp://127.0.0.1:7879/".into();
    assert!(probes.record(&args, &row).is_err());
    Ok(())
}

#[test]
fn replayed_or_repacked_independent_scripts_do_not_inherit_current_authority() -> AnyhowResult<()> {
    let root = crate::workspace_root()?;
    let current = Selection::load(&root, Audience::Browser, Target::host()?)?;
    for observer in [
        Reference::OpcuaServer,
        Reference::OpcuaControl,
        Reference::OpcuaTime,
        Reference::Kafka,
        Reference::Pulsar,
    ] {
        let relative = observer.script();
        let path = root.join(relative);
        assert_eq!(current.inputs.files[relative], observer.source());
        assert_ne!(observer.source(), observer.historical_source());
        assert_eq!(digest(&path)?, observer.source());
        let mut changed = fs::read(path)?;
        changed.extend_from_slice(b"\n# unrelated\n");
        let hash = hex::encode(Sha256::digest(&changed));
        let mut manifest = serde_json::to_value(&current.inputs)?;
        manifest["files"][relative] = json!(hash);
        let outer = Sha256::digest(serde_json::to_vec(&manifest)?);
        assert_ne!(outer, Sha256::digest(serde_json::to_vec(&current.inputs)?));
        let mut forged = serde_json::from_value::<Inputs>(manifest)?;
        assert!(Inputs::verify_programs(Audience::Browser, &forged.files).is_err());
        forged
            .files
            .insert(relative.into(), observer.historical_source().into());
        assert!(Inputs::verify_programs(Audience::Browser, &forged.files).is_err());
    }
    Ok(())
}
