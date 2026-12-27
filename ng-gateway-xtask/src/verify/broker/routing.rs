//! Broker log entries describe routing, never application data. Join each route once to
//! a live independent subscription, then compare the actual payload with the tested client.
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub(super) const GATEWAY: &str = "v1/gateway/rpc";
pub(super) const TELEMETRY: &str = "v1/gateway/telemetry";
pub(super) const DEVICE_REQUEST: &str = "v1/devices/me/rpc/request/";
pub(super) const DEVICE_RESPONSE: &str = "v1/devices/me/rpc/response/";

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(in crate::verify) struct Event {
    pub(in crate::verify) topic: String,
    pub(super) qos: u8,
    pub(super) retain: u8,
    pub(in crate::verify) mid: u16,
    pub(super) tst: String,
    pub(in crate::verify) payloadlen: usize,
    pub(in crate::verify) payload: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::verify) struct Route<T = Event> {
    pub(in crate::verify) client: String,
    pub(in crate::verify) generation: u32,
    pub(in crate::verify) publisher_mid: u16,
    pub(in crate::verify) start: usize,
    pub(in crate::verify) routed: usize,
    pub(in crate::verify) broker_ack: usize,
    pub(in crate::verify) subscriber_ack: usize,
    pub(in crate::verify) event: T,
    pub(super) readback_sha256: Option<String>,
}

impl Event {
    pub(super) fn verify(&self) -> AnyhowResult<()> {
        ensure!(
            self.qos == 1
                && self.retain == 0
                && self.mid > 0
                && self.payloadlen == self.payload.len()
                && (1..=65_536).contains(&self.payloadlen)
                && !self.tst.is_empty(),
            "Invalid independent delivery"
        );
        Ok(())
    }
    pub(super) fn hash(&self) -> String {
        hex::encode(Sha256::digest(self.payload.as_bytes()))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::verify) enum Subject {
    GatewayRpc,
    DeviceRpc,
    Telemetry,
}
impl Subject {
    pub(super) fn relevant(self, topic: &str) -> bool {
        match self {
            Self::Telemetry => topic == TELEMETRY,
            Self::GatewayRpc => topic == GATEWAY,
            Self::DeviceRpc => {
                topic.starts_with(DEVICE_REQUEST) || topic.starts_with(DEVICE_RESPONSE)
            }
        }
    }
}

pub(super) fn message(packet: &str) -> AnyhowResult<(u16, usize)> {
    let packet = packet
        .strip_prefix("(d0, q1, r0, m")
        .context("Unexpected QoS, retained or repeated publication")?;
    let id = packet
        .split_once(',')
        .context("Missing MQTT packet identity")?
        .0
        .parse::<u16>()?;
    let len = packet
        .rsplit_once('(')
        .and_then(|(_, v)| v.strip_suffix(" bytes))"))
        .context("Missing MQTT payload size")?
        .parse::<usize>()?;
    ensure!(id != 0 && len > 0, "Invalid broker event");
    Ok((id, len))
}

fn topic(frame: &str) -> AnyhowResult<&str> {
    frame
        .split_once(", '")
        .and_then(|(_, t)| t.split_once("', ... ("))
        .map(|(t, _)| t)
        .context("Invalid broker frame")
}

/// A connection probe carries an attempt number. It never publishes or receives a PUBACK.
fn sdk_connection(id: &str) -> AnyhowResult<Option<Uuid>> {
    if let Some(n) = id.strip_prefix("probe-") {
        ensure!(
            n.parse::<u64>().is_ok_and(|i| i > 0 && i.to_string() == n),
            "Invalid SDK connection probe"
        );
        return Ok(None);
    }
    Ok(Some(Uuid::parse_str(id)?))
}

/// The reference plugin creates one client per delivery UUID. Each packet belongs
/// to that connection only. Successful sends are corroborated by the queue owner.
pub(in crate::verify) fn sdk_acknowledgements(logs: &str, expected: &str) -> AnyhowResult<u64> {
    let mut connected = BTreeSet::new();
    let mut published = BTreeMap::new();
    let mut confirmed = BTreeSet::new();
    for line in logs
        .lines()
        .filter_map(|row| row.split_once(": ").map(|(_, line)| line))
    {
        if let Some(id) = line
            .strip_prefix("New client connected from ")
            .and_then(|s| s.split_once(" as foundation-"))
            .and_then(|(_, v)| v.split_once(" ("))
            .map(|(v, _)| v)
        {
            let Some(client) = sdk_connection(id)? else {
                continue;
            };
            ensure!(
                !client.is_nil() && !published.contains_key(&client) && connected.insert(client),
                "Repeated SDK delivery connection"
            );
        } else if let Some(frame) = line.strip_prefix("Received PUBLISH from foundation-") {
            let (client, packet) = frame.split_once(' ').context("Missing SDK publisher")?;
            let id = Uuid::parse_str(client)?;
            let (mid, _) = message(packet)?;
            ensure!(
                topic(packet)? == expected
                    && connected.contains(&id)
                    && published.insert(id, mid).is_none(),
                "Foreign or duplicate SDK publication"
            );
        } else if let Some(ack) = line.strip_prefix("Sending PUBACK to foundation-") {
            let (client, packet) = ack
                .split_once(" (m")
                .context("Missing SDK publisher acknowledgement")?;
            let id = Uuid::parse_str(client)?;
            let (mid, code) = packet
                .split_once(", rc")
                .context("Malformed SDK broker response")?;
            ensure!(
                connected.contains(&id)
                    && published.get(&id) == Some(&mid.parse::<u16>()?)
                    && code == "0)"
                    && confirmed.insert(id),
                "Foreign or repeated SDK broker acknowledgement"
            );
        } else if let Some(id) = line
            .strip_prefix("Client foundation-")
            .and_then(|s| s.split_once(' '))
            .map(|(v, _)| v)
        {
            if let Some(client) = sdk_connection(id)? {
                connected.remove(&client);
            }
        }
    }
    ensure!(confirmed.len() == published.len(), "Missing SDK PUBACK");
    Ok(confirmed.len() as u64)
}

/// An independent subscriber must provide the exact next delivery, including
/// topic, byte count and the broker's separate subscriber packet identifier.
pub(in crate::verify) struct Delivery<'a> {
    topic: &'a str,
    mid: u16,
    size: usize,
}

