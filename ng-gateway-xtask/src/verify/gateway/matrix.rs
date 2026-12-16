//! Select the input shapes and both program roles before opening any scored connection.
use self::Group::{Changes, Delivery, Mapping, Monitor, Native, Preparation, Snapshot, Zero};
use super::{
    acquisition::Workload as Local,
    assembly::Graph,
    method::Method,
    mqtt::Workload as Mqtt,
    pairs,
    reference::{DirtyBaseline, DirtyMethod, Scope, Shape},
    staging::{catalog, Overlay},
    workbook::Input,
};
use crate::verify::Comparison;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::BTreeSet, iter, path::Path, slice};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Ord, PartialOrd)]
pub(super) enum Group {
    Zero,
    Preparation,
    Mapping,
    Delivery,
    Monitor,
    Snapshot,
    Native,
    Changes,
}

impl Comparison {
    pub(super) fn groups(self) -> &'static [Group] {
        match self {
            Self::Foundation | Self::Lifecycle => &[
                Zero,
                Preparation,
                Mapping,
                Delivery,
                Monitor,
                Snapshot,
                Native,
                Changes,
            ],
            Self::Collection => &[Zero, Native, Snapshot, Changes, Preparation],
            Self::Delivery => &[Zero, Delivery, Monitor, Mapping],
        }
    }
    pub(in crate::verify) fn sdk_profile(self) -> bool {
        matches!(self, Self::Foundation | Self::Lifecycle)
    }
}

impl Group {
    pub(super) fn key(self) -> &'static str {
        match self {
            Self::Zero => "zero_rules",
            Self::Preparation => "collection_prepare",
            Self::Mapping => "mapped_json",
            Self::Delivery => "delivery",
            Self::Monitor => "websocket",
            Self::Snapshot => "snapshot",
            Self::Native => "native_abi",
            Self::Changes => "dirty",
        }
    }
    pub(super) fn name(self) -> Option<&'static str> {
        match self {
            Self::Changes | Self::Delivery => Some("observations"),
            Self::Zero | Self::Monitor | Self::Mapping => Some("scales"),
            Self::Preparation | Self::Snapshot | Self::Native => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Coordinate {
    Host(Local),
    Mapping(u32),
    Broker(Mqtt),
}

impl Coordinate {
    pub(super) fn workload(self) -> &'static str {
        match self {
            Self::Mapping(_) => Group::Mapping.key(),
            Self::Host(Local::Zero(_)) => Group::Zero.key(),
            Self::Host(behavior) => behavior.scope(),
            Self::Broker(Mqtt::Dirty(shape)) => shape.scope.name(),
            Self::Broker(Mqtt::SlowSink) => "slow_sink",
            Self::Broker(Mqtt::FanOut(_)) => "fan_out",
        }
    }

    pub(super) fn label(self) -> String {
        match self {
            Self::Mapping(n) => format!("mapped-json-{n}"),
            Self::Host(Local::Zero(n)) => format!("zero-{n}"),
            Self::Host(Local::Monitor(n)) => format!("websocket-{n}"),
            Self::Host(owner) => owner.scope().replace('_', "-"),
            Self::Broker(Mqtt::Dirty(shape)) => shape.label(),
            Self::Broker(Mqtt::FanOut(n)) => format!("fan-out-{n}"),
            Self::Broker(Mqtt::SlowSink) => "slow-sink".into(),
        }
    }

    pub(super) fn input(self) -> AnyhowResult<Input> {
        Ok(match self {
            Self::Host(owner) => owner.input()?.0,
            Self::Mapping(points) | Self::Broker(Mqtt::Dirty(Shape { points, .. })) => {
                Input::Dense { points }
            }
            Self::Broker(Mqtt::FanOut(_) | Mqtt::SlowSink) => Input::NamedSingle {},
        })
    }

    pub(super) fn graph(self) -> Graph {
        match self {
            Self::Host(_) => Graph::Collector,
            Self::Mapping(_) => Graph::Mapping,
            Self::Broker(_) => Graph::Mqtt,
        }
    }

    pub(super) fn describe(self) -> Value {
        match self {
            Self::Mapping(n) | Self::Host(Local::Zero(n)) => json!({"points":n}),
            Self::Host(Local::Monitor(n)) => json!({"subscribers":n}),
            Self::Host(_) => json!({}),
            Self::Broker(Mqtt::Dirty(shape)) => json!(shape),
            Self::Broker(Mqtt::FanOut(n)) => {
                json!({"scope":"fan_out","destinations":n,"slow_ack_delay_ms":0})
            }
            Self::Broker(Mqtt::SlowSink) => {
                json!({"scope":"slow_sink","destinations":2,"slow_ack_delay_ms":500})
            }
        }
    }
}

impl Overlay {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Zero => "zero",
            Self::ZeroRepair => "zero-repaired",
            Self::Native => "native",
            Self::Dirty(DirtyBaseline::NativeWait) => "dirty-local-wait",
            Self::Dirty(DirtyBaseline::CollectionRepair) => "dirty-collector",
            Self::Dirty(DirtyBaseline::Original) => "dirty",
            Self::Fanout => "fanout",
            Self::Mapping => "mapped-json",
            Self::Preparation => "preparation",
            Self::Monitor => "websocket",
            Self::Snapshot => "snapshot",
        }
    }
}

