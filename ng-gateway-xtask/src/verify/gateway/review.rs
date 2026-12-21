//! Independent checks on the compact record. The report cannot choose its matrix or baseline.
use super::{
    acquisition::Workload as Host,
    assembly::{Graph, Product},
    attempts::{Admission, PAIRS},
    ingress,
    matrix::{Coordinate, Group, Matrix},
    mqtt::Workload,
    observation::{Clock, Identity, Ingress, Mqtt, Preparation, Resources, Span, State},
    reference,
    samples::PhysicalChannel,
    snapshot,
    staging::{catalog, Overlay},
    thermal::History,
    trials::count,
    workbook::{self, Originals},
    Role, MEASUREMENT_NS,
};
use crate::{
    build_artifacts,
    package::native::Target,
    verify::{
        evidence::Fingerprint,
        terminal::{ExitPolicy, ProcessFacts, TerminalState},
        Comparison,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Build<'a> {
    role: Role,
    #[serde(borrow)]
    products: BTreeMap<Product, Fingerprint<'a>>,
    #[serde(borrow)]
    events_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    metadata_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    terminal_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    source_sha256: Option<Fingerprint<'a>>,
}

impl Build<'_> {
    pub(super) fn check(
        &self,
        graph: Graph,
        role: Role,
        terminals: &mut BTreeSet<String>,
    ) -> AnyhowResult<()> {
        let expected = graph.members();
        ensure!(
            self.role == role
                && self.products.len() == expected.len()
                && expected.iter().all(|p| self.products.contains_key(p))
                && self.products.values().collect::<BTreeSet<_>>().len() == expected.len()
                && self.source_sha256.is_some() == (role == Role::Baseline),
            "Wrong product graph or build evidence"
        );
        ensure!(
            self.events_sha256 != self.metadata_sha256
                && terminals.insert(<&str>::from(self.terminal_sha256).to_owned()),
            "Reused compilation receipt"
        );
        Ok(())
    }

    fn check_group(&self, group: &Value, variant: &str) -> AnyhowResult<()> {
        ensure!(
            BTreeMap::<Product, Fingerprint<'_>>::deserialize(&group["products"][variant])?
                == self.products
                && Fingerprint::try_from(&group["cargo_events_sha256"][variant])?
                    == self.events_sha256,
            "Different product selection or compiler events for {variant}"
        );
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Assembly<'a> {
    #[serde(borrow)]
    candidate: BTreeMap<Graph, Build<'a>>,
    #[serde(borrow)]
    baseline: BTreeMap<&'a str, Build<'a>>,
    baseline_commit: &'a str,
    #[serde(borrow)]
    baseline_source_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    candidate_source_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    approval_sha256: Fingerprint<'a>,
    profile: &'a str,
}

#[derive(Deserialize)]
struct Sources<'a> {
    #[serde(borrow)]
    observer_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    source_sha256: Fingerprint<'a>,
    #[serde(borrow)]
    assembly: Assembly<'a>,
}

impl<'a> Sources<'a> {
    fn select(
        &self,
        matrix: &Matrix,
        key: Coordinate,
        role: Role,
    ) -> AnyhowResult<(&Build<'a>, Fingerprint<'a>)> {
        match role {
            Role::Candidate => Ok((
                self.assembly
                    .candidate
                    .get(&key.graph())
                    .context("Missing active graph")?,
                self.source_sha256,
            )),
            Role::Baseline => {
                let selected = matrix
                    .overlay(key)?
                    .context("No registered historical side")?;
                let product = self
                    .assembly
                    .baseline
                    .get(selected.name())
                    .context("Missing historical graph")?;
                let source = match selected {
                    Overlay::Zero | Overlay::ZeroRepair | Overlay::Dirty(_) => {
                        product.source_sha256.context("Missing overlay digest")?
                    }
                    _ => self.assembly.baseline_source_sha256,
                };
                Ok((product, source))
            }
        }
    }

    fn check(&self, matrix: &Matrix, report: &Value) -> AnyhowResult<BTreeSet<String>> {
        let program = &self.assembly;
        ingress::sources(
            &report["assembly"],
            self.source_sha256.into(),
            reference::ORIGINAL,
        )?;
        ensure!(
            program.profile == "release"
                && program.candidate_source_sha256 == self.source_sha256
                && program.baseline_commit == reference::REVISION
                && <&str>::from(program.baseline_source_sha256) == reference::ORIGINAL
                && <&str>::from(program.approval_sha256) == catalog::APPROVAL_SHA
                && program.candidate.len() == matrix.graphs.len()
                && program.baseline.len() == matrix.overlays.len(),
            "Incomplete comparison controller or source binding"
        );
        let mut terminals = BTreeSet::new();
        for &graph in &matrix.graphs {
            program
                .candidate
                .get(&graph)
                .context("Missing active graph")?
                .check(graph, Role::Candidate, &mut terminals)?;
        }
        for &overlay in &matrix.overlays {
            let proof = program
                .baseline
                .get(overlay.name())
                .context("Missing historical graph")?;
            proof.check(overlay.into(), Role::Baseline, &mut terminals)?;
            ensure!(
                proof.source_sha256.map(<&str>::from) == Some(overlay.hash()),
                "Different baseline patch or reused compilation receipt"
            );
        }
        if matrix.suite.sdk_profile() {
            let digest = Fingerprint::try_from(&report["sdk_mapping"]["terminal_sha256"])?;
            ensure!(
                terminals.insert(<&str>::from(digest).to_owned()),
                "Reused SDK mapping terminal"
            );
        }
        Ok(terminals)
    }
}

