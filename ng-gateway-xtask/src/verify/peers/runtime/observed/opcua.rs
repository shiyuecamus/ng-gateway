//! Reduce the independent asyncua service stream without retaining repeating polls.
use crate::verify::evidence::{decode, records};
use anyhow::{ensure, Context, Result as AnyhowResult};
use base64::{engine::general_purpose::STANDARD, Engine};
use chrono::{DateTime, Utc};
use serde::{de::value::StrDeserializer, Deserialize, Serialize};
use serde_json::{Error as JsonError, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, path::Path, slice};

const BAD_NODE_ID_UNKNOWN: u32 = 0x8034_0000;
const BAD_SUBSCRIPTION_ID_INVALID: u32 = 0x8028_0000;
const BAD_SEQUENCE_NUMBER_UNKNOWN: u32 = 0x807a_0000;
const PUBLISH_ACK_LIMIT: usize = 64;

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum Mode {
    Commissioning,
    CommissioningUi,
    CommissioningTyped,
    CommissioningChannel,
    CommissioningSecure,
    #[serde(rename = "commissioningCA")]
    CommissioningCa,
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

/// Distinguish a request from the independent server callback and service reply.
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "event", rename_all = "camelCase", deny_unknown_fields)]
enum MethodFact {
    #[serde(rename = "methodRequest")]
    Request {
        object: String,
        method: String,
        inputs: Vec<(String, String)>,
    },
    #[serde(rename = "methodApplied")]
    Applied {
        object: String,
        value: i32,
    },
    WithheldCallResponse {
        request: u32,
        status: u32,
    },
    TypedEffect {
        object: String,
        left: i32,
        right: i32,
        serial: String,
        samples: Vec<u16>,
        label: Option<String>,
        mode: i32,
        vector: Vec<i32>,
        supplied: bool,
        bias: i32,
    },
    Reordered {
        fields: Vec<String>,
    },
    #[serde(rename = "methodResult")]
    Result {
        status: u32,
        outputs: Vec<(String, String)>,
    },
}

