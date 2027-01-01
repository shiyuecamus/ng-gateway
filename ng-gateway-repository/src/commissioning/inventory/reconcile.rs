//! Address and role establish identity. Labels and keys only characterize differences.
//! A possible key collision or alias is never an implicit association.

use super::super::{
    conflict,
    publication::{
        catalog::ACCEPTED,
        projection::{domain, station},
    },
    statement, Record,
};
use crate::{
    configuration_change::ChannelTopology,
    persistence::{
        action::Model as ActionModel, integer_enum::AccessMode, point::Model as PointModel,
    },
};
use futures_util::TryStreamExt;
use ng_gateway_domain::{
    domain::commissioning::{
        binding::{same_declaration, Owner},
        candidate::coordinate,
        inventory::Mark,
        task::StationAddress,
        Authority, Device, Draft,
    },
    error::{engineering::EngineeringError, storage::StorageError, NGResult},
    json_bound::value_bound_from_slice,
};
use ng_gateway_models::{
    commissioning::{Coverage, Disposition, Entry, EntryKind, Protocol, ReviewReason},
    control::method::ActionTarget,
};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use ng_gateway_sdk::southward::commissioning::opcua_method_identity;
use sea_orm::{DatabaseTransaction, StreamTrait};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    time::Instant,
};

type Object = (EntryKind, i32);
type Address = (EntryKind, String);

pub(super) struct Directory {
    protocol: Protocol,
    parent: String,
    endpoint_conflict: bool,
    device: Option<i32>,
    server: Option<String>,
    unverified: bool,
    points: HashMap<i32, PointModel>,
    actions: HashMap<i32, ActionModel>,
    keys: HashMap<Address, i32>,
    native: HashMap<Address, Vec<i32>>,
    earlier: HashMap<Object, String>,
    missing: HashSet<Object>,
    offered: HashMap<(Address, Option<i32>), usize>,
    proposed: HashMap<Address, usize>,
    credit: ByteLease,
}

fn mark(category: Disposition, existing_id: Option<i32>, reason: ReviewReason) -> Mark {
    Mark {
        category,
        existing_id,
        reason,
    }
}

