//! Compare the independent subscriber stream with browser readback and actual business effects.
use super::Purpose;
use crate::{
    package::version::GatewayVersion,
    verify::{
        broker::routing::{
            check_order, link, Event, Route, Subject, DEVICE_REQUEST, DEVICE_RESPONSE,
        },
        evidence::{decode, read_json, records},
        kafka::time::{ClockSource, Freshness, Sample},
    },
    workspace_root,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};
use uuid::Uuid;

/// Independent fixture schedule. The first request precedes the write grant.
/// The following five retain their original identities and business semantics.
pub(super) const GATEWAY_IDS: [u32; 9] = [10, 16, 17, 18, 11, 12, 13, 14, 15];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Readback {
    purpose: Purpose,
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PointWrite {
    idempotency_key: Uuid,
    issued_at: DateTime<Utc>,
    point_key: String,
    value: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GatewayRequest {
    device: String,
    data: Intent,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    id: u32,
    method: String,
    params: PointWrite,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GatewayReply<T> {
    device: String,
    id: u32,
    data: T,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Registered {
    accepted: bool,
    operation: Operation,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Refused {
    accepted: bool,
    error: String,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq)]
#[serde(variant_identifier, rename_all = "camelCase")]
enum ControlState {
    Registered,
    ProtocolSucceeded,
    ProtocolRejected,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Operation {
    operation_id: Uuid,
    state: ControlState,
}

/// These are the effects read by the independent management client after the three commands.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Effects<'a> {
    #[serde(borrow)]
    effects: [&'a str; 3],
    rpc_operation: Uuid,
    replay_operation: Uuid,
    rejected_operation: Uuid,
    opcua_operation: Uuid,
    operations: [Completion; 3],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Completion {
    id: Uuid,
    state: ControlState,
}

impl Effects<'_> {
    fn confirm(&self, rpc: Uuid, rejected: Uuid) -> AnyhowResult<()> {
        let opcua = self.opcua_operation;
        ensure!(
            self.effects
                == [
                    "SPCSO4 applied 1 1",
                    "SPCSO4 rejected 0 1",
                    "SPCSO4 applied 1 1"
                ]
                && self.rpc_operation == rpc
                && self.replay_operation == rpc
                && self.rejected_operation == rejected
                && !opcua.is_nil()
                && rpc != opcua
                && rejected != opcua
                && rpc != rejected,
            "Duplicate or unrelated control application"
        );
        let mut required = BTreeMap::from([
            (rpc, ControlState::ProtocolSucceeded),
            (rejected, ControlState::ProtocolRejected),
            (opcua, ControlState::ProtocolSucceeded),
        ]);
        for item in &self.operations {
            ensure!(
                required.remove(&item.id) == Some(item.state),
                "Missing, repeated or contradictory control completion"
            );
        }
        Ok(())
    }
}

/// Only the running, unconfigured Gateway is observed by the independent status client.
#[derive(Deserialize)]
#[serde(variant_identifier)]
enum GatewayState {
    Running,
}

#[derive(Deserialize)]
struct Status {
    state: GatewayState,
    version: GatewayVersion,
    metrics: Metrics,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Metrics {
    total_channels: u64,
}

fn application(role: Purpose, events: &[Route], controls: &Value) -> AnyhowResult<()> {
    ensure!(
        controls.is_null() == (role != Purpose::GatewayRpc),
        "Unexpected or missing control evidence"
    );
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
    let clock_source = match role {
        Purpose::Modbus => Some(ClockSource::Modbus),
        Purpose::Iec104 => Some(ClockSource::Iec104TestFrame),
        Purpose::DeviceRpc | Purpose::GatewayRpc => None,
    };
    if let Some(source) = clock_source {
        let mut current = None;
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
                let Some(value) = group["values"].get("steady-value") else {
                    continue;
                };
                let sample = Sample::publication(value, source)?;
                ensure!(
                    i64::deserialize(&group["ts"])? == sample.timestamp_ms,
                    "Broker telemetry clock mismatch"
                );
                match (sample.freshness, current) {
                    (Freshness::Current, prior) if !stale => {
                        current = Some(match prior {
                            None => (sample.received, sample.changed),
                            Some((received, changed)) => {
                                (sample.received.max(received), sample.changed.max(changed))
                            }
                        });
                    }
                    (Freshness::Stale, Some((received, changed))) => {
                        ensure!(
                            sample.received >= received && sample.changed > changed,
                            "MQTT disconnect predates a current observation"
                        );
                        stale = true;
                    }
                    _ => anyhow::bail!("Out-of-order MQTT freshness"),
                }
            }
        }
        ensure!(stale, "Incomplete MQTT time series");
        return Ok(());
    }
    let ids: &[u32] = match role {
        Purpose::DeviceRpc => &[61, 62],
        Purpose::GatewayRpc => &GATEWAY_IDS,
        _ => anyhow::bail!("Unknown MQTT application"),
    };
    ensure!(events.len() == ids.len() * 2, "RPC count mismatch");
    let mut replay_key = None;
    let mut denied_key = None;
    let mut operation = None;
    let mut rejected = None;
    let mut distinct = BTreeSet::new();
    let (pairs, unpaired) = events.as_chunks::<2>();
    ensure!(unpaired.is_empty(), "Unpaired MQTT response");
    for (&id, [request, response]) in ids.iter().zip(pairs) {
        ensure!(
            request.client == format!("ng-request-{id}")
                && response.event.payload != request.event.payload,
            "Ambiguous MQTT RPC direction"
        );
        if role == Purpose::DeviceRpc {
            let sent: Value = decode(request.event.payload.as_bytes())?;
            let reply: Value = decode(response.event.payload.as_bytes())?;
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
                let status = Status::deserialize(&reply)?;
                ensure!(
                    matches!(status.state, GatewayState::Running)
                        && status.metrics.total_channels == 0
                        && status.version == GatewayVersion::declared(&workspace_root()?)?,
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
        let command: GatewayRequest = decode(request.event.payload.as_bytes())?;
        let params = command.data.params;
        let key = params.idempotency_key;
        ensure!(
            command.device == device
                && command.data.id == id
                && command.data.method == "ng.point.write"
                && params.point_key == "trip"
                && params.value
                    == match id {
                        17 => json!("true"),
                        18 => json!(1),
                        _ => json!(matches!(id, 10 | 11 | 12 | 15 | 16)),
                    }
                && !key.is_nil()
                && response.client == "tb-iec-e2e",
            "Wrong device, direction or control request"
        );
        if id == 16 {
            ensure!(
                denied_key == Some((key, params.issued_at)),
                "The application reused a different key or time after the grant"
            );
        } else if matches!(id, 12 | 13) {
            ensure!(
                replay_key == Some((key, params.issued_at)),
                "Changed replay identity or issuance time"
            );
        } else {
            ensure!(distinct.insert(key), "Reused distinct operation identity");
            if id == 10 {
                denied_key = Some((key, params.issued_at));
            }
            if id == 11 {
                replay_key = Some((key, params.issued_at));
            }
        }
        // Acceptance is the committed registration. Only request 12 is a replay of a completed write.
        if matches!(id, 10 | 13 | 15..=18) {
            let denial: GatewayReply<Refused> = decode(response.event.payload.as_bytes())?;
            ensure!(
                denial.device == device
                    && denial.id == id
                    && !denial.data.accepted
                    && !denial.data.error.trim().is_empty()
                    && (id != 10 || denial.data.error == "permission denied"),
                "Wrong control refusal"
            );
            continue;
        }
        let reply: GatewayReply<Registered> = decode(response.event.payload.as_bytes())?;
        let observed = reply.data.operation;
        ensure!(
            reply.device == device
                && reply.id == id
                && reply.data.accepted
                && !observed.operation_id.is_nil()
                && observed.state
                    == if id == 12 {
                        ControlState::ProtocolSucceeded
                    } else {
                        ControlState::Registered
                    },
            "Wrong control registration or replay"
        );
        match id {
            11 => operation = Some(observed.operation_id),
            12 => ensure!(
                operation == Some(observed.operation_id),
                "Replay did not recover the original operation"
            ),
            14 => rejected = Some(observed.operation_id),
            _ => anyhow::bail!("Unexpected accepted RPC"),
        }
    }
    if role == Purpose::GatewayRpc {
        Effects::deserialize(controls)?.confirm(
            operation.context("Missing original RPC")?,
            rejected.context("Missing protocol rejection")?,
        )?;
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
    controls: &Value,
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
        actual.purpose == role && actual.container == id && !actual.journey.is_empty(),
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
    application(role, &linked, controls)?;
    Ok(json!({"journey":actual.journey,"routes":linked}))
}

pub(super) fn verify(
    role: Purpose,
    value: &Value,
    traffic: &Value,
    controls: &Value,
) -> AnyhowResult<()> {
    let routes = Vec::<Route>::deserialize(value)?;
    application(role, &routes, controls)?;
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

#[cfg(test)]
#[path = "../../../../../tests/unit/broker_correlation.rs"]
mod tests;
