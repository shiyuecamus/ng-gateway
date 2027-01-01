//! A complete candidate is built once in source order. Unselected rows remain untouched.

use signal::Address;
use uuid::Uuid;
mod engineering;
pub(super) mod restoration;
mod signal;

use super::{
    catalog::{self, Addressed, Catalogue},
    rows::Selected,
    scope::Dependencies,
};
use crate::{
    channel_configuration::identifiers::{Table, Watermarks},
    configuration_change::ChannelTopology,
    persistence::{
        action::{self, Model as ActionModel},
        device::Model as DeviceModel,
        integer_enum::{AccessMode as StoredAccess, Status},
        topology::Members,
    },
};
use ng_gateway_domain::{
    domain::commissioning::{
        binding::Owner,
        candidate::{coordinate, Override},
        invalid,
        publication::{Activation, Difference, Impact},
        task::StationAddress,
        Draft,
    },
    domain::control::{
        access::Subject,
        feedback::{Binding, Expected, Rule},
    },
    error::NGResult,
};
use ng_gateway_models::{
    commissioning::{ComparisonClass, EntryKind, Protocol, ReviewReason},
    control::method::ActionTarget,
};
use ng_gateway_sdk::southward::commissioning::opcua_method_identity;
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// A compact change list kept separately from the full input to native validation.
#[derive(Default, Serialize)]
pub(super) struct Delta {
    pub members: Members,
    pub origins: Vec<Origin>,
    pub grants: Vec<Grant>,
}

#[derive(Serialize)]
pub(super) struct Grant {
    /// New membership cannot have prior grants. Explicitly empty edits can.
    #[serde(skip)]
    pub replace: bool,
    pub device: i32,
    pub kind: EntryKind,
    pub id: i32,
    pub applications: Vec<i32>,
    pub rules: Vec<Rule>,
    pub feedback: Vec<Binding>,
}

#[derive(Serialize)]
pub(super) struct Origin {
    pub device: i32,
    pub business_key: String,
    pub collect: bool,
    pub kind: EntryKind,
    pub id: i32,
    pub source: Uuid,
    pub ordinal: u32,
    pub rebind: bool,
}

struct Index {
    /// Each key holds all matches. Ambiguities cannot authorize an update.
    by_address: HashMap<(i32, String), Vec<usize>>,
    by_id: HashMap<i32, (usize, usize)>,
    keys: HashMap<(i32, String), i32>,
    commands: HashMap<(i32, String), usize>,
    devices: HashMap<String, usize>,
    claimed: HashSet<i32>,
    method_owners: HashMap<(i32, String), usize>,
    methods: HashSet<(i32, String)>,
    coordinates: HashSet<Address>,
}

pub(super) struct Projection {
    protocol: Protocol,
    was_enabled: bool,
    index: Index,
    pub topology: ChannelTopology,
    pub impact: Impact,
    pub next: Watermarks,
    pub delta: Delta,
    pub catalog: Catalogue,
}

pub(in crate::commissioning) fn domain(config: Option<&Value>) -> NGResult<&str> {
    config
        .and_then(|v| v.get("logicalDevice"))
        .and_then(Value::as_str)
        .filter(|d| !d.is_empty() && d.len() <= 255)
        .ok_or_else(|| invalid("IEC 61850 requires an exact logical device"))
}

pub(in crate::commissioning) fn station(config: Option<&Value>) -> NGResult<String> {
    let ca = config
        .and_then(|v| v.get("ca"))
        .and_then(Value::as_u64)
        .filter(|v| (1..=65534).contains(v))
        .ok_or_else(|| invalid("a non-broadcast IEC 104 station address is required"))?;
    Ok(ca.to_string())
}

fn apply<T: Clone>(value: &mut Option<T>, change: &Option<Override<T>>) {
    match change {
        Some(Override::Set(v)) => *value = Some(v.clone()),
        Some(Override::Clear) => *value = None,
        None => {}
    }
}