/// Command clocks share one ordered domain across coordinates. Resource
/// snapshots are checked by duration only, never against this time origin.
#[derive(Default)]
pub(super) struct Timeline {
    latest: u64,
    terminals: BTreeSet<String>,
}

impl Timeline {
    pub(super) fn clock(&mut self, stamp: Clock<'_>, span: Span) -> AnyhowResult<()> {
        ensure!(
            span.covers(stamp.start_ns, stamp.end_ns)
                && stamp.start_ns >= self.latest
                && self
                    .terminals
                    .insert(<&str>::from(stamp.terminal_sha256).to_owned()),
            "Reordered, overlapping or reused command windows"
        );
        self.latest = stamp.end_ns;
        Ok(())
    }
}

struct Raw {
    thermal: History,
    books: Originals,
    timeline: Timeline,
    observations: BTreeSet<String>,
    brokers: BTreeSet<String>,
}

impl Raw {
    fn unique(&mut self, field: Fingerprint<'_>) -> AnyhowResult<()> {
        ensure!(
            self.observations.insert(<&str>::from(field).to_owned()),
            "Missing or repeated raw measurement trace"
        );
        Ok(())
    }

    fn physical(&mut self, key: Coordinate, sample: &Value) -> AnyhowResult<()> {
        let rows =
            PhysicalChannel::review(&sample["real_modbus_reads"], key.input()?, &self.books)?;
        if key == Coordinate::Host(Host::Native) {
            let coverage = Coverage::deserialize(&sample["physical_coverage"])?;
            ensure!(
                coverage.reads == rows[0].reads
                    && coverage.complete_scans == rows[0].complete_scans,
                "Native and physical sample coverage disagree"
            );
        }
        for channel in rows {
            ensure!(
                build_artifacts::is_sha256(&channel.trace_sha256)
                    && self.observations.insert(channel.trace_sha256),
                "Missing or repeated physical trace"
            );
        }
        Ok(())
    }

