//! Match every selected sample to a published generation and a Kafka fragment.
use super::{field, positive, stamp, wire_state};
use crate::verify::{evidence::records, gateway::number};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

const MAX_ROWS: u64 = 65_536;
const MAX_POINTS: u64 = 2_000_000;
type Generation = (u64, u64);
type Slot = (Generation, u64, u64);
type Sink = (u64, u64);
type Frame = (u64, u64, usize, [u8; 32]);

#[derive(Clone, Copy, PartialEq, Eq)]
struct State {
    semantic: u64,
    revision: u64,
    received: u64,
    changed: u64,
    status: u8,
}
impl State {
    fn append(
        self,
        hash: &mut Sha256,
        point: u64,
        register: u64,
        origin: Generation,
    ) -> AnyhowResult<()> {
        hash.update(i32::try_from(point)?.to_be_bytes());
        hash.update(u16::try_from(register)?.to_be_bytes());
        for value in [origin.0, origin.1, self.received, self.changed] {
            hash.update(value.to_be_bytes());
        }
        hash.update([self.status]);
        Ok(())
    }
}

struct Revision {
    publication: usize,
    state: State,
    admitted: bool,
    physical: bool,
    retained: bool,
    replaced: Option<(Sink, u64, u64)>,
}
struct Publication {
    origin: Generation,
    version: u64,
    timestamp: u64,
    physical: usize,
}
struct Event {
    kind: String,
    owner: Sink,
    clock: u64,
    entries: Vec<[u64; 13]>,
}
#[derive(Default)]
struct Assembly {
    last: BTreeMap<u64, u64>,
    sources: BTreeMap<Generation, u64>,
    sinks: BTreeMap<Generation, Sink>,
    desired: BTreeMap<(Sink, Slot), State>,
}
pub(super) struct History {
    count: usize,
    publications: Vec<Publication>,
    slots: BTreeMap<Slot, ((u64, u64), Vec<Revision>)>,
    pending: BTreeMap<Frame, (Sink, Generation)>,
    owners: BTreeMap<Sink, String>,
    routes: BTreeMap<Generation, String>,
    fragments: usize,
    pub(super) observer: Value,
}