impl Selected {
    fn difference(&self, existing_id: Option<i32>, reason: ReviewReason) -> Difference {
        Difference {
            source_id: self.location.source_id,
            ordinal: self.location.ordinal,
            existing_id,
            reason,
            key: self
                .choice
                .key
                .as_ref()
                .or(self.entry.key.as_ref())
                .unwrap_or(&self.entry.label)
                .clone(),
        }
    }
}

impl Projection {
    pub(super) fn new(
        draft: &Draft,
        mut topology: ChannelTopology,
        mut next: Watermarks,
        dependencies: &Dependencies,
        catalog: Catalogue,
    ) -> NGResult<Self> {
        let mut delta = Delta::default();
        let mut index = Index {
            by_address: HashMap::new(),
            by_id: HashMap::new(),
            keys: HashMap::new(),
            commands: HashMap::new(),
            devices: HashMap::new(),
            claimed: HashSet::new(),
            method_owners: HashMap::new(),
            methods: HashSet::new(),
            coordinates: HashSet::new(),
        };
        let mut installed = HashMap::new();
        let mut stations = HashSet::new();
        let mut retained = 0;
        for (position, (device, points, actions)) in topology.devices.iter().enumerate() {
            installed.insert(device.id, position);
            let parent = if draft.protocol == Protocol::Iec104 {
                let ca = station(device.driver_config.as_ref())?;
                if !stations.insert(ca.clone()) {
                    return Err(invalid("ambiguous installed IEC 104 station"));
                }
                ca
            } else if draft.protocol == Protocol::Iec61850 {
                let name = domain(device.driver_config.as_ref())?.to_owned();
                if !stations.insert(name.clone()) {
                    return Err(invalid("ambiguous installed MMS domain"));
                }
                name
            } else {
                String::new()
            };
            retained += u32::try_from(points.len() + actions.len())?;
            for (offset, action) in actions.iter().enumerate() {
                if index
                    .commands
                    .insert((device.id, action.command.clone()), offset)
                    .is_some()
                {
                    return Err(invalid("ambiguous installed command"));
                }
                if let ActionTarget::OpcuaMethod(binding) = &action.target.0 {
                    let signature = &binding.signature;
                    let identity = opcua_method_identity(
                        &signature.server_uri,
                        &signature.object_id,
                        &signature.method_id,
                    );
                    if index
                        .method_owners
                        .insert((device.id, identity), offset)
                        .is_some()
                    {
                        return Err(invalid("ambiguous installed Method"));
                    }
                }
            }
            for (offset, point) in points.iter().enumerate() {
                let native = coordinate(draft.protocol, &parent, &point.driver_config)?;
                index
                    .by_address
                    .entry((device.id, native))
                    .or_default()
                    .push(offset);
                index.by_id.insert(point.id, (position, offset));
                if index
                    .keys
                    .insert((device.id, point.key.clone()), point.id)
                    .is_some()
                {
                    return Err(invalid("ambiguous installed business key"));
                }
            }
        }
        let mut names: HashSet<_> = topology
            .devices
            .iter()
            .map(|d| d.0.device_name.clone())
            .collect();
        for target in &draft.target.devices {
            let position = if let Some(id) = target.device_id {
                let ix = *installed
                    .get(&id)
                    .ok_or_else(|| invalid("the selected device is not in this channel"))?;
                let row = &topology.devices[ix].0;
                if target
                    .driver_config
                    .as_ref()
                    .is_some_and(|config| Some(config) != row.driver_config.as_ref())
                {
                    return Err(invalid(
                        "the selected device configuration differs from the installed device",
                    ));
                }
                ix
            } else {
                if !names.insert(target.name.clone()) {
                    return Err(invalid(
                        "a new device name conflicts with an installed device",
                    ));
                }
                if draft.protocol == Protocol::Iec104
                    && !stations.insert(station(target.driver_config.as_ref())?)
                {
                    return Err(invalid(
                        "the common address already has a device; choose that device explicitly",
                    ));
                }
                if draft.protocol == Protocol::Iec61850
                    && !stations.insert(domain(target.driver_config.as_ref())?.to_owned())
                {
                    return Err(invalid(
                        "the logical device already has an owner on this channel",
                    ));
                }
                let row = DeviceModel {
                    id: next.next(Table::Device)?,
                    channel_id: topology.channel.id,
                    device_name: target.name.clone(),
                    device_type: target.device_type.clone(),
                    status: Status::Enabled,
                    driver_config: target.driver_config.clone(),
                };
                let position = topology.devices.len();
                delta.members.devices.push(row.clone());
                topology.devices.push((row, Vec::new(), Vec::new()));
                position
            };
            index.devices.insert(target.local_ref.clone(), position);
        }
        let impact = Impact {
            restored_from: draft.target.restoration.map(|v| v.target.revision),
            history_original: dependencies.history_original,
            edited_devices: 0,
            removed_devices: 0,
            base_revision: draft.base_revision,
            comparison_digest: [0; 32],
            breakdown: Default::default(),
            channel_changed: false,
            engineering_changed: dependencies.engineering_changed,
            report_activation: 0,
            goose_subscriptions: 0,
            desired: dependencies.desired,
            applied: dependencies.applied,
            activation: Activation::Disabled,
            applications: dependencies.effects.recipients.values().cloned().collect(),
            retired_grants: 0,
            stale_feedback: 0,
            new_devices: u32::try_from(delta.members.devices.len())?,
            new_points: 0,
            new_actions: 0,
            control_targets: 0,
            changed: 0,
            retained,
            removed: 0,
            unobserved: 0,
            conflicts: Vec::new(),
            conflict_count: 0,
            differences: Vec::new(),
            reconnect_channels: Vec::new(),
        };
        let was_enabled = draft.channel_id.is_some() && topology.channel.status == Status::Enabled;
        Ok(Self {
            protocol: draft.protocol,
            was_enabled,
            index,
            topology,
            impact,
            catalog,
            next,
            delta,
        })
    }