    fn review(
        &mut self,
        matrix: &Matrix,
        sources: &Sources<'_>,
        key: Coordinate,
        role: Role,
        sample: &Value,
    ) -> AnyhowResult<()> {
        let (product, source) = sources.select(matrix, key, role)?;
        let identity = Identity::deserialize(sample).context("Missing measurement identity")?;
        identity.check(key, sample)?;
        ensure!(
            identity.source_sha256 == source
                && identity.products == product.products
                && identity.cargo_events_sha256 == product.events_sha256,
            "Sampled process belongs to another product or has no successful terminal"
        );
        let interval = match key {
            Coordinate::Mapping(_) => Clock::deserialize(&sample["window_proof"])?,
            _ => {
                self.physical(key, sample)?;
                Clock::deserialize(&sample["execution"])?
            }
        };
        let resources = Resources::deserialize(match key {
            Coordinate::Host(Host::Zero(_)) => &sample["process"],
            Coordinate::Host(Host::Preparation) => &sample["process_resources"],
            _ => &sample["resources"],
        })
        .context("Missing or malformed clock or resource measurements")?;
        let duration = match key {
            Coordinate::Host(Host::Preparation) => {
                let preparation = Preparation::deserialize(sample)?;
                self.unique(preparation.preparation_sha256)?;
                match (role, sample.get("preparation_image_sha256")) {
                    (Role::Candidate, Some(hash)) => {
                        self.unique(Fingerprint::try_from(hash)?)?;
                    }
                    (Role::Baseline, None) => {}
                    _ => anyhow::bail!("Wrong preparation callback trace role"),
                }
                preparation.check(role, &resources)?
            }
            Coordinate::Host(Host::Zero(_) | Host::Native) => {
                self.unique(Fingerprint::try_from(&sample["ingress_sha256"])?)?;
                let ingress = Ingress::deserialize(&sample["ingress"])?;
                ingress.verify()?;
                if key == Coordinate::Host(Host::Native) {
                    let native = NativeWindow::deserialize(sample)?;
                    self.unique(native.native_abi_sha256)?;
                    ensure!(
                        native.retirements > 0
                            && native.retirements == native.physical_coverage.physical_observations
                            && native.retirements == native.entry.count
                            && native.accepted_points == ingress.accepted
                            && native.physical_coverage.complete_scans >= native.retirements
                            && native.window_ns == ingress.duration_ns,
                        "Missing physical support for native lease retirement"
                    );
                }
                ingress.duration_ns
            }
            Coordinate::Broker(workload) => {
                workload.check_traffic(sample)?;
                let observed = BrokerWindow::deserialize(sample)?;
                let traffic = &observed.mqtt.observation;
                let container = observed.mqtt.server.container;
                ensure!(
                    traffic.observer_sha256 == sources.observer_sha256
                        && !container.is_empty()
                        && self.brokers.insert(container.to_owned()),
                    "Reused MQTT execution or unrelated publisher"
                );
                for id in [
                    traffic.relay_terminal_sha256,
                    traffic.client_terminal_sha256,
                ] {
                    ensure!(
                        self.timeline.terminals.insert(<&str>::from(id).to_owned()),
                        "Reused broker terminal"
                    );
                }
                self.unique(traffic.broker_log_sha256)?;
                self.unique(observed.ingress_sha256)?;
                match workload {
                    Workload::Dirty(_) => {
                        self.unique(Fingerprint::try_from(&sample["dirty_sha256"])?)?;
                        self.unique(Fingerprint::try_from(&sample["broker_sha256"])?)?;
                    }
                    Workload::FanOut(_) | Workload::SlowSink => {
                        self.unique(Fingerprint::try_from(&sample["delivery_sha256"])?)?;
                    }
                }
                observed.window_ns
            }
            Coordinate::Host(Host::Snapshot) => {
                self.unique(Fingerprint::try_from(&sample["publications_sha256"])?)?;
                self.unique(Fingerprint::try_from(&sample["readers_sha256"])?)?;
                snapshot::review_readers(role, &sample["readers"])?;
                u64::deserialize(&sample["window_ns"])?
            }
            Coordinate::Host(Host::Monitor(_)) => {
                ensure!(
                    Clock::deserialize(&sample["window_proof"])? == interval,
                    "Different original WebSocket interval"
                );
                u64::deserialize(&sample["window_ns"])?
            }
            Coordinate::Mapping(_) => u64::deserialize(&sample["window_ns"])?,
        };
        let span = Span::measured(key, duration)?;
        self.timeline.clock(interval, span)?;
        resources.review(&mut self.thermal, span)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Coverage {
    reads: u64,
    complete_scans: u64,
    physical_observations: u64,
}

#[derive(Deserialize)]
struct Entries {
    count: u64,
}

#[derive(Deserialize)]
struct NativeWindow<'a> {
    #[serde(borrow)]
    native_abi_sha256: Fingerprint<'a>,
    retirements: u64,
    physical_coverage: Coverage,
    entry: Entries,
    accepted_points: u64,
    window_ns: u64,
}

#[derive(Deserialize)]
struct BrokerWindow<'a> {
    #[serde(borrow)]
    mqtt: Mqtt<'a>,
    #[serde(borrow)]
    ingress_sha256: Fingerprint<'a>,
    window_ns: u64,
}

