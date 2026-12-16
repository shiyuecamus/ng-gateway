//! Compare the independent subscriber stream with browser readback and actual business effects.
use super::Purpose;
use crate::verify::{
    broker::routing::{check_order, link, Event, Route, Subject, DEVICE_REQUEST, DEVICE_RESPONSE},
    evidence::{decode, read_json, records},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use chrono::DateTime;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Readback {
    purpose: String,
    container: String,
    journey: String,
    events: Vec<Event>,
}

impl Purpose {
    fn observed_by_browser(self, topic: &str) -> bool {
        self != Self::DeviceRpc || topic.starts_with(DEVICE_RESPONSE)
    }
}

fn correlate(role: Purpose, traces: &mut [Route], consumer: &[Event]) -> AnyhowResult<()> {
    ensure!(
        !consumer.is_empty() && consumer.len() <= 256,
        "Invalid consumer size"
    );
    let mut observed = consumer.iter();
    for trace in traces {
        if !role.observed_by_browser(&trace.event.topic) {
            continue;
        }
        let Some(item) = observed.next() else {
            ensure!(
                matches!(role, Purpose::Modbus | Purpose::Iec104),
                "Missing RPC readback"
            );
            continue;
        };
        item.verify()?;
        ensure!(
            item.topic == trace.event.topic && item.payload == trace.event.payload,
            "Subscriber payload does not belong to this publication"
        );
        trace.readback_sha256 = Some(item.hash());
    }
    ensure!(observed.next().is_none(), "Extra client delivery");
    Ok(())
}

fn application(role: Purpose, events: &[Route]) -> AnyhowResult<()> {
    check_order(events)?;
    let mut complete = true;
    for row in events {
        ensure!(
            row.generation == 1 && Subject::from(role).relevant(&row.event.topic),
            "Unrelated publication"
        );
        if role.observed_by_browser(&row.event.topic) {
            if let Some(hash) = row.readback_sha256.as_ref() {
                ensure!(
                    complete && *hash == row.event.hash(),
                    "Changed consumer body"
                );
            } else {
                ensure!(
                    matches!(role, Purpose::Modbus | Purpose::Iec104),
                    "Missing response hash"
                );
                complete = false;
            }
        }
    }
    if matches!(role, Purpose::Modbus | Purpose::Iec104) {
        let mut current = false;
        let mut stale = false;
        for event in events {
            ensure!(
                event.client == "time-output",
                "Unrelated telemetry publisher"
            );
            if event.readback_sha256.is_none() {
                continue;
            }
            let body: BTreeMap<String, Vec<Value>> = decode(event.event.payload.as_bytes())?;
            for group in body.values().flatten() {
                let sample = &group["values"]["steady-value"];
                if sample.is_null() {
                    continue;
                }
                let clock = &sample["dataTime"];
                let time = clock["time"]
                    .as_str()
                    .context("Missing telemetry timestamp")?;
                ensure!(
                    group["ts"] == DateTime::parse_from_rfc3339(time)?.timestamp_millis(),
                    "Broker telemetry clock mismatch"
                );
                match sample["freshness"].as_str() {
                    Some("current") if !stale => {
                        ensure!(
                            clock["origin"]
                                == if role == Purpose::Iec104 {
                                    "source"
                                } else {
                                    "gatewayReceived"
                                },
                            "Incorrect monitored source clock"
                        );
                        current = true;
                    }
                    Some("stale") if current => {
                        ensure!(
                            clock["origin"] == "gatewayStateChanged"
                                && clock["time"] == sample["stateChangedAt"],
                            "Incorrect monitored stale clock"
                        );
                        stale = true;
                    }
                    _ => anyhow::bail!("Out-of-order MQTT freshness"),
                }
            }
        }
        ensure!(current && stale, "Incomplete MQTT time series");
        return Ok(());
    }
    let ids: &[u32] = match role {
        Purpose::DeviceRpc => &[61, 62],
        Purpose::GatewayRpc => &[11, 12, 13, 14, 15],
        _ => anyhow::bail!("Unknown MQTT application"),
    };
    ensure!(events.len() == ids.len() * 2, "RPC count mismatch");
    let mut replay_key = None;
    let mut operation = None;
    let mut distinct = BTreeSet::new();
    let (pairs, unpaired) = events.as_chunks::<2>();
    ensure!(unpaired.is_empty(), "Unpaired MQTT response");
    for (&id, [request, response]) in ids.iter().zip(pairs) {
        ensure!(
            request.client == format!("ng-request-{id}")
                && response.event.payload != request.event.payload,
            "Ambiguous MQTT RPC direction"
        );
        let sent: Value = decode(request.event.payload.as_bytes())?;
        let reply: Value = decode(response.event.payload.as_bytes())?;
        if role == Purpose::DeviceRpc {
            let method = if id == 61 {
                "get_status"
            } else {
                "status_not_registered"
            };
            ensure!(
                request.event.topic == format!("{DEVICE_REQUEST}{id}")
                    && response.event.topic == format!("{DEVICE_RESPONSE}{id}")
                    && response.client == "app-trust"
                    && sent == json!({"method":method,"params":{}}),
                "Unrelated device RPC"
            );
            if id == 61 {
                ensure!(
                    reply["state"] == "Running"
                        && reply["metrics"]["totalChannels"] == 0
                        && reply["version"].is_string(),
                    "Wrong status response"
                );
            } else {
                ensure!(
                    reply == json!({"success":false,"error":"Command not found"}),
                    "Wrong command rejection"
                );
            }
            continue;
        }
        let device = if id == 15 {
            "Unknown IED"
        } else {
            "TB IEC IED"
        };
        let params = &sent["data"]["params"];
        let key = params["idempotencyKey"]
            .as_str()
            .context("Gateway request without business identity")?;
        ensure!(
            sent["device"] == device
                && sent["data"]["id"] == id
                && sent.get("id").is_none()
                && sent["data"]["method"] == "ng.point.write"
                && params["pointKey"] == "trip"
                && params["value"] == matches!(id, 11 | 12 | 15)
                && !key.is_empty()
                && response.client == "tb-iec-e2e"
                && reply["device"] == device
                && reply["id"] == id
                && reply["data"].get("method").is_none()
                && reply["data"].get("params").is_none()
                && reply["data"]["accepted"] == matches!(id, 11 | 12 | 14),
            "Wrong device, direction or control result"
        );
        if matches!(id, 12 | 13) {
            ensure!(
                replay_key.as_deref() == Some(key),
                "Changed replay identity"
            );
        } else {
            ensure!(
                distinct.insert(key.to_owned()),
                "Reused distinct operation identity"
            );
            if id == 11 {
                replay_key = Some(key.to_owned());
            }
        }
        if matches!(id, 11 | 12 | 14) {
            let observed = reply["data"]["operation"]["operationId"]
                .as_str()
                .context("Missing control identity")?;
            ensure!(!observed.is_empty(), "Empty coordinated control");
            match id {
                11 => operation = Some(observed.to_owned()),
                12 => ensure!(
                    operation.as_deref() == Some(observed)
                        && reply["data"]["operation"]["state"] == "protocolSucceeded",
                    "Replay did not recover the original operation"
                ),
                _ => ensure!(
                    operation.as_deref() != Some(observed),
                    "Different control used the same operation"
                ),
            }
        }
    }
    Ok(())
}

pub(super) fn review(
    role: Purpose,
    logs: &str,
    output: &Path,
    ui_stream: &Path,
    observed: &Path,
    id: &str,
) -> AnyhowResult<Value> {
    let mut events = Vec::new();
    records(output, |_, line| {
        ensure!(events.len() < 256, "MQTT audit delivery budget exceeded");
        events.push(decode(line.as_bytes())?);
        Ok(())
    })?;
    let mut linked = link(role.into(), logs, events)?;
    let actual: Readback = read_json(observed)?;
    ensure!(
        actual.purpose == role.name() && actual.container == id && !actual.journey.is_empty(),
        "Unrelated browser MQTT observer"
    );
    let mut ui = Vec::new();
    records(ui_stream, |_, line| {
        ensure!(ui.len() < 256, "UI MQTT observer exceeded its count budget");
        ui.push(decode::<Event>(line.as_bytes())?);
        Ok(())
    })?;
    ensure!(
        ui.starts_with(&actual.events)
            && (matches!(role, Purpose::Modbus | Purpose::Iec104)
                || ui.len() == actual.events.len()),
        "Browser substituted observed MQTT messages or left a reply unread"
    );
    let forwarded = linked
        .iter()
        .filter(|row| role.observed_by_browser(&row.event.topic));
    ensure!(
        forwarded
            .map(|row| (&row.event.topic, &row.event.payload))
            .eq(ui.iter().map(|row| (&row.topic, &row.payload))),
        "Discordant independent MQTT streams"
    );
    correlate(role, &mut linked, &actual.events)?;
    application(role, &linked)?;
    Ok(json!({"journey":actual.journey,"routes":linked}))
}

pub(super) fn verify(role: Purpose, value: &Value, traffic: &Value) -> AnyhowResult<()> {
    let routes = Vec::<Route>::deserialize(value)?;
    application(role, &routes)?;
    let client = match role {
        Purpose::Modbus | Purpose::Iec104 => "time-output",
        Purpose::GatewayRpc => "tb-iec-e2e",
        Purpose::DeviceRpc => "app-trust",
    };
    let confirmed = routes
        .iter()
        .filter(|r| r.client == client)
        .map(|r| (r.publisher_mid, r.event.payloadlen))
        .collect::<Vec<_>>();
    let issues = routes
        .iter()
        .filter_map(|r| {
            r.client
                .strip_prefix("ng-request-")
                .map(|n| (n, r.event.payloadlen))
        })
        .map(|(n, len)| Ok((n.parse::<u32>()?, len)))
        .collect::<AnyhowResult<Vec<_>>>()?;
    let lengths = |key: &str| -> AnyhowResult<Vec<usize>> {
        let items = Vec::<(u16, usize)>::deserialize(&traffic[key])?;
        ensure!(
            items.iter().all(|(id, size)| *id > 0 && *size > 0),
            "Invalid observer identity"
        );
        Ok(items.into_iter().map(|(_, n)| n).collect())
    };
    ensure!(
        traffic["client"] == client
            && traffic["accepted"] == json!(confirmed)
            && traffic["tls_refusal"] == (role == Purpose::DeviceRpc)
            && traffic["published"] == json!(issues)
            && lengths("observer_received")?.into_iter().eq(routes
                .iter()
                .filter(|item| role.observed_by_browser(&item.event.topic))
                .map(|item| item.event.payloadlen))
            && lengths("application_received")?.into_iter().eq(routes
                .iter()
                .filter(|_| role == Purpose::GatewayRpc)
                .map(|item| item.event.payloadlen)),
        "Inconsistent application acknowledgements or observer streams"
    );
    Ok(())
}

/// Match the actual peer applications to the Gateway control records, including the single OPC UA writer.
pub(super) fn controls(routes: &Value, trace: &Value) -> AnyhowResult<()> {
    let entries = routes.as_array().context("Missing control requests")?;
    let operation = |i: usize| -> AnyhowResult<String> {
        let body: Value = decode(
            entries
                .get(i)
                .and_then(|e| e["event"]["payload"].as_str())
                .context("Missing RPC result")?
                .as_bytes(),
        )?;
        Ok(body["data"]["operation"]["operationId"]
            .as_str()
            .context("No RPC operation")?
            .to_owned())
    };
    let rpc = operation(1)?;
    let replay = operation(3)?;
    let rejected = operation(7)?;
    let opcua = trace["opcuaOperation"]
        .as_str()
        .context("Missing independent OPC UA operation")?;
    ensure!(
        trace["effects"]
            == json!([
                "SPCSO4 applied 1 1",
                "SPCSO4 rejected 0 1",
                "SPCSO4 applied 1 1"
            ])
            && rpc == replay
            && trace["rpcOperation"] == rpc
            && trace["replayOperation"] == replay
            && trace["rejectedOperation"] == rejected
            && !opcua.is_empty()
            && rpc != opcua
            && rejected != opcua
            && rpc != rejected,
        "Duplicate or unrelated control application"
    );
    let mut operations = BTreeMap::from([
        (rpc.as_str(), "protocolSucceeded"),
        (rejected.as_str(), "protocolRejected"),
        (opcua, "protocolSucceeded"),
    ]);
    for row in trace["operations"]
        .as_array()
        .context("Missing control operations")?
    {
        ensure!(
            row["state"]
                == operations
                    .remove(row["id"].as_str().context("No control ID")?)
                    .context("Unexpected operation")?,
            "Wrong completion state"
        );
    }
    ensure!(operations.is_empty(), "Incomplete operations");
    Ok(())
}

#[cfg(test)]
#[path = "../../../../../tests/unit/broker_correlation.rs"]
mod tests;