pub(super) struct Matrix {
    pub(super) suite: Comparison,
    pub(super) policy: Value,
    pub(super) zero: Method,
    changes: Option<DirtyMethod>,
    pub(super) inputs: BTreeSet<Input>,
    pub(super) graphs: BTreeSet<Graph>,
    pub(super) overlays: BTreeSet<Overlay>,
}

impl Matrix {
    pub(super) fn read(root: &Path, suite: Comparison) -> AnyhowResult<Self> {
        let policy = catalog::policy(root)?;
        let workloads = &policy["workloads"];
        pairs::validate_policy(&policy["comparison"], true)?;
        ensure!(
            workloads["zero_rules"]["baseline_topology"]
                == json!({"channels":1,"devices":1,"points":1000,"period_ms":100,"rules":0,"sinks":0,"websockets":0})
                && workloads["zero_rules"]["additional_load_points"] == json!([10000, 100000])
                && workloads["mapped_json"]["points"] == json!([1, 100, 1000])
                && workloads["websocket"]["subscribers"] == json!([0, 1, 32, 128])
                && workloads["fan_out"]["destinations"] == json!([1, 4, 16])
                && workloads["slow_sink"]["slow_ack_delay_ms"] == 500
                && policy["comparison"]["execution_order"]
                    == json!(["baseline,candidate", "candidate,baseline"])
                && policy["comparison"]["keep_failed_pairs"] == true,
            "Unexpected physical workload contract"
        );
        let mut matrix = Self {
            suite,
            zero: Method::load(root, suite)?,
            changes: (suite != Comparison::Delivery)
                .then(|| DirtyMethod::load(root, suite, &policy))
                .transpose()?,
            policy,
            inputs: BTreeSet::new(),
            graphs: BTreeSet::new(),
            overlays: BTreeSet::new(),
        };
        let mut names = BTreeSet::new();
        let mut limited = 0;
        for &group in suite.groups() {
            for item in matrix.coordinates(group)? {
                ensure!(
                    names.insert(item.label()),
                    "Repeated coordinate in {}",
                    suite.name()
                );
                matrix.inputs.insert(item.input()?);
                matrix.graphs.insert(item.graph());
                if let Some(base) = matrix.overlay(item)? {
                    ensure!(
                        Graph::from(base) == item.graph(),
                        "Different product graph for {}",
                        item.label()
                    );
                    matrix.overlays.insert(base);
                } else {
                    limited += 1;
                }
            }
        }
        let required = match suite {
            Comparison::Foundation | Comparison::Lifecycle => (24, 3),
            Comparison::Collection => (13, 0),
            Comparison::Delivery => (14, 0),
        };
        ensure!(
            (names.len(), limited) == required,
            "Incomplete measurement matrix"
        );
        Ok(matrix)
    }

    pub(super) fn changes(&self) -> AnyhowResult<&DirtyMethod> {
        self.changes.as_ref().context("No change-only contract")
    }

    pub(super) fn coordinates(&self, group: Group) -> AnyhowResult<Vec<Coordinate>> {
        ensure!(
            self.suite.groups().contains(&group),
            "Inactive measurement group"
        );
        let w = &self.policy["workloads"];
        Ok(match group {
            Group::Zero => iter::once(u32::deserialize(
                &w["zero_rules"]["baseline_topology"]["points"],
            )?)
            .chain(Vec::<u32>::deserialize(
                &w["zero_rules"]["additional_load_points"],
            )?)
            .map(|n| Coordinate::Host(Local::Zero(n)))
            .collect(),
            Group::Native => vec![Coordinate::Host(Local::Native)],
            Group::Snapshot => vec![Coordinate::Host(Local::Snapshot)],
            Group::Preparation => vec![Coordinate::Host(Local::Preparation)],
            Group::Mapping => Vec::<u32>::deserialize(&w["mapped_json"]["points"])?
                .into_iter()
                .map(Coordinate::Mapping)
                .collect(),
            Group::Monitor => Vec::<usize>::deserialize(&w["websocket"]["subscribers"])?
                .into_iter()
                .map(|c| Coordinate::Host(Local::Monitor(c)))
                .collect(),
            Group::Delivery => Vec::<usize>::deserialize(&w["fan_out"]["destinations"])?
                .into_iter()
                .map(|n| Coordinate::Broker(Mqtt::FanOut(n)))
                .chain([Coordinate::Broker(Mqtt::SlowSink)])
                .collect(),
            Group::Changes => self
                .changes()?
                .shapes()
                .iter()
                .map(|&s| Coordinate::Broker(Mqtt::Dirty(s)))
                .collect(),
        })
    }