impl Directory {
    pub(super) async fn open(
        tx: &DatabaseTransaction,
        draft: &Draft,
        device: &Device,
        scope: Coverage,
        budget: ByteBudget,
        actor: Authority,
        maximum: usize,
    ) -> NGResult<Self> {
        let mut owner = Self {
            protocol: draft.protocol,
            parent: String::new(),
            endpoint_conflict: false,
            device: device.device_id,
            server: None,
            unverified: scope.endpoint.is_some(),
            points: HashMap::new(),
            actions: HashMap::new(),
            keys: HashMap::new(),
            native: HashMap::new(),
            earlier: HashMap::new(),
            missing: HashSet::new(),
            offered: HashMap::new(),
            proposed: HashMap::new(),
            credit: ByteLease::new(budget.clone()),
        };
        owner.charge(32768)?;
        let check = || {
            if actor.deadline.is_some_and(|d| Instant::now() >= d) {
                Err(EngineeringError::Deadline.into())
            } else {
                Ok(())
            }
        };
        let mut current = if let Some(channel) = draft.channel_id {
            let mut snapshot =
                ChannelTopology::stage_snapshot(tx, channel, &budget, maximum, check).await?;
            if !owner.credit.merge(&mut snapshot.storage) {
                return Err(EngineeringError::Capacity("device comparison snapshot").into());
            }
            Some(snapshot.topology)
        } else {
            None
        };
        let config = current
            .as_ref()
            .map(|v| &v.channel.driver_config)
            .or_else(|| draft.target.channel.as_ref().map(|v| &v.driver_config));
        owner.endpoint_conflict = scope.endpoint.is_some_and(|endpoint| {
            config.is_none_or(|v| {
                StationAddress::read(draft.protocol, v) != StationAddress::Literal(endpoint)
            })
        });
        owner.server = config
            .and_then(|v| v.get("serverUri"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let installed = match (device.device_id, current.as_mut()) {
            (None, _) => None,
            (Some(id), Some(channel)) => {
                let index = channel
                    .devices
                    .binary_search_by_key(&id, |v| v.0.id)
                    .map_err(|_| conflict("selected device is no longer installed"))?;
                let entry = channel.devices.swap_remove(index);
                if device
                    .driver_config
                    .as_ref()
                    .is_some_and(|value| Some(value) != entry.0.driver_config.as_ref())
                {
                    return Err(conflict(
                        "device binding changed before inventory comparison",
                    ));
                }
                Some(entry)
            }
            _ => return Err(conflict("missing channel for selected device")),
        };
        let driver = installed
            .as_ref()
            .and_then(|item| item.0.driver_config.as_ref())
            .or(device.driver_config.as_ref());
        owner.parent = match draft.protocol {
            Protocol::Iec104 => station(driver)?,
            Protocol::Iec61850 => domain(driver)?.to_owned(),
            Protocol::OpcUa => String::new(),
        };
        if let Some((row, points, actions)) = installed {
            for p in points {
                let address = coordinate(draft.protocol, &owner.parent, &p.driver_config)?;
                owner.index(EntryKind::Point, p.id, &p.key, Some(address))?;
                owner.points.insert(p.id, p);
            }
            for a in actions {
                let address = match &a.target.0 {
                    ActionTarget::Parameters => None,
                    ActionTarget::OpcuaMethod(method) => {
                        let sig = &method.signature;
                        Some(opcua_method_identity(
                            &sig.server_uri,
                            &sig.object_id,
                            &sig.method_id,
                        ))
                    }
                };
                owner.index(EntryKind::Action, a.id, &a.command, address)?;
                owner.actions.insert(a.id, a);
            }
            let mut rows = tx
                .stream_raw(statement(ACCEPTED, [row.channel_id.into()]))
                .await
                .map_err(StorageError::database)?;
            while let Some(raw) = rows.try_next().await.map_err(StorageError::database)? {
                check()?;
                let item = Record(raw);
                if item.field::<i32>("device_id")? != row.id {
                    continue;
                }
                let descriptor = item.field::<String>("descriptor")?;
                owner.charge(descriptor.capacity() + 192)?;
                if owner
                    .earlier
                    .insert((item.tag("kind")?, item.field("target_id")?), descriptor)
                    .is_some()
                {
                    return Err(conflict("ambiguous prior adoption"));
                }
            }
        }
        Ok(owner)
    }

    fn index(
        &mut self,
        kind: EntryKind,
        id: i32,
        key: &str,
        address: Option<String>,
    ) -> NGResult<()> {
        self.charge(2048 + key.len() + address.as_ref().map_or(0, String::capacity))?;
        self.keys.insert((kind, key.to_owned()), id);
        self.missing.insert((kind, id));
        if let Some(native) = address {
            self.native.entry((kind, native)).or_default().push(id);
        }
        Ok(())
    }
    fn charge(&mut self, size: usize) -> NGResult<()> {
        if self.credit.grow(size) {
            Ok(())
        } else {
            Err(EngineeringError::Capacity("inventory working set").into())
        }
    }
    pub(super) fn unseen(&self) -> usize {
        self.missing.len()
    }

    /// Mark both sides of a duplicate, even when its other declaration was on an earlier page.
    pub(super) fn evaluate(&mut self, entry: Entry, previous: &mut [Mark]) -> NGResult<Mark> {
        let purpose = entry.purpose;
        if self.endpoint_conflict {
            return Ok(mark(
                Disposition::Conflict,
                None,
                ReviewReason::DifferentDiscoveryEndpoint,
            ));
        }
        if entry.unavailable.is_some()
            || (!entry.readable && !entry.writable)
            || purpose == EntryKind::Point && entry.data_type.is_none()
        {
            return Ok(mark(
                Disposition::Unavailable,
                None,
                ReviewReason::UnavailableOrNonPoint,
            ));
        }
        let owner = Owner {
            protocol: self.protocol,
            parent: &self.parent,
            server: self.server.as_deref(),
            isolated: self.unverified,
        };
        let (native, alias, method) = match purpose {
            EntryKind::Action => match owner.method(&entry) {
                Ok(offer) => (entry.native_id.clone(), None, Some(offer)),
                Err(reason) => return Ok(mark(Disposition::Conflict, None, reason)),
            },
            EntryKind::Point => match owner.signal(&entry) {
                Ok(input) => (input.coordinate, input.signal.installed, None),
                Err(
                    reason
                    @ (ReviewReason::DifferentStation | ReviewReason::DifferentLogicalDevice),
                ) => return Ok(mark(Disposition::Outside, None, reason)),
                Err(
                    reason @ (ReviewReason::CoordinateMismatch
                    | ReviewReason::UnavailableOrNonPoint),
                ) => return Ok(mark(Disposition::Unavailable, None, reason)),
                Err(reason) => return Ok(mark(Disposition::Conflict, None, reason)),
            },
            EntryKind::Device | EntryKind::Branch | EntryKind::Service => {
                return Ok(mark(
                    Disposition::Outside,
                    None,
                    ReviewReason::DirectoryContext,
                ))
            }
        };
        let address = (purpose, native);
        let bindings = self.native.get(&address).map(Vec::as_slice);
        let existing = match (bindings, alias) {
            (Some(ids), Some(owner))
                if Some(owner.device) == self.device && ids.contains(&owner.point) =>
            {
                Some(owner.point)
            }
            (_, Some(_)) => {
                return Ok(mark(
                    Disposition::Outside,
                    None,
                    ReviewReason::ObservationIsBoundToTheInstalledTarget,
                ))
            }
            (None, None) => None,
            (Some([id]), None) => Some(*id),
            (Some(ids), None) => {
                for &id in ids {
                    self.missing.remove(&(purpose, id));
                }
                return Ok(mark(
                    Disposition::Conflict,
                    None,
                    ReviewReason::AmbiguousInstalledAddress,
                ));
            }
        };
        if let Some(id) = existing {
            self.missing.remove(&(purpose, id));
        }
        self.charge(384 + address.1.capacity() + entry.key.as_ref().map_or(0, String::capacity))?;
        if let Some(index) = self
            .offered
            .insert((address, alias.map(|id| id.point)), previous.len())
        {
            previous[index] = mark(
                Disposition::Conflict,
                previous[index].existing_id,
                ReviewReason::MultipleCandidatesForOneAddress,
            );
            return Ok(mark(
                Disposition::Conflict,
                existing,
                ReviewReason::MultipleCandidatesForOneAddress,
            ));
        }
        let Some(id) = existing else {
            let Some(key) = entry.key else {
                return Ok(mark(
                    Disposition::New,
                    None,
                    ReviewReason::MissingBusinessKey,
                ));
            };
            let key = (purpose, key);
            if let Some(&used) = self.keys.get(&key) {
                return Ok(mark(
                    Disposition::Conflict,
                    Some(used),
                    ReviewReason::BusinessKeyTakenAddressIsDistinct,
                ));
            }
            if let Some(index) = self.proposed.insert(key, previous.len()) {
                previous[index] = mark(
                    Disposition::Conflict,
                    None,
                    ReviewReason::DuplicateProposedKey,
                );
                return Ok(mark(
                    Disposition::Conflict,
                    None,
                    ReviewReason::DuplicateProposedKey,
                ));
            }
            return Ok(mark(Disposition::New, None, ReviewReason::NewCoordinate));
        };
        if let Some(offer) = method {
            let action = self
                .actions
                .get(&id)
                .ok_or(EngineeringError::Integrity("missing indexed action"))?;
            if let ActionTarget::OpcuaMethod(current) = &action.target.0 {
                if offer.signature() != &current.signature {
                    return Ok(mark(
                        Disposition::Changed,
                        Some(id),
                        ReviewReason::MethodSignatureChanged,
                    ));
                }
            }
            return Ok(
                if action.name != entry.label || entry.key.as_ref() != Some(&action.command) {
                    mark(Disposition::Site, Some(id), ReviewReason::KeptSiteFields)
                } else {
                    mark(Disposition::Same, Some(id), ReviewReason::Retained)
                },
            );
        }
        let point = self
            .points
            .get(&id)
            .ok_or(EngineeringError::Integrity("missing indexed point"))?;
        if entry
            .data_type
            .is_some_and(|kind| point.data_type != kind.into())
        {
            return Ok(mark(
                Disposition::Changed,
                Some(id),
                ReviewReason::TypeConflict,
            ));
        }
        if entry.readable != (point.access_mode != AccessMode::Write)
            || !entry.writable && point.access_mode != AccessMode::Read
        {
            return Ok(mark(
                Disposition::Changed,
                Some(id),
                ReviewReason::AccessChanged,
            ));
        }
        if let Some(data) = self.earlier.get(&(purpose, id)) {
            let peak = value_bound_from_slice(data.as_bytes(), 0)
                .map_err(|_| EngineeringError::Integrity("prior field layout"))?
                .peak;
            let _lease = self
                .credit
                .budget()
                .reserve(peak.saturating_add(data.len() * 3 + 4096))
                .ok_or(EngineeringError::Capacity("prior declaration decode"))?;
            let prior: Entry = serde_json::from_str(data)?;
            if !same_declaration(self.protocol, &prior, &entry)
                .map_err(|_| EngineeringError::Integrity("invalid previous native attributes"))?
            {
                return Ok(mark(
                    Disposition::Changed,
                    Some(id),
                    ReviewReason::SourceFieldsChanged,
                ));
            }
        }
        if point.name != entry.label
            || entry.key.as_ref() != Some(&point.key)
            || entry.unit != point.unit
            || point.transform_data_type.is_some()
            || point.transform_scale.is_some()
            || point.transform_offset.is_some()
            || point.transform_negate
            || point.min_value.is_some()
            || point.max_value.is_some()
        {
            Ok(mark(
                Disposition::Site,
                Some(id),
                ReviewReason::KeptSiteFields,
            ))
        } else {
            Ok(mark(Disposition::Same, Some(id), ReviewReason::Retained))
        }
    }
}