    /// Keep total cardinality independent of the display excerpts.
    fn note(&mut self, row: &Selected, existing: Option<i32>, reason: ReviewReason) {
        if self.impact.differences.len() < 64 {
            self.impact
                .differences
                .push(row.difference(existing, reason));
        }
    }

    fn reject(&mut self, row: &Selected, existing: Option<i32>, reason: ReviewReason) {
        self.impact.conflict_count += 1;
        if self.impact.conflicts.len() < 64 {
            self.impact.conflicts.push(row.difference(existing, reason));
        }
    }

    fn block(
        &mut self,
        row: &Selected,
        id: Option<i32>,
        reason: ReviewReason,
    ) -> NGResult<Option<i32>> {
        let device = row
            .engineered
            .map(|v| v.0)
            .or_else(|| self.index.devices.get(&row.choice.device_ref).copied())
            .and_then(|index| self.topology.devices.get(index));
        let current = match (device, id, row.entry.purpose) {
            (Some((device, _, _)), Some(id), EntryKind::Point) => self
                .index
                .by_id
                .get(&id)
                .map(|&(owner, pos)| &self.topology.devices[owner].1[pos])
                .filter(|point| point.device_id == device.id)
                .map(|point| catalog::public(&Addressed::point(self.protocol, device, point)?))
                .transpose()?,
            (Some((_, _, actions)), Some(id), EntryKind::Action) => actions
                .iter()
                .find(|action| action.id == id)
                .map(|action| catalog::public(&Addressed::from(action)))
                .transpose()?,
            _ => None,
        };
        self.catalog.blocked(
            row,
            device.map_or(0, |target| target.0.id),
            id,
            current,
            reason,
        )?;
        self.reject(row, id, reason);
        Ok(None)
    }