    /// Preserve the registered execution order even when two coordinates have
    /// equal measured results or use the same compiler graph.
    pub(super) fn rows<'a>(
        &self,
        group: Group,
        data: &'a Value,
    ) -> AnyhowResult<Vec<(Coordinate, &'a Value)>> {
        let rows = match group.name() {
            Some(field) => data[field]
                .as_array()
                .context("Missing comparison roster")?
                .as_slice(),
            None => slice::from_ref(data),
        };
        let keys = self.coordinates(group)?;
        ensure!(
            keys.len() == rows.len(),
            "Incomplete {} coordinate roster",
            group.key()
        );
        keys.into_iter()
            .zip(rows)
            .map(|(key, row)| {
                let expected = key.describe();
                ensure!(
                    expected.as_object().is_some_and(|columns| columns
                        .iter()
                        .all(|(field, value)| row.get(field) == Some(value))),
                    "Wrong registered coordinate {}",
                    key.label()
                );
                Ok((key, row))
            })
            .collect()
    }

    pub(super) fn overlay(&self, coordinate: Coordinate) -> AnyhowResult<Option<Overlay>> {
        Ok(Some(match coordinate {
            Coordinate::Host(Local::Zero(n)) => self.zero.select(n.into())?.overlay(),
            Coordinate::Host(Local::Native) => Overlay::Native,
            Coordinate::Host(Local::Snapshot) => Overlay::Snapshot,
            Coordinate::Host(Local::Preparation) => Overlay::Preparation,
            Coordinate::Host(Local::Monitor(_)) => Overlay::Monitor,
            Coordinate::Mapping(_) => Overlay::Mapping,
            Coordinate::Broker(Mqtt::Dirty(shape)) => {
                return Ok(self.changes()?.role(&shape)?.map(Overlay::Dirty))
            }
            Coordinate::Broker(_) => Overlay::Fanout,
        }))
    }

    pub(super) fn limited(&self, shape: Shape) -> AnyhowResult<&Value> {
        ensure!(
            shape.scope == Scope::FixedDirty && self.changes()?.role(&shape)?.is_none(),
            "Unexpected historical limit"
        );
        let mut matches = self.policy["fixed_dirty_baseline_limits"]["coordinates"]
            .as_array()
            .context("Missing retained coordinates")?
            .iter()
            .filter(|r| r["points"] == shape.points && r["changed"] == shape.changed);
        let item = matches.next().context("Missing historical limitation")?;
        ensure!(matches.next().is_none(), "Ambiguous historical limitation");
        Ok(item)
    }
}

#[cfg(test)]
mod tests {
    use super::{Comparison, Coordinate, DirtyBaseline, Matrix, Mqtt, Overlay};
    use crate::workspace_root;
    use anyhow::Result as AnyhowResult;
    use std::collections::BTreeSet;

    #[test]
    fn real_contract_has_three_wait_corrections_and_no_borrowed_limited_coordinates(
    ) -> AnyhowResult<()> {
        let root = workspace_root()?.canonicalize()?;
        let mut paired = 0;
        let mut limited = BTreeSet::new();
        let mut corrected = BTreeSet::new();
        let mut repairs = BTreeSet::new();
        let mut all = BTreeSet::new();
        for suite in [
            Comparison::Foundation,
            Comparison::Collection,
            Comparison::Delivery,
            Comparison::Lifecycle,
        ] {
            let matrix = Matrix::read(&root, suite)?;
            for &group in suite.groups() {
                for key in matrix.coordinates(group)? {
                    let mark = (suite.name(), key.label());
                    let original = matrix.overlay(key)?;
                    if let Some(overlay) = original {
                        paired += 1;
                        if let Coordinate::Broker(Mqtt::Dirty(shape)) = key {
                            if overlay == Overlay::Dirty(DirtyBaseline::NativeWait) {
                                assert_eq!((shape.points, shape.changed), (10000, 100));
                                corrected.insert(suite.name());
                            } else if overlay == Overlay::Dirty(DirtyBaseline::CollectionRepair) {
                                repairs.insert((suite.name(), shape.points, shape.changed));
                            }
                        }
                    } else if let Coordinate::Broker(Mqtt::Dirty(shape)) = key {
                        assert!(suite.sdk_profile());
                        let item = matrix.limited(shape)?;
                        assert!(limited.insert((suite.name(), shape.points, shape.changed)));
                        assert_eq!(
                            item["original_valid_pairs"],
                            match (shape.points, shape.changed) {
                                (10000, 1) => 3,
                                (100000, 1) => 1,
                                (100000, 100) => 0,
                                _ => anyhow::bail!("Wrong limitation"),
                            }
                        );
                    } else {
                        anyhow::bail!("Unrecognized candidate-only coordinate");
                    }
                    assert!(all.insert(mark));
                }
            }
        }
        assert_eq!(
            corrected,
            BTreeSet::from(["foundation", "lifecycle", "collection"])
        );
        assert_eq!(
            repairs,
            BTreeSet::from([("collection", 100000, 1), ("collection", 100000, 100)])
        );
        assert_eq!((all.len(), paired, limited.len()), (75, 69, 6));
        Ok(())
    }
}