impl Route<Delivery<'_>> {
    pub(in crate::verify) fn observe(self, event: Event) -> AnyhowResult<Route> {
        event.verify()?;
        ensure!(
            event.topic == self.event.topic
                && event.mid == self.event.mid
                && event.payloadlen == self.event.size,
            "Ambiguous or unmatched subscriber delivery"
        );
        Ok(Route {
            client: self.client,
            generation: self.generation,
            publisher_mid: self.publisher_mid,
            start: self.start,
            routed: self.routed,
            broker_ack: self.broker_ack,
            subscriber_ack: self.subscriber_ack,
            event,
            readback_sha256: None,
        })
    }
}

/// Bounded application receipts retain each complete event. The high-rate
/// reader consumes the same obligations one frame at a time instead.
pub(in crate::verify) fn link(
    role: Subject,
    logs: &str,
    stream: Vec<Event>,
) -> AnyhowResult<Vec<Route>> {
    let declared = deliveries(role, logs, stream.len())?;
    ensure!(
        declared.len() == stream.len(),
        "Incomplete MQTT trace: extra subscriber payload"
    );
    declared
        .into_iter()
        .zip(stream)
        .map(|(route, body)| route.observe(body))
        .collect()
}

/// The pinned broker emits each subscriber route during the corresponding publication,
/// before its publisher PUBACK. Only an uninterrupted, single delivery interval is eligible.
pub(in crate::verify) fn deliveries(
    role: Subject,
    logs: &str,
    maximum: usize,
) -> AnyhowResult<Vec<Route<Delivery<'_>>>> {
    let mut generations = BTreeMap::<&str, u32>::new();
    let mut deliveries = Vec::<Route<Delivery>>::new();
    let mut pending = BTreeMap::<u16, usize>::new();
    let mut publishing = None;
    let mut auxiliary = None;
    let mut routed = None;
    let mut closed = BTreeSet::new();
    for (i, row) in logs.lines().enumerate() {
        let start = i + 1;
        let Some((stamp, line)) = row.split_once(": ") else {
            continue;
        };
        if stamp.parse::<u64>().is_err() {
            continue;
        }
        if let Some((_, client)) = line
            .strip_prefix("New client connected from ")
            .and_then(|s| s.split_once(" as "))
        {
            let id = client
                .split_once(" (")
                .context("Unbound client identity")?
                .0;
            let number = generations.entry(id).or_default();
            *number += 1;
            ensure!(
                *number == 1
                    || !matches!(id, "ng-audit" | "tb-iec-e2e" | "time-output" | "app-trust")
                        && !id.starts_with("ng-request-"),
                "Repeated MQTT connection epoch for {id}"
            );
            closed.remove(id);
        }
        if let Some(id) = line
            .strip_prefix("Client ")
            .and_then(|s| s.strip_suffix(" disconnected."))
        {
            closed.insert(id);
        }
        if let Some(frame) = line.strip_prefix("Received PUBLISH from ") {
            let (client, packet) = frame
                .split_once(' ')
                .context("Missing publisher identity")?;
            ensure!(
                publishing.is_none() && auxiliary.is_none(),
                "Overlapping publisher intervals"
            );
            let generation = *generations.get(client).context("Unbound MQTT publisher")?;
            ensure!(
                !closed.contains(client),
                "Publication outside its connection"
            );
            if !role.relevant(topic(packet)?) {
                // Even unmeasured lifecycle publications consume and release identifiers.
                let mid = packet
                    .strip_prefix("(d0, q1, r0, m")
                    .and_then(|v| v.split_once(','))
                    .context("Unregistered auxiliary publish")?
                    .0
                    .parse::<u16>()?;
                ensure!(
                    mid > 0 && !client.starts_with("ng-request-"),
                    "Unregistered RPC topic"
                );
                auxiliary = Some((client, generation, mid));
                continue;
            }
            let (mid, size) = message(packet)?;
            publishing = Some((client, generation, mid, topic(packet)?, size, start));
        }
        if let Some(packet) = line.strip_prefix("Sending PUBLISH to ng-audit ") {
            let (client, generation, publisher_mid, name, size, opened) =
                publishing.context("Audit delivery without a publisher")?;
            let (id, n) = message(packet)?;
            ensure!(
                deliveries.len() < maximum,
                "Missing independent subscriber payload"
            );
            ensure!(
                generations.get("ng-audit") == Some(&1)
                    && !closed.contains("ng-audit")
                    && routed.is_none()
                    && n == size
                    && topic(packet)? == name
                    && pending.insert(id, deliveries.len()).is_none(),
                "Ambiguous or unmatched subscriber delivery"
            );
            routed = Some(deliveries.len());
            deliveries.push(Route {
                client: client.to_owned(),
                generation,
                publisher_mid,
                start: opened,
                routed: start,
                broker_ack: 0,
                subscriber_ack: 0,
                event: Delivery {
                    mid: id,
                    topic: name,
                    size,
                },
                readback_sha256: None,
            });
        }
        if let Some(ack) = line.strip_prefix("Sending PUBACK to ") {
            let (client, packet) = ack
                .split_once(" (m")
                .context("Malformed publisher PUBACK")?;
            let id = packet
                .strip_suffix(", rc0)")
                .context("Broker refused publication")?
                .parse::<u16>()?;
            if let Some((source, epoch, publisher_mid, _, _, _)) = publishing.take() {
                ensure!(
                    source == client
                        && id == publisher_mid
                        && generations.get(client) == Some(&epoch)
                        && !closed.contains(client),
                    "Wrong publisher acknowledgement"
                );
                deliveries[routed.take().context("Missing independent route")?].broker_ack = start;
            } else {
                let (source, epoch, mid) = auxiliary
                    .take()
                    .context("Reused MQTT publisher acknowledgement")?;
                ensure!(
                    mid == id
                        && source == client
                        && generations.get(client) == Some(&epoch)
                        && !closed.contains(client),
                    "Unrelated auxiliary acknowledgement"
                );
            }
        }
        if let Some(packet) = line.strip_prefix("Received PUBACK from ng-audit (Mid: ") {
            let id = packet
                .strip_suffix(", RC:0)")
                .context("Subscriber rejected delivery")?
                .parse::<u16>()?;
            let slot = pending
                .remove(&id)
                .context("Foreign or reused subscriber acknowledgement")?;
            ensure!(
                !closed.contains("ng-audit"),
                "Late confirmation after subscriber disconnect"
            );
            deliveries[slot].subscriber_ack = start;
        }
    }
    ensure!(
        publishing.is_none()
            && auxiliary.is_none()
            && pending.is_empty()
            && routed.is_none()
            && !deliveries.is_empty(),
        "Incomplete MQTT trace"
    );
    ordered(&deliveries, |e| Ok(e.mid))?;
    Ok(deliveries)
}

pub(in crate::verify) fn check_order(traces: &[Route]) -> AnyhowResult<()> {
    ordered(traces, |event| {
        event.verify()?;
        Ok(event.mid)
    })
}

fn ordered<T>(traces: &[Route<T>], packet: impl Fn(&T) -> AnyhowResult<u16>) -> AnyhowResult<()> {
    let mut previous = 0;
    let mut packets = BTreeSet::new();
    let mut last = BTreeMap::new();
    for trace in traces {
        let mid = packet(&trace.event)?;
        ensure!(
            trace.generation > 0
                && trace.publisher_mid > 0
                && trace.start > previous
                && trace.start < trace.routed
                && trace.routed < trace.broker_ack
                && trace.broker_ack < trace.subscriber_ack
                && packets.insert(trace.subscriber_ack)
                && last
                    .insert(mid, trace.subscriber_ack)
                    .is_none_or(|prior| prior < trace.routed),
            "Crossed or duplicated MQTT acknowledgement"
        );
        previous = trace.broker_ack;
    }
    Ok(())
}