/// The service stream is discriminated by the independent peer's event tags.
#[derive(Deserialize)]
#[serde(untagged)]
enum Observation {
    Service(Event),
    Method(MethodFact),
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

/// Facts from a single monitored item on the initially empty channel.
/// A keep-alive or the call-level success flag cannot stand in for data.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Monitored {
    node: String,
    subscription: u32,
    item: u32,
    handle: u32,
    requested_sampling: f64,
    requested_queue: u32,
    discard_oldest: bool,
    sampling: f64,
    queue: u32,
    publishing: f64,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Notification {
    subscription: u32,
    sequence: u32,
    handle: u32,
    source: DateTime<Utc>,
    status: u32,
    r#type: String,
    value: i32,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Retired {
    subscription: u32,
    sequence: u32,
    status: u32,
    retired: bool,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Publication {
    requested: Option<f64>,
    item: Option<Monitored>,
    sent: Vec<Notification>,
    confirmed: Vec<Retired>,
}

impl Publication {
    fn verify(&self, mode: Mode, namespace: u16) -> AnyhowResult<()> {
        if mode != Mode::CommissioningChannel {
            ensure!(
                self.requested.is_none()
                    && self.item.is_none()
                    && self.sent.is_empty()
                    && self.confirmed.is_empty(),
                "Misplaced commissioning sample trace"
            );
            return Ok(());
        }
        let item = self
            .item
            .as_ref()
            .context("Missing monitored item response")?;
        ensure!(
            self.requested == Some(250.0)
                && item.node == format!("ns={namespace};s=First")
                && item.subscription > 0
                && item.item > 0
                && item.requested_sampling == 75.0
                && item.requested_queue == 4
                && item.discard_oldest
                && item.sampling == 250.0
                && item.publishing == 250.0
                && item.queue == 4,
            "Unverified sampling, publishing or monitored item identity"
        );
        ensure!(
            self.sent.len() == 2
                && self.confirmed.len() == 2
                && self.sent[0].source < self.sent[1].source,
            "Missing or repeated original and stimulated notifications"
        );
        for (i, expected) in [7, 1234].into_iter().enumerate() {
            let sample = &self.sent[i];
            let ack = &self.confirmed[i];
            ensure!(
                sample.subscription == item.subscription
                    && sample.handle == item.handle
                    && sample.sequence as usize == i + 1
                    && sample.r#type == "Int32"
                    && sample.status == 0
                    && sample.value == expected
                    && ack.subscription == sample.subscription
                    && ack.sequence == sample.sequence
                    && ack.status == 0
                    && ack.retired,
                "Uncorrelated OPC UA notification, quality or acknowledgement"
            );
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "camelCase", deny_unknown_fields)]
enum Event {
    RequestedPublishing { interval: f64 },
    NegotiatedItem(Monitored),
    SamplePublished(Notification),
    SampleAcknowledged(Retired),
    Ready(Start),
    ServerCertificate { der: String },
    Login { accepted: bool, certificate: String },
    GetEndpoints,
    FindServers,
    Browse { nodes: Vec<String> },
    ReceiveQueue { size: u32 },
    ReadValues { nodes: Vec<String> },
    ReadAttributes { items: Vec<(String, u32)> },
    ExternalChange { value: i32 },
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
    publication: Publication,
    server_certificate: Option<String>,
    client_certificates: Vec<String>,
    endpoints: usize,
    searches: usize,
    browsed: BTreeSet<String>,
    methods: Vec<MethodFact>,
    receive_peak: Option<u32>,
    publish_peak: Option<u32>,
    reads: BTreeSet<Vec<String>>,
    attributes: BTreeSet<(String, u32)>,
    external: Option<i32>,
    writes: Vec<String>,
    creates: Vec<Vec<String>>,
    statuses: Vec<Vec<u32>>,
    acknowledgements: Vec<Acknowledgement>,
    header_faults: u32,
    status_faults: u32,
}

impl Service {
    /// The independent service controls two different payloads and the exact
    /// point where the two Int32 fields exchange positions on the server.
    fn typed(&self, namespace: u16) -> AnyhowResult<()> {
        let object = format!("ns={namespace};s=Mixer");
        let method = format!("{object}.Adjust");
        let scalar = "Int32";
        let mut expected = Vec::new();
        for supplied in [false, true] {
            let label = if supplied { "'aux'" } else { "None" };
            let mode = if supplied { 1 } else { 7 };
            let vector = if supplied { vec![0, -2] } else { vec![1, 2, 3] };
            let bias = if supplied { 4 } else { 9 };
            let native=format!("MotionRequest(Position=MotionPoint(Left=-10, Right=25, Serial=9007199254740993), Samples=[1, 65535], Label={label})");
            let mut inputs = vec![
                ("ExtensionObject".into(), native.clone()),
                (scalar.into(), mode.to_string()),
                (scalar.into(), format!("{vector:?}")),
            ];
            if supplied {
                inputs.push((scalar.into(), bias.to_string()));
            }
            expected.push(MethodFact::Request {
                object: object.clone(),
                method: method.clone(),
                inputs,
            });
            expected.push(MethodFact::TypedEffect {
                object: object.clone(),
                left: -10,
                right: 25,
                serial: "9007199254740993".into(),
                samples: vec![1, 65535],
                label: supplied.then(|| "aux".to_owned()),
                mode,
                vector,
                supplied,
                bias,
            });
            expected.push(MethodFact::Result {
                status: 0,
                outputs: vec![
                    ("ExtensionObject".into(), native),
                    (scalar.into(), mode.to_string()),
                    (
                        scalar.into(),
                        if supplied { "[4, 2]" } else { "[10, 11, 12]" }.into(),
                    ),
                ],
            });
        }
        expected.push(MethodFact::Reordered {
            fields: vec!["Right".into(), "Left".into(), "Serial".into()],
        });
        let roots = BTreeSet::from([
            "i=85".to_owned(),
            object,
            method,
            format!("ns={namespace};i=1"),
            format!("ns={namespace};i=2"),
            format!("ns={namespace};i=4"),
        ]);
        ensure!(
            self.methods == expected
                && self.writes.is_empty()
                && self.searches == 0
                && self.endpoints == 3
                && self.browsed == roots
                && self.reads == BTreeSet::from([vec![format!("ns={namespace};s=First")]]),
            "Typed Method order, closure, optional omission, arguments or execution count changed"
        );
        Ok(())
    }
    /// Bind the original operations and two false-positive challenges to the independent peer.
    fn commissioning(&self, namespace: u16, mode: Mode) -> AnyhowResult<()> {
        let pump = format!("ns={namespace};s=PumpA");
        let first = format!("ns={namespace};s=First");
        let second = format!("ns={namespace};s=Second");
        ensure!(
            self.endpoints > 0
                && self.searches == 1
                && self.browsed.contains(&pump)
                && self.writes == slice::from_ref(&first)
                && self.reads.iter().flatten().any(|node| node == &second)
                && self.reads.iter().flatten().any(|node| node == &first),
            "Missing native browse, single point write or production feedback"
        );
        let expected = [
            MethodFact::Request {
                object: pump.clone(),
                method: format!("{pump}.Apply"),
                inputs: vec![
                    ("Int32".into(), "53".into()),
                    ("Boolean".into(), "True".into()),
                ],
            },
            MethodFact::Applied {
                object: pump.clone(),
                value: 53,
            },
            MethodFact::Result {
                status: 0,
                outputs: vec![
                    ("UInt64".into(), "9007199254740993".into()),
                    ("Int32".into(), "53".into()),
                ],
            },
            MethodFact::Request {
                object: pump.clone(),
                method: format!("{pump}.Reset"),
                inputs: Vec::new(),
            },
            MethodFact::Applied {
                object: pump.clone(),
                value: 0,
            },
            MethodFact::Result {
                status: 0,
                outputs: Vec::new(),
            },
            MethodFact::Request {
                object: pump.clone(),
                method: format!("{pump}.Apply"),
                inputs: vec![
                    ("Int32".into(), "99".into()),
                    ("Boolean".into(), "False".into()),
                ],
            },
            MethodFact::Applied {
                object: pump.clone(),
                value: 0,
            },
            MethodFact::Result {
                status: 0,
                outputs: vec![
                    ("UInt64".into(), "9007199254740993".into()),
                    ("Int32".into(), "0".into()),
                ],
            },
            MethodFact::Request {
                object: pump.clone(),
                method: format!("{pump}.Reset"),
                inputs: Vec::new(),
            },
            MethodFact::Applied {
                object: pump.clone(),
                value: 0,
            },
            MethodFact::Result {
                status: 0,
                outputs: Vec::new(),
            },
        ];
        if mode == Mode::CommissioningUi {
            let Some((
                MethodFact::WithheldCallResponse {
                    request: 1..,
                    status: 0,
                },
                body,
            )) = self.methods.split_last()
            else {
                anyhow::bail!(
                    "Expected a successful second service result with the response withheld"
                );
            };
            let lost = [
                MethodFact::Request {
                    object: pump.clone(),
                    method: format!("{pump}.Apply"),
                    inputs: vec![
                        ("Int32".into(), "71".into()),
                        ("Boolean".into(), "True".into()),
                    ],
                },
                MethodFact::Applied {
                    object: pump,
                    value: 71,
                },
                MethodFact::Result {
                    status: 0,
                    outputs: vec![
                        ("UInt64".into(), "9007199254740993".into()),
                        ("Int32".into(), "71".into()),
                    ],
                },
            ];
            ensure!(
                body.strip_prefix(&expected[..3]) == Some(lost.as_slice()),
                "Unexpected UA method after lost response or restart"
            );
        } else {
            ensure!(
                self.methods == expected,
                "Unexpected ordered UA method effects"
            );
        }
        Ok(())
    }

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
            Event::RequestedPublishing { interval } => ensure!(
                self.publication.requested.replace(interval).is_none() && self.creates.is_empty(),
                "Repeated or late subscription"
            ),
            Event::NegotiatedItem(item) => ensure!(
                self.publication.requested.is_some()
                    && self.creates.len() == 1
                    && self.publication.item.replace(item).is_none(),
                "Unbound monitored item"
            ),
            Event::SamplePublished(entry) => {
                ensure!(
                    self.publication.item.is_some() && self.publication.sent.len() < 2,
                    "Missing monitored item or excess notifications"
                );
                self.publication.sent.push(entry);
            }
            Event::SampleAcknowledged(entry) => {
                ensure!(
                    self.publication.confirmed.len() < self.publication.sent.len(),
                    "OPC UA acknowledgement preceded its notification"
                );
                self.publication.confirmed.push(entry);
            }
            Event::ServerCertificate { der } => {
                ensure!(
                    self.starts.len() == 1
                        && self.server_certificate.is_none()
                        && self.endpoints == 0
                        && der.len() <= 90000
                        && !der.is_empty(),
                    "Invalid OPC UA station certificate"
                );
                self.server_certificate = Some(hex::encode(Sha256::digest(STANDARD.decode(&der)?)));
            }
            Event::Login {
                accepted,
                certificate,
            } => {
                ensure!(
                    self.server_certificate.is_some()
                        && self.client_certificates.len() < 2
                        && accepted
                        && super::is_sha256(&certificate)
                        && self.reads.is_empty()
                        && (self.client_certificates.is_empty() || !self.browsed.is_empty()),
                    "Unrelated, rejected or premature OPC UA sign-in"
                );
                self.client_certificates.push(certificate);
            }
            Event::ExternalChange { value } => {
                ensure!(
                    self.external.replace(value).is_none()
                        && self.creates.len() == 1
                        && self.writes.is_empty(),
                    "Unbound or repeated OPC UA reference stimulus"
                );
            }
            Event::GetEndpoints => self.endpoints += 1,
            Event::FindServers => self.searches += 1,
            Event::Browse { nodes } => {
                ensure!(
                    self.server_certificate.is_none() || self.client_certificates.len() == 1,
                    "Secure browsing requires exactly one temporary session"
                );
                ensure!(
                    !nodes.is_empty() && nodes.len() <= 1024,
                    "Invalid Browse batch"
                );
                self.browsed.extend(nodes);
                ensure!(self.browsed.len() <= 4096, "Excessive Browse scope");
            }
            Event::ReadAttributes { items } => {
                ensure!(
                    !items.is_empty() && items.len() <= 1024,
                    "Invalid UA metadata read length"
                );
                for (node, attribute) in items {
                    ensure!(
                        matches!(attribute, 14..=19),
                        "An unrelated attribute entered the variable discovery trace"
                    );
                    self.nodes(slice::from_ref(&node))?;
                    self.attributes.insert((node, attribute));
                }
                ensure!(
                    self.attributes.len() <= 4096,
                    "Excessive discovery attribute scope"
                );
            }
            Event::ReadValues { nodes } => {
                ensure!(
                    self.server_certificate.is_none() || self.client_certificates.len() == 2,
                    "Unexpected process read in a secure temporary session"
                );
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
    records(path, |_, text| match decode(text.as_bytes())? {
        Observation::Service(event) => service.observe(event),
        Observation::Method(fact) => {
            ensure!(
                service
                    .starts
                    .last()
                    .is_some_and(|start| matches!(start.mode,Mode::Commissioning|Mode::CommissioningUi|Mode::CommissioningTyped))
                    // Two successful changes, one no-effect challenge, one repeated
                    // clear. Each has a request, observed effect, and service result.
                    && service.methods.len() < 4 * 3,
                "Unsolicited or repeated OPC UA method"
            );
            service.methods.push(fact);
            Ok(())
        }
    })?;
    ensure!(!service.starts.is_empty(), "Missing asyncua service");
    Ok(serde_json::to_value(service)?)
}

pub(super) fn verify(args: &[&str], library: &Value, payload: &Value) -> AnyhowResult<()> {
    let name = match args {
        [_, name] if !matches!(*name, "commissioningSecure" | "commissioningCA") => name,
        [_, name, path]
            if matches!(*name, "commissioningSecure" | "commissioningCA")
                && Path::new(path).is_absolute()
                && Path::new(path).ends_with("opcua-enrollment") =>
        {
            name
        }
        _ => anyhow::bail!("Missing or misdirected server scenario"),
    };
    let proof = Service::deserialize(payload)?;
    let first = proof.starts.first().context("Missing OPC UA startup")?;
    let mode = first.mode;
    proof.publication.verify(mode, first.namespace)?;
    let positive = matches!(mode, Mode::Healthy | Mode::Polling);
    let subscribe = matches!(
        mode,
        Mode::Healthy | Mode::MalformedAckResults | Mode::CommissioningChannel
    );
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
    let commissioned = matches!(mode, Mode::Commissioning | Mode::CommissioningUi);
    ensure!(
        (mode == Mode::CommissioningChannel) == proof.external.is_some(),
        "Misplaced station stimulus"
    );
    if commissioned
        || matches!(
            mode,
            Mode::CommissioningSecure | Mode::CommissioningTyped | Mode::CommissioningChannel
        )
    {
        for key in ["First", "Second"] {
            let node = format!("ns={};s={key}", first.namespace);
            for code in 14..=19 {
                ensure!(
                    proof.attributes.contains(&(node.clone(), code)),
                    "Missing discovery metadata for {key} attribute {code}"
                );
            }
        }
    } else {
        ensure!(proof.attributes.is_empty(), "Unrequested variable metadata");
    }
    if matches!(mode, Mode::CommissioningSecure | Mode::CommissioningCa) {
        let server = proof
            .server_certificate
            .as_ref()
            .context("No peer certificate")?;
        ensure!(
            super::is_sha256(server)
                && proof.writes.is_empty()
                && proof.methods.is_empty()
                && proof.statuses.is_empty()
                && proof.creates.is_empty()
                && proof.acknowledgements.is_empty()
                && proof.publish_peak.is_none()
                && proof.receive_peak.is_none(),
            "Unexpected protected station traffic"
        );
        if mode == Mode::CommissioningCa {
            ensure!(
                proof.searches == 0
                    && proof.endpoints == 5
                    && proof.client_certificates.is_empty()
                    && proof.browsed.is_empty()
                    && proof.reads.is_empty(),
                "Untrusted endpoint received credentials or service operations"
            );
        } else {
            let [trial, formal] = proof.client_certificates.as_slice() else {
                anyhow::bail!("Missing trial and production identities");
            };
            ensure!(
                super::is_sha256(trial)
                    && trial == formal
                    && trial != server
                    && proof.endpoints == 3
                    && proof.searches == 1
                    && proof.browsed.contains("i=85")
                    && proof.reads
                        == BTreeSet::from([vec![format!("ns={};s=First", first.namespace)]]),
                "Protected station, identity or observation did not match the reviewed scope"
            );
        }
        return Ok(());
    }
    ensure!(
        proof.server_certificate.is_none() && proof.client_certificates.is_empty(),
        "Unexpected authenticated station"
    );
    if mode == Mode::CommissioningChannel {
        ensure!(
            proof.external == Some(1234)
                && proof.searches == 1
                && proof.endpoints == 3
                && proof.browsed == BTreeSet::from(["i=85".to_owned()])
                && proof.methods.is_empty()
                && proof.creates == [vec![format!("ns={};s=First", first.namespace)]],
            "The in-service observer changed its connection, membership or scope"
        );
    } else if !commissioned && mode != Mode::CommissioningTyped {
        ensure!(
            proof.browsed.is_empty()
                && proof.methods.is_empty()
                && proof.endpoints == 0
                && proof.searches == 0,
            "Unexpected commissioning traffic"
        );
    }
    if mode == Mode::CommissioningTyped {
        proof.typed(first.namespace)?;
    } else if commissioned {
        proof.commissioning(first.namespace, mode)?;
    } else if positive {
        proof.reindex(mode)?;
    } else {
        ensure!(
            proof.writes.is_empty(),
            "Control during a read-only or failing UA journey"
        );
    }
    if !matches!(
        mode,
        Mode::Polling
            | Mode::ReadWindow
            | Mode::TooManyOperations
            | Mode::Commissioning
            | Mode::CommissioningUi
            | Mode::CommissioningTyped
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
        Mode::Healthy | Mode::MalformedAckResults | Mode::CommissioningChannel => {}
        Mode::Polling
        | Mode::Capacity
        | Mode::Uncorrelated
        | Mode::Commissioning
        | Mode::CommissioningUi
        | Mode::CommissioningSecure
        | Mode::CommissioningCa
        | Mode::CommissioningTyped => ensure!(
            proof.creates.is_empty() && proof.statuses.is_empty(),
            "Unexpected UA item creation"
        ),
    }
    Ok(())
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub(super) enum Stage {
    Restricted,
    Granted,
    Resubscribed,
    Regranted,
    Station101,
    Station110,
    Revoked,
    Applied,
    Cleared,
}

#[derive(Default)]
pub(super) struct Readbacks {
    server: Option<(String, u16)>,
}

impl Readbacks {
    /// Bind every value, AccessLevel and UserAccessLevel to the same namespace on one gateway.
    pub(super) fn record(&mut self, args: &[String], payload: &Value) -> AnyhowResult<Stage> {
        let [url, namespace, target, mode] = args else {
            anyhow::bail!("Expected commissioning readback arguments")
        };
        let stage = Stage::deserialize(StrDeserializer::<JsonError>::new(
            mode.strip_prefix("commission-")
                .context("Missing commissioning mode")?,
        ))?;
        let (node, expected) = match stage {
            Stage::Restricted | Stage::Resubscribed | Stage::Revoked => ("setpoint", [29, 1, 1]),
            Stage::Granted | Stage::Regranted => ("setpoint", [29, 3, 3]),
            Stage::Applied => ("feedback", [53, 1, 1]),
            Stage::Cleared => ("feedback", [0, 1, 1]),
            Stage::Station101 => ("supplement_101", [1, 1, 1]),
            Stage::Station110 => ("supplement_110", [1, 1, 1]),
        };
        let index = u16::deserialize(&payload["index"])?;
        let station = matches!(stage, Stage::Station101 | Stage::Station110);
        let parent = if station {
            "iec104-read-supplement-gi/Independent interrogation RTU"
        } else {
            "Commissioned pumps/Bench actuators"
        };
        let values = if station {
            serde_json::json!([true, 1, 1])
        } else {
            serde_json::json!(expected)
        };
        ensure!(
            url.strip_prefix("opc.tcp://127.0.0.1:")
                .and_then(|s| s.strip_suffix('/'))
                .is_some_and(super::port)
                && namespace == "urn:ng:commissioning:points"
                && target == &format!("{parent}/{node}")
                && index != 0
                && payload["node"] == *target
                && payload["namespace"] == *namespace
                && payload["mode"] == *mode
                && <[u32; 3]>::deserialize(&payload["status"])? == [0; 3]
                && payload["values"] == values,
            "Unbound or unsuccessful commissioning readback for {stage:?}"
        );
        let (endpoint, namespace_index) = self.server.get_or_insert_with(|| (url.clone(), index));
        ensure!(
            endpoint == url && *namespace_index == index,
            "Commissioning gateway changed during the journey"
        );
        Ok(stage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lost_response_requires_the_effect_and_forbids_a_repeat() -> AnyhowResult<()> {
        let peer = "ns=2;s=PumpA";
        let mut proof = Service {
            endpoints: 1,
            searches: 1,
            browsed: BTreeSet::from([peer.to_owned()]),
            writes: vec!["ns=2;s=First".into()],
            reads: BTreeSet::from([vec!["ns=2;s=First".into(), "ns=2;s=Second".into()]]),
            ..Service::default()
        };
        for sample in [53, 71] {
            proof.methods.extend(serde_json::from_value::<Vec<MethodFact>>(json!([
                {"event":"methodRequest","object":peer,"method":"ns=2;s=PumpA.Apply","inputs":[["Int32",sample.to_string()],["Boolean","True"]]},
                {"event":"methodApplied","object":peer,"value":sample},
                {"event":"methodResult","status":0,"outputs":[["UInt64","9007199254740993"],["Int32",sample.to_string()]]}
            ]))?);
        }
        let check = |s: &Service| s.commissioning(2, Mode::CommissioningUi);
        assert!(check(&proof).is_err());
        proof.methods.push(serde_json::from_value(
            json!({"event":"withheldCallResponse","request":42,"status":0}),
        )?);
        check(&proof)?;
        proof.methods.push(MethodFact::Applied {
            object: peer.into(),
            value: 71,
        });
        assert!(check(&proof).is_err());
        proof.methods.pop();
        proof.methods.remove(4);
        assert!(check(&proof).is_err());
        Ok(())
    }

    #[test]
    fn acknowledged_but_missing_or_misrouted_samples_never_satisfy_the_station() -> AnyhowResult<()>
    {
        let proof = json!({
            "requested":250,
            "item":{"node":"ns=2;s=First","subscription":78,"item":37,"handle":108,
                "requestedSampling":75,"requestedQueue":4,"discardOldest":true,
                "sampling":250,"queue":4,"publishing":250},
            "sent":[
                {"subscription":78,"sequence":1,"handle":108,"source":"2026-01-01T01:02:03Z","status":0,"type":"Int32","value":7},
                {"subscription":78,"sequence":2,"handle":108,"source":"2026-01-01T01:02:04Z","status":0,"type":"Int32","value":1234}],
            "confirmed":[{"subscription":78,"sequence":1,"status":0,"retired":true},
                {"subscription":78,"sequence":2,"status":0,"retired":true}]});
        let check =
            |value: &Value| Publication::deserialize(value)?.verify(Mode::CommissioningChannel, 2);
        check(&proof)?;
        for (path, different) in [
            ("/item/sampling", json!(75)),
            ("/item/node", json!("ns=3;s=First")),
            ("/sent/1/handle", json!(109)),
            ("/sent/1/status", json!(0x480u32)),
            ("/sent/1/source", proof["sent"][0]["source"].clone()),
            ("/sent/1/sequence", json!(3)),
            ("/confirmed/1/subscription", json!(44)),
            ("/confirmed/0/retired", json!(false)),
            ("/sent", json!([])),
        ] {
            let mut row = proof.clone();
            *row.pointer_mut(path).context("Missing test field")? = different;
            assert!(check(&row).is_err(), "{path}");
        }
        Ok(())
    }
}