    /// Return the actual resolved object. Engineering callers must not guess
    /// it from the latest append or from the change in conflict counts.
    pub(super) fn project(&mut self, row: Selected) -> NGResult<Option<i32>> {
        let Some(index) = row
            .engineered
            .map(|(position, _)| position)
            .or_else(|| self.index.devices.get(&row.choice.device_ref).copied())
        else {
            return self.block(&row, None, ReviewReason::MissingDevice);
        };
        let channel = &self.topology.channel.driver_config;
        if row.endpoint.is_some_and(|endpoint| {
            StationAddress::read(self.protocol, channel) != StationAddress::Literal(endpoint)
        }) {
            return self.block(&row, None, ReviewReason::DifferentDiscoveryEndpoint);
        }
        let device = &self.topology.devices[index].0;
        let parent = match self.protocol {
            Protocol::Iec104 => station(device.driver_config.as_ref())?,
            Protocol::Iec61850 => domain(device.driver_config.as_ref())?.to_owned(),
            Protocol::OpcUa => String::new(),
        };
        let owner = Owner {
            protocol: self.protocol,
            parent: &parent,
            server: channel.get("serverUri").and_then(Value::as_str),
            isolated: row.endpoint.is_some(),
        };
        match row.entry.purpose {
            EntryKind::Action => match owner
                .method(&row.entry)
                .and_then(|offer| offer.bind(&row.choice))
            {
                Ok(target) => self.method(&row, index, target),
                Err(reason) => self.block(&row, None, reason),
            },
            EntryKind::Point => match owner.signal(&row.entry) {
                Ok(input) => self.signal(&row, index, input),
                Err(reason) => self.block(&row, None, reason),
            },
            EntryKind::Device | EntryKind::Branch | EntryKind::Service => {
                self.block(&row, None, ReviewReason::UnavailableOrNonPoint)
            }
        }
    }

    /// A command name is an additional uniqueness constraint, never an identity match.
    fn method(
        &mut self,
        row: &Selected,
        position: usize,
        target: ActionTarget,
    ) -> NGResult<Option<i32>> {
        let choice = &row.choice;
        if self.catalog.baseline.is_some() {
            return self.block(row, None, ReviewReason::ConcurrentControlConflict);
        }
        let id = self.topology.devices[position].0.id;
        let Some(command) = choice.key.as_ref().or(row.entry.key.as_ref()) else {
            return self.block(row, None, ReviewReason::MissingCommand);
        };
        if command == "ng.point.write" {
            return self.block(row, None, ReviewReason::ReservedPointCommand);
        }
        let address = (id, row.entry.native_id.clone());
        if self.index.methods.contains(&address) {
            return self.block(row, None, ReviewReason::MultipleCandidatesForOneAddress);
        }
        let existing = self.index.commands.get(&(id, command.clone())).copied();
        if let Some(offset) = self.index.method_owners.get(&address).copied() {
            let prior = &self.topology.devices[position].2[offset];
            if existing != Some(offset)
                || prior.target.0 != target
                || !choice.applications.is_empty()
                || !choice.feedback.is_empty()
            {
                return self.block(
                    row,
                    Some(prior.id),
                    ReviewReason::DifferentActionTargetOrPermissions,
                );
            }
            self.catalog.action(row, prior, ComparisonClass::Retained)?;
            self.index.methods.insert(address);
            self.delta.origins.push(Origin {
                device: id,
                business_key: prior.command.clone(),
                collect: false,
                kind: EntryKind::Action,
                id: prior.id,
                source: row.location.source_id,
                ordinal: row.location.ordinal,
                rebind: false,
            });
            return Ok(Some(prior.id));
        }
        if let Some(offset) = existing {
            let prior = self.topology.devices[position].2[offset].id;
            return self.block(
                row,
                Some(prior),
                ReviewReason::DifferentActionTargetOrPermissions,
            );
        }
        let mut next = self.next;
        let action = ActionModel {
            id: next.next(Table::Action)?,
            device_id: id,
            name: choice
                .name
                .clone()
                .unwrap_or_else(|| row.entry.label.clone()),
            command: command.clone(),
            inputs: action::Parameters(Vec::new()),
            target: action::Target(target),
        };
        let action_id = action.id;
        self.catalog.action(row, &action, ComparisonClass::Added)?;
        self.next = next;
        self.index.methods.insert(address);
        self.index.commands.insert(
            (id, command.clone()),
            self.topology.devices[position].2.len(),
        );
        self.impact.new_actions += 1;
        self.delta.origins.push(Origin {
            device: id,
            business_key: action.command.clone(),
            collect: false,
            kind: EntryKind::Action,
            id: action_id,
            source: row.location.source_id,
            ordinal: row.location.ordinal,
            rebind: false,
        });
        if !choice.applications.is_empty() || !choice.feedback.is_empty() {
            self.delta.grants.push(Grant {
                replace: false,
                kind: EntryKind::Action,
                id: action_id,
                device: id,
                applications: choice.applications.clone(),
                rules: choice.feedback.clone(),
                feedback: Vec::new(),
            });
        }
        self.delta.members.actions.push(action.clone());
        self.topology.devices[position].2.push(action);
        self.note(row, None, ReviewReason::AddNativeMethod);
        Ok(Some(action_id))
    }