impl Raw {
    fn pairs(
        &mut self,
        matrix: &Matrix,
        sources: &Sources<'_>,
        key: Coordinate,
        row: &Value,
    ) -> AnyhowResult<()> {
        let zero = matches!(key, Coordinate::Host(Host::Zero(_)));
        if let Some(discarded) = row.get("rejected_reference_shutdown") {
            ensure!(
                key == Coordinate::Host(Host::Zero(10000)),
                "Wrong shutdown remeasurement key"
            );
            for pair in discarded["pairs"]
                .as_array()
                .context("Missing original cohort")?
            {
                for role in Role::order(usize::try_from(count(&pair["pair"])?)?) {
                    let sample = &pair["measured"][role.name()];
                    if State::deserialize(&sample["state"])? == State::Failed {
                        self.timeline
                            .clock(Clock::deserialize(&sample["execution"])?, Span::Interrupted)?;
                    } else {
                        self.review(matrix, sources, key, role, sample)?;
                    }
                }
            }
        }
        let limited = matrix.overlay(key)?.is_none();
        let set = if limited { "candidate_rounds" } else { "pairs" };
        let pairs = row[set].as_array().context("Missing registered pairs")?;
        ensure!(
            pairs.len() == PAIRS
                && row
                    .get(if limited { "pairs" } else { "candidate_rounds" })
                    .is_none(),
            "Incomplete or duplicate comparison roster"
        );
        for (index, pair) in pairs.iter().enumerate() {
            let order = Role::order(index + 1);
            for action in [Admission::Silence, Admission::Collector] {
                if let Some(attempts) = row.get(action.field()) {
                    for attempt in attempts
                        .as_array()
                        .context("Invalid replacement order")?
                        .iter()
                        .filter(|v| v["pair"] == index + 1)
                    {
                        for role in order {
                            let sample = &attempt[role.name()];
                            if role == Role::Baseline {
                                let status = ProcessFacts::deserialize(&sample["actor"])?
                                    .verdict(ExitPolicy::Command)?;
                                let expected = if action == Admission::Collector {
                                    TerminalState::Passed
                                } else {
                                    TerminalState::Failed
                                };
                                ensure!(
                                    status == expected
                                        && sample["execution"]["terminal_sha256"]
                                            == sample["raw_sha256"]["terminal.json"]
                                        && sample["mqtt"]["observation"]["relay_terminal_sha256"]
                                            == sample["raw_sha256"]["relay-terminal.json"]
                                        && Fingerprint::try_from(
                                            &sample["mqtt"]["observation"]["observer_sha256"]
                                        )? == sources.observer_sha256,
                                    "Unrelated discarded baseline process or relay"
                                );
                                let span = if action == Admission::Collector {
                                    self.physical(key, sample)?;
                                    Span::Measured(MEASUREMENT_NS)
                                } else {
                                    Span::Interrupted
                                };
                                self.timeline
                                    .clock(Clock::deserialize(&sample["execution"])?, span)?;
                            } else {
                                self.review(matrix, sources, key, role, sample)?;
                            }
                        }
                    }
                }
            }
            let roles = if limited {
                &[Role::Candidate][..]
            } else {
                &order[..]
            };
            let records = &pair[if zero { "measured" } else { "results" }];
            ensure!(
                records.as_object().is_some_and(|m| m.len() == roles.len()),
                "Unexpected comparison side"
            );
            for &role in roles {
                self.review(matrix, sources, key, role, &records[role.name()])
                    .with_context(|| {
                        format!("{} window {} {}", key.label(), index + 1, role.name())
                    })?;
            }
        }
        Ok(())
    }
}

pub(super) fn inputs(matrix: &Matrix, report: &Value) -> AnyhowResult<()> {
    let toolchain = report["toolchain"]
        .as_str()
        .context("Missing compiler identity")?;
    let target = Target::compiler_host(toolchain)?;
    let groups = &report["host_measurements"];
    let sources = Sources::deserialize(report).context("Missing compiled measurement origins")?;
    let mut seen = Raw {
        timeline: Timeline {
            latest: 0,
            terminals: sources.check(matrix, report)?,
        },
        observations: BTreeSet::new(),
        brokers: BTreeSet::new(),
        books: workbook::verify_record(&report["workbooks"], &matrix.inputs, toolchain)?,
        thermal: History::read(&report["thermal"], target)?,
    };
    ensure!(
        groups
            .as_object()
            .is_some_and(|m| m.len() == matrix.suite.groups().len()),
        "Extra or missing comparison group"
    );
    for &group in matrix.suite.groups() {
        let data = &groups[group.key()];
        ensure!(
            data["source_sha256"] == report["source_sha256"]
                && Comparison::deserialize(&data["suite"])? == matrix.suite
                && data["scope"] == group.key()
                && data["complete"] == true
                && data["profile"] == matrix.policy["host_profile"]
                && data["baseline_commit"] == reference::REVISION
                && data["baseline_source_sha256"] == reference::ORIGINAL,
            "Substituted comparison group {}",
            group.key()
        );
        for (key, row) in matrix.rows(group, data)? {
            if matches!(key, Coordinate::Host(Host::Zero(_))) {
                let input = key.input()?;
                let expected = (1..=input.layout()?.0)
                    .map(|channel| seen.books.identity(input, channel))
                    .collect::<AnyhowResult<Vec<_>>>()?;
                ensure!(
                    row["workbook_sha256"] == json!(expected),
                    "Substituted ingress workbook"
                );
            }
            let (candidate, _) = sources.select(matrix, key, Role::Candidate)?;
            candidate.check_group(data, Role::Candidate.name())?;
            if let Some(control) = matrix.overlay(key)? {
                let (source, _) = sources.select(matrix, key, Role::Baseline)?;
                let variant = match key {
                    Coordinate::Host(Host::Zero(points)) => {
                        matrix.zero.select(points.into())?.name()
                    }
                    _ => {
                        if let Overlay::Dirty(role) = control {
                            role.name()
                        } else {
                            Role::Baseline.name()
                        }
                    }
                };
                source.check_group(data, variant)?;
                ensure!(
                    matches!(group, Group::Zero | Group::Changes)
                        || data["baseline_overlay_sha256"] == control.hash(),
                    "Substituted comparison image or observer patch"
                );
            }
            seen.pairs(matrix, &sources, key, row)?;
        }
    }
    Ok(())
}
