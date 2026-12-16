//! Reduce the independent asyncua service stream without retaining repeating polls.
use crate::verify::evidence::{decode, records};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeSet, path::Path};

const BAD_NODE_ID_UNKNOWN: u32 = 0x8034_0000;
const BAD_SUBSCRIPTION_ID_INVALID: u32 = 0x8028_0000;
const BAD_SEQUENCE_NUMBER_UNKNOWN: u32 = 0x807a_0000;
const PUBLISH_ACK_LIMIT: usize = 64;

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum Mode {
    ReadWindow,
    TooManyOperations,
    Capacity,
    Rejected,
    Delayed,
    Uncorrelated,
    MalformedAckResults,
    Healthy,
    Polling,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Start {
    mode: Mode,
    library: String,
    namespace: u16,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Acknowledgement {
    request_handle: u32,
    expected_result_count: usize,
    results: Vec<u32>,
    stock_malformed_results: bool,
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "camelCase", deny_unknown_fields)]
enum Event {
    Ready(Start),
    ReceiveQueue { size: u32 },
    ReadValues { nodes: Vec<String> },
    WriteValues { nodes: Vec<String> },
    CreateItems { nodes: Vec<String> },
    CreatedItems { statuses: Vec<u32> },
    PublishQueue { connection: u64, queued: u32 },
    PublishAcknowledgements(Acknowledgement),
    UncorrelatedReadHeader,
    SubscriptionStatusFault,
}

#[derive(Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
struct Service {
    starts: Vec<Start>,
    receive_peak: Option<u32>,
    publish_peak: Option<u32>,
    reads: BTreeSet<Vec<String>>,
    writes: Vec<String>,
    creates: Vec<Vec<String>>,
    statuses: Vec<Vec<u32>>,
    acknowledgements: Vec<Acknowledgement>,
    header_faults: u32,
    status_faults: u32,
}

impl Service {
    fn nodes(&self, nodes: &[String]) -> AnyhowResult<()> {
        let namespace = self
            .starts
            .last()
            .context("No independent UA listener")?
            .namespace;
        let prefix = format!("ns={namespace};s=");
        ensure!(
            !nodes.is_empty()
                && nodes.iter().all(|s| s.starts_with(&prefix))
                && nodes.iter().collect::<BTreeSet<_>>().len() == nodes.len(),
            "Foreign namespace or repeated OPC UA node"
        );
        Ok(())
    }

    fn observe(&mut self, event: Event) -> AnyhowResult<()> {
        ensure!(
            !self.starts.is_empty() || matches!(event, Event::Ready(_)),
            "Operation before OPC UA readiness"
        );
        match event {
            Event::Ready(start) => self.starts.push(start),
            Event::ReadValues { nodes } => {
                self.nodes(&nodes)?;
                self.reads.insert(nodes);
            }
            Event::WriteValues { mut nodes } => {
                self.nodes(&nodes)?;
                ensure!(nodes.len() == 1, "Unexpected OPC UA write width");
                self.writes.push(nodes.pop().context("Missing write node")?);
            }
            Event::ReceiveQueue { size } => {
                self.receive_peak = Some(size.max(self.receive_peak.unwrap_or(0)))
            }
            Event::PublishQueue { queued, connection } => {
                ensure!(connection > 0, "No live OPC UA connection");
                self.publish_peak = Some(queued.max(self.publish_peak.unwrap_or(0)));
            }
            Event::CreateItems { nodes } => {
                self.nodes(&nodes)?;
                self.creates.push(nodes);
            }
            Event::CreatedItems { statuses } => self.statuses.push(statuses),
            Event::PublishAcknowledgements(ack) => self.acknowledgements.push(ack),
            Event::UncorrelatedReadHeader => self.header_faults += 1,
            Event::SubscriptionStatusFault => self.status_faults += 1,
        }
        Ok(())
    }

    fn publish(&self, mode: Mode) -> AnyhowResult<()> {
        let malformed = mode == Mode::MalformedAckResults;
        ensure!(
            self.publish_peak.is_some_and(|n| (1..=2).contains(&n))
                && self
                    .acknowledgements
                    .iter()
                    .any(|r| r.expected_result_count > 0),
            "No active Publish window or positive ACK request"
        );
        for row in &self.acknowledgements {
            ensure!(
                row.request_handle > 0
                    && row.expected_result_count <= PUBLISH_ACK_LIMIT
                    && row.stock_malformed_results == malformed
                    && if malformed {
                        row.results.is_empty()
                    } else {
                        row.results.len() == row.expected_result_count
                            && row.results.iter().all(|code| {
                                matches!(
                                    *code,
                                    0 | BAD_SEQUENCE_NUMBER_UNKNOWN | BAD_SUBSCRIPTION_ID_INVALID
                                )
                            })
                    },
                "Missing, fabricated or mismatched OPC UA acknowledgement result"
            );
        }
        Ok(())
    }

    fn window(&self, mode: Mode, namespace: u16) -> AnyhowResult<()> {
        let wide = (0..16)
            .map(|n| format!("ns={namespace};s=Wide{n}"))
            .collect::<BTreeSet<_>>();
        let window = mode == Mode::ReadWindow;
        let limit = if window { 1 } else { 2 };
        let mut accepted = BTreeSet::new();
        let mut oversized = false;
        for group in &self.reads {
            ensure!(
                !group.is_empty()
                    && group.iter().all(|v| wide.contains(v))
                    && group.iter().collect::<BTreeSet<_>>().len() == group.len(),
                "Unexpected read-window node"
            );
            if group.len() > limit {
                oversized = true;
            } else {
                accepted.extend(group.iter().cloned());
            }
        }
        ensure!(
            accepted == wide
                && if window {
                    !oversized && self.receive_peak.is_some_and(|peak| peak <= 4)
                } else {
                    oversized && self.receive_peak.is_none()
                },
            "Missing physical reads or wrong read-window limit"
        );
        Ok(())
    }

    fn reindex(&self, mode: Mode) -> AnyhowResult<()> {
        let [before, after] = self.starts.as_slice() else {
            anyhow::bail!("Missing OPC UA reindex")
        };
        ensure!(
            before.namespace != after.namespace,
            "No physical namespace change"
        );
        let mut expected = BTreeSet::new();
        let mut writes = Vec::new();
        for (namespace, names) in [
            (before.namespace, &["Exact", "First", "Second", "First"][..]),
            (after.namespace, &["First", "First"][..]),
        ] {
            writes.extend(names.iter().map(|name| format!("ns={namespace};s={name}")));
            expected.extend(
                ["First", "Second", "Exact", "Unsigned", "Extended"]
                    .map(|name| format!("ns={namespace};s={name}")),
            );
        }
        ensure!(
            self.writes == writes,
            "Replayed or misdirected UA control across namespace generations"
        );
        let operations = if mode == Mode::Polling {
            self.reads.iter().flatten().collect::<BTreeSet<_>>()
        } else {
            ensure!(
                self.reads.is_empty() && self.creates.iter().all(|nodes| nodes.len() == 1),
                "Unexpected polling or batched monitored items"
            );
            self.creates.iter().flatten().collect()
        };
        ensure!(
            operations == expected.iter().collect(),
            "Missing UA operation on a selected generation"
        );
        Ok(())
    }
}

pub(super) fn capture(path: &Path) -> AnyhowResult<Value> {
    let mut service = Service::default();
    records(path, |_, text| service.observe(decode(text.as_bytes())?))?;
    ensure!(!service.starts.is_empty(), "Missing asyncua service");
    Ok(serde_json::to_value(service)?)
}

pub(super) fn verify(args: &[&str], library: &Value, payload: &Value) -> AnyhowResult<()> {
    let [_, name] = args else {
        anyhow::bail!("Missing server scenario")
    };
    let proof = Service::deserialize(payload)?;
    let first = proof.starts.first().context("Missing OPC UA startup")?;
    let mode = first.mode;
    let positive = matches!(mode, Mode::Healthy | Mode::Polling);
    let subscribe = matches!(mode, Mode::Healthy | Mode::MalformedAckResults);
    ensure!(
        serde_json::to_value(mode)? == *name
            && proof
                .starts
                .iter()
                .all(|s| s.mode == mode && s.namespace > 0 && *library == s.library)
            && proof.starts.len() == if positive { 2 } else { 1 }
            && proof.header_faults == u32::from(mode == Mode::Uncorrelated)
            && proof.status_faults == u32::from(mode == Mode::Healthy),
        "Wrong UA service, namespace, fault or generation"
    );
    if positive {
        proof.reindex(mode)?;
    } else {
        ensure!(
            proof.writes.is_empty(),
            "Control during a read-only or failing UA journey"
        );
    }
    if !matches!(
        mode,
        Mode::Polling | Mode::ReadWindow | Mode::TooManyOperations
    ) {
        ensure!(proof.reads.is_empty(), "Unexpected physical polling");
    }
    if mode != Mode::ReadWindow {
        ensure!(proof.receive_peak.is_none(), "Unrelated UA receive window");
    }
    if subscribe {
        proof.publish(mode)?;
        ensure!(
            !proof.creates.is_empty()
                && proof.creates.len() == proof.statuses.len()
                && proof
                    .creates
                    .iter()
                    .zip(&proof.statuses)
                    .all(|(group, result)| !group.is_empty()
                        && result.len() == group.len()
                        && result.iter().all(|&code| code == 0)),
            "Incomplete monitored-item registration"
        );
    } else {
        ensure!(
            proof.acknowledgements.is_empty() && proof.publish_peak.is_none(),
            "Publish without subscription"
        );
    }
    match mode {
        Mode::ReadWindow | Mode::TooManyOperations => proof.window(mode, first.namespace)?,
        Mode::Delayed => ensure!(
            !proof.creates.is_empty(),
            "Missing delayed CreateMonitoredItems"
        ),
        Mode::Rejected => ensure!(
            proof.creates.len() == proof.statuses.len()
                && proof
                    .statuses
                    .iter()
                    .any(|s| s.contains(&BAD_NODE_ID_UNKNOWN)),
            "Missing original monitored-item rejection"
        ),
        Mode::Healthy | Mode::MalformedAckResults => {}
        Mode::Polling | Mode::Capacity | Mode::Uncorrelated => ensure!(
            proof.creates.is_empty() && proof.statuses.is_empty(),
            "Unexpected UA item creation"
        ),
    }
    Ok(())
}