    pub(super) fn finish(&mut self, in_session: bool) -> NGResult<()> {
        if !self.delta.members.removed.is_empty() {
            let removed: HashSet<_> = self.delta.members.removed.iter().copied().collect();
            for (_, points, _) in &mut self.topology.devices {
                points.retain(|p| !removed.contains(&p.id));
            }
        }
        if self.delta.grants.iter().any(|g| !g.rules.is_empty()) {
            let points: HashMap<_, _> = self
                .topology
                .devices
                .iter()
                .flat_map(|(device, points, _)| {
                    points.iter().map(|p| ((device.id, p.key.as_str()), p))
                })
                .collect();
            let writes: HashMap<_, _> = points.values().map(|p| (p.id, *p)).collect();
            let actions: HashMap<_, _> = self
                .topology
                .devices
                .iter()
                .flat_map(|(_, _, actions)| actions.iter().map(|a| (a.id, a)))
                .collect();
            for grant in &mut self.delta.grants {
                for rule in grant.rules.drain(..) {
                    let point=points.get(&(grant.device,rule.point_key.as_str())).filter(|p|p.access_mode!=StoredAccess::Write)
                        .ok_or_else(||invalid("feedback requires an enabled readable point on the controlled device"))?;
                    let input = match &rule.expected {
                        Expected::Written => writes
                            .get(&grant.id)
                            .map(|p| p.transform_data_type.unwrap_or(p.data_type).into()),
                        Expected::Argument { .. } => actions
                            .get(&grant.id)
                            .and_then(|a| rule.expected.action_input(&a.target.0, &a.inputs.0)),
                        Expected::Constant { .. } => None,
                    };
                    let binding = Binding {
                        point_id: point.id.try_into()?,
                        data_type: point.transform_data_type.unwrap_or(point.data_type).into(),
                        rule,
                    };
                    binding.check(
                        if grant.kind == EntryKind::Action {
                            Subject::Action
                        } else {
                            Subject::Point
                        },
                        input,
                    )?;
                    grant.feedback.push(binding);
                }
            }
        }
        self.impact.report_activation = u32::try_from(
            self.topology
                .channel
                .driver_config
                .get("reportSources")
                .and_then(Value::as_array)
                .map_or(0, Vec::len),
        )?;
        self.impact.goose_subscriptions = u32::try_from(
            self.topology
                .channel
                .driver_config
                .get("sources")
                .and_then(Value::as_array)
                .map_or(0, Vec::len),
        )?;
        self.impact.activation = if self.topology.channel.status == Status::Disabled {
            if self.was_enabled {
                self.impact
                    .reconnect_channels
                    .push(self.topology.channel.id);
            }
            Activation::Disabled
        } else if !self.was_enabled {
            Activation::Start
        } else if !self.impact.changed() {
            Activation::Metadata
        } else if in_session
            && self.impact.new_devices == 0
            && self.impact.control_targets == 0
            && self.impact.changed == 0
            && self.impact.removed == 0
            && self.impact.new_actions == 0
        {
            Activation::InSession
        } else {
            self.impact
                .reconnect_channels
                .push(self.topology.channel.id);
            Activation::Reconnect
        };
        Ok(())
    }
}