impl History {
    pub(super) fn read(path: &Path, count: usize) -> AnyhowResult<Self> {
        ensure!((1..=1000).contains(&count), "Invalid mapped point budget");
        let mut graph = Self {
            count,
            publications: Vec::new(),
            slots: BTreeMap::new(),
            pending: BTreeMap::new(),
            owners: BTreeMap::new(),
            routes: BTreeMap::new(),
            fragments: 0,
            observer: Value::Null,
        };
        let mut assembly = Assembly::default();
        let mut current: Option<Event> = None;
        let mut expanded = 0;
        let mut remaining = 0;
        records(path, |index, text| {
            ensure!(text.len() < 512, "Oversized mapped delivery row");
            let mut parts = text.split('\t');
            let kind = parts.next().context("Missing owner event")?;
            let fields = parts.map(number).collect::<AnyhowResult<Vec<_>>>()?;
            if index == 1 {
                let [n, capacity, width] = fields.as_slice() else {
                    anyhow::bail!("Invalid owner schema")
                };
                ensure!(
                    text.len() < 96
                        && kind == "mapped-delivery-v1"
                        && (1..=MAX_ROWS).contains(n)
                        && *capacity == MAX_ROWS
                        && (1..=256).contains(width),
                    "Invalid mapped witness arena"
                );
                graph.observer =
                    json!({"rows":n,"row_layout_bytes":width,"arena_layout_bytes":capacity*width});
                remaining = *n;
                return Ok(());
            }
            ensure!(remaining > 0, "Excess owner events");
            remaining -= 1;
            if kind == "points" {
                let row: [u64; 13] = fields
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("Missing mapped span fields"))?;
                let [point, slot, generation, register, n, semantic, revision, received, changed, config, session, prior, state] =
                    row;
                ensure!(
                    n > 0
                        && n <= count as u64
                        && register <= count as u64 - n
                        && point > 0
                        && point <= (1 << 31) - n
                        && slot <= (1 << 32) - n
                        && generation > 0
                        && generation < 1 << 32
                        && config > 0
                        && session > 0
                        && revision > 0
                        && semantic > 0
                        && prior <= revision
                        && received > 0
                        && received < 1 << 63
                        && changed > 0
                        && changed < 1 << 63
                        && state <= 2,
                    "Invalid mapped generation"
                );
                expanded += n;
                ensure!(expanded <= MAX_POINTS, "Mapped trace exceeds point budget");
                current.as_mut().context("Unowned point")?.entries.push(row);
            } else {
                if let Some(event) = current.take() {
                    graph.apply(&mut assembly, event)?;
                }
                ensure!(
                    matches!(kind, "publish" | "select" | "admit")
                        && fields.len() == if kind == "admit" { 2 } else { 3 }
                        && !fields.contains(&0),
                    "Invalid mapped owner"
                );
                current = Some(Event {
                    kind: kind.to_owned(),
                    owner: (fields[0], fields[1]),
                    clock: fields.get(2).copied().unwrap_or(0),
                    entries: Vec::new(),
                });
            }
            Ok(())
        })?;
        ensure!(remaining == 0, "Truncated mapped owner trace");
        graph.apply(&mut assembly, current.context("No mapped owner event")?)?;
        ensure!(
            !graph.publications.is_empty() && !graph.pending.is_empty(),
            "Missing physical input or destination selections"
        );
        Ok(graph)
    }

    fn apply(&mut self, assembly: &mut Assembly, event: Event) -> AnyhowResult<()> {
        let (owner, axis) = event.owner;
        let publish = event.kind == "publish";
        if publish {
            ensure!(
                assembly.last.insert(owner, axis).is_none_or(|v| v < axis),
                "Non-monotonic publication"
            );
        }
        let mut seen = BTreeSet::new();
        let mut hash = Sha256::new();
        let mut first = None;
        let mut source = None;
        for [point, slot, generation, value, n, semantic, revision, received, changed, config, session, prior, status] in
            event.entries
        {
            let origin = (config, session);
            let state = State {
                semantic,
                revision,
                received,
                changed,
                status: u8::try_from(status)?,
            };
            for delta in 0..n {
                let register = value + delta;
                let key = (origin, slot + delta, generation);
                ensure!(
                    seen.insert(register),
                    "Repeated point in mapped owner event"
                );
                let (identity, history) = self
                    .slots
                    .entry(key)
                    .or_insert_with(|| ((point + delta, register), Vec::new()));
                ensure!(
                    *identity == (point + delta, register),
                    "Point slot changed business identity"
                );
                if publish {
                    ensure!(
                        *assembly.sources.entry(origin).or_insert(owner) == owner
                            && assembly.sources.len() <= 2
                            && source.replace(origin).is_none_or(|old| old == origin),
                        "Unexpected source activation"
                    );
                    ensure!(
                        status == 0
                            && prior == history.last().map_or(0, |r| r.state.revision)
                            && (prior == 0 || prior.checked_add(1) == Some(revision)),
                        "Missing, reordered or duplicate authoritative point revision"
                    );
                    history.push(Revision {
                        publication: self.publications.len(),
                        state,
                        admitted: false,
                        physical: false,
                        retained: false,
                        replaced: None,
                    });
                    continue;
                }
                let idx = history
                    .binary_search_by_key(&revision, |r| r.state.revision)
                    .map_err(|_| {
                        anyhow::anyhow!("Destination selected a revision never published")
                    })?;
                let current = &history[idx];
                let original = current.state;
                ensure!(
                    original.received == received
                        && if status == 0 {
                            state == original
                        } else {
                            semantic >= original.semantic && changed >= original.changed
                        },
                    "Destination lost original physical evidence"
                );
                let prior_state = assembly.desired.get(&(event.owner, key)).copied();
                if event.kind == "admit" {
                    ensure!(
                        *assembly.sinks.entry(origin).or_insert(event.owner) == event.owner
                            && prior_state.map_or(0, |s| s.revision) == prior,
                        "Missing actual destination predecessor"
                    );
                    if let Some(old) = prior_state.filter(|s| s.revision != revision) {
                        let version = self.publications[current.publication].version;
                        let position = history
                            .binary_search_by_key(&old.revision, |r| r.state.revision)
                            .map_err(|_| anyhow::anyhow!("Missing previous admission"))?;
                        let previous = &mut history[position];
                        ensure!(
                            version > self.publications[previous.publication].version,
                            "Regressing desired observation"
                        );
                        if !previous.physical && !previous.retained {
                            previous.replaced = Some((event.owner, version, revision));
                        }
                    }
                    assembly.desired.insert((event.owner, key), state);
                    history[idx].admitted = true;
                } else {
                    ensure!(
                        prior_state == Some(state),
                        "Native attempt bypassed the admitted latest point"
                    );
                    ensure!(
                        source.replace(origin).is_none_or(|old| old == origin),
                        "Selection crossed origin epochs"
                    );
                    first.get_or_insert(point + delta);
                    state.append(&mut hash, point + delta, register, origin)?;
                    let row = &mut history[idx];
                    if status == 0 {
                        ensure!(!row.physical, "Repeated physical selection");
                        row.physical = true;
                        self.publications[row.publication].physical += 1;
                    } else {
                        row.retained = true;
                    }
                }
            }
        }
        ensure!(
            self.slots.len() <= 2 * self.count,
            "Unexpected source roster"
        );
        if publish {
            ensure!(
                seen.len() == self.count,
                "Physical collection did not commit the registered device"
            );
            self.publications.push(Publication {
                origin: source.context("Missing source epoch")?,
                version: axis,
                timestamp: event.clock,
                physical: 0,
            });
        } else if event.kind == "select" {
            let identity = (
                event.clock,
                first.context("Empty native selection")?,
                seen.len(),
                hash.finalize().into(),
            );
            ensure!(
                self.pending
                    .insert(
                        identity,
                        (event.owner, source.context("Unowned selection")?)
                    )
                    .is_none(),
                "Repeated selection"
            );
        }
        Ok(())
    }

    pub(super) fn broker(
        &mut self,
        route: &str,
        timestamp: u64,
        values: &[Value],
    ) -> AnyhowResult<()> {
        let mut hash = Sha256::new();
        ensure!(
            matches!(route, "a" | "b") && !values.is_empty(),
            "Invalid Kafka route"
        );
        for sample in values {
            let status = wire_state(sample)?;
            let point = positive(sample, "pointId")?;
            let raw = field(sample, "value")?;
            let origin = &sample["origin"];
            ensure!(
                ["sourceId", "sourceEpoch"]
                    .iter()
                    .all(|&k| origin.get(k) == Some(&Value::Null))
                    && sample["valueType"] == 4
                    && sample["pointKey"] == format!("p1-0-{raw}")
                    && raw < self.count as u64,
                "Invalid mapped sample origin or UInt16"
            );
            let time = if status == 0 {
                json!({"time":sample["receivedTime"],"origin":"gatewayReceived","fallback":{"kind":"unavailable","status":"notProvided"}})
            } else {
                json!({"time":sample["stateChangedAt"],"origin":"gatewayStateChanged","fallback":null})
            };
            ensure!(
                sample["sourceQuality"] == json!({"validity":"unknown","raw":null,"test":null})
                    && ["sourceTime", "timeQuality", "protocolTime"]
                        .iter()
                        .all(|&k| sample.get(k) == Some(&Value::Null))
                    && sample["sourceTimeStatus"] == "notProvided"
                    && sample["dataTime"] == time,
                "Mapped broker changed physical quality or time evidence"
            );
            let epoch = |key: &str| -> AnyhowResult<u64> {
                let value = origin[key].as_str().context("Missing epoch")?;
                let n = number(value)?;
                ensure!(n > 0 && n.to_string() == value, "Invalid epoch");
                Ok(n)
            };
            let wire = State {
                semantic: 0,
                revision: 0,
                status,
                received: stamp(&sample["receivedTime"])?,
                changed: stamp(&sample["stateChangedAt"])?,
            };
            wire.append(
                &mut hash,
                point,
                raw,
                (epoch("configEpoch")?, epoch("sessionEpoch")?),
            )?;
        }
        let key = (
            timestamp,
            positive(&values[0], "pointId")?,
            values.len(),
            hash.finalize().into(),
        );
        let (owner, origin) = self.pending.remove(&key).with_context(|| {
            format!("Kafka route {route} did not preserve an exact host selection at {timestamp}")
        })?;
        ensure!(
            self.owners.entry(owner).or_insert_with(|| route.to_owned()) == route
                && self
                    .routes
                    .entry(origin)
                    .or_insert_with(|| route.to_owned())
                    == route,
            "Mismatched mapped route"
        );
        self.fragments += 1;
        Ok(())
    }

    pub(super) fn finish(self) -> AnyhowResult<Value> {
        ensure!(
            self.pending.is_empty(),
            "A selected native mapped fragment never reached Kafka"
        );
        ensure!(
            self.routes.len() == 2 && self.routes.values().collect::<BTreeSet<_>>().len() == 2,
            "Missing a route origin"
        );
        let mut routes = BTreeMap::<&str, Totals>::new();
        for ((origin, slot, generation), ((_, register), history)) in self.slots {
            let name = self
                .routes
                .get(&origin)
                .context("A source never reached Kafka")?;
            let row = routes.entry(name).or_default();
            let mut successor: Option<(u64, u64, u64)> = None;
            let mut terminal = None;
            let mut readback = None;
            for item in history.iter().rev() {
                let point = item.state;
                let revision = point.revision;
                let version = self.publications[item.publication].version;
                row.published_points += 1;
                if item.physical || item.retained {
                    let kind = if item.physical {
                        row.broker_physical_points += 1;
                        "physical"
                    } else {
                        row.broker_retained_points += 1;
                        "retained"
                    };
                    readback = Some((version, revision, point.received, kind));
                } else {
                    let (Some(next), Some(confirmed)) = (successor, readback) else {
                        anyhow::bail!(
                            "Kafka route {name} lost the final revision of register {register}"
                        )
                    };
                    if item.admitted {
                        ensure!(
                            item.replaced.is_some(),
                            "Register left sink without a verified replacement"
                        );
                        row.superseded_in_ledger += 1;
                    } else {
                        row.superseded_at_source += 1;
                    }
                    let proof = (
                        slot,
                        generation,
                        register,
                        origin,
                        version,
                        revision,
                        point.received,
                        next,
                        item.replaced,
                        confirmed,
                    );
                    row.replacements.update(serde_json::to_vec(&proof)?);
                    if row.replacement_examples.len() < 4 {
                        let mut example = json!({"register":register,"slot":slot,"generation":generation,"config":origin.0,"session":origin.1,
                            "source_revision":revision,"next_source_revision":next.1,"broker_revision":confirmed.1,
                            "owner":if item.admitted{"sink"}else{"source"},"broker_evidence":confirmed.3});
                        if let Some(((instance, route), _, replacement)) = item.replaced {
                            example["sink_instance"] = json!(instance);
                            example["route_generation"] = json!(route);
                            example["sink_successor_revision"] = json!(replacement);
                        }
                        row.replacement_examples
                            .insert(row.replacement_examples.len() + 1, example);
                    }
                }
                if terminal.is_none() {
                    terminal = readback;
                }
                successor = Some((version, revision, point.received));
            }
            row.final_points += 1;
            row.endpoints.update(serde_json::to_vec(&(
                slot,
                generation,
                register,
                origin,
                terminal.context("Missing final readback")?,
            ))?);
        }
        for publication in self.publications {
            let row = routes
                .get_mut(self.routes[&publication.origin].as_str())
                .context("Missing mapped destination")?;
            row.physical_publications += 1;
            row.complete_publications += usize::from(publication.physical == self.count);
            row.final_source_version = publication.version;
            row.final_source_timestamp_ms = publication.timestamp;
        }
        for totals in routes.values_mut() {
            ensure!(
                totals.final_points == self.count
                    && totals.complete_publications > 0
                    && totals.published_points
                        == totals.broker_physical_points
                            + totals.broker_retained_points
                            + totals.superseded_at_source
                            + totals.superseded_in_ledger,
                "Incomplete Kafka point accounting"
            );
            totals.replacement_sha256 = hex::encode(totals.replacements.finalize_reset());
            totals.final_readback_sha256 = hex::encode(totals.endpoints.finalize_reset());
        }
        Ok(json!({"routes":routes,"observer":self.observer,"broker_fragments":self.fragments}))
    }
}

#[derive(Default, Serialize)]
struct Totals {
    published_points: usize,
    broker_physical_points: usize,
    broker_retained_points: usize,
    superseded_at_source: usize,
    superseded_in_ledger: usize,
    final_points: usize,
    complete_publications: usize,
    physical_publications: usize,
    final_source_version: u64,
    final_source_timestamp_ms: u64,
    replacement_sha256: String,
    final_readback_sha256: String,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    replacement_examples: BTreeMap<usize, Value>,
    #[serde(skip)]
    replacements: Sha256,
    #[serde(skip)]
    endpoints: Sha256,
}
