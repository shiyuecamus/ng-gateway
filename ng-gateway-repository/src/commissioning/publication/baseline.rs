//! Compare on the exact immutable version seen at draft creation. Channel changes
//! and native binding moves cannot be acknowledged as presentation-field edits.

use super::{
    super::{conflict, required},
    projection,
    rows::Selected,
};
use crate::{
    commissioning::archive::Decoder,
    configuration_change::ChannelTopology,
    persistence::{
        action::Model as ActionModel, channel::Model as ChannelModel, device::Model as DeviceModel,
        point::Model as PointModel,
    },
    writer::fingerprint::Transcript,
};
use ng_gateway_domain::{
    domain::commissioning::{
        candidate::{coordinate, Intent},
        Draft,
    },
    error::{engineering::EngineeringError, NGResult},
    json_bound::value_bound_from_slice,
};
use ng_gateway_models::commissioning::{Protocol, SiteField};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use sea_orm::DatabaseTransaction;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::{
    collections::{HashMap, HashSet},
    time::Instant,
};

/// Included in the sealed dependency transcript and rechecked inside the final write fence.
#[derive(Serialize)]
pub(super) struct Identity {
    channel: i32,
    revision: i64,
    head: i64,
    bytes: usize,
    content: [u8; 32],
    topology: [u8; 32],
}

impl Identity {
    pub(super) async fn read(tx: &DatabaseTransaction, draft: &Draft, head: i64) -> NGResult<Self> {
        let (Some(channel), Some(base)) = (draft.channel_id, draft.base_revision) else {
            return Err(conflict("draft is missing its original version"));
        };
        let restore = draft.target.restoration;
        let revision = restore.map_or(base, |v| v.target.revision);
        if restore.is_some_and(|v| v.target.head != head || base != head || draft.selected != 0) {
            return Err(conflict(
                "a historical proposal cannot be rebased; select the current version again",
            ));
        }
        if revision >= head || draft.engineering.is_some() {
            return Err(conflict(
                "reopen the engineering mapping against the current version",
            ));
        }
        let row = required(
            tx,
            "SELECT topology_digest,content_digest,content_bytes AS bytes FROM channel_revision
             WHERE channel_id=? AND revision=?",
            [channel.into(), revision.into()],
        )
        .await?;
        let content = row.digest("content_digest")?;
        if restore.is_some_and(|v| v.target.digest != content) {
            return Err(conflict(
                "historical content identity differs from the selected version",
            ));
        }
        Ok(Self {
            channel,
            revision,
            head,
            bytes: usize::try_from(row.field::<i64>("bytes")?)?,
            content,
            topology: row.digest("topology_digest")?,
        })
    }

    /// Read the bounded body from this same snapshot. JSON work happens after releasing it.
    pub(super) async fn load(
        &self,
        tx: &DatabaseTransaction,
        budget: &ByteBudget,
        limit: usize,
    ) -> NGResult<Original> {
        if self.bytes == 0 || self.bytes > limit {
            return Err(EngineeringError::Capacity("draft baseline size").into());
        }
        let storage = budget
            .reserve(self.bytes.saturating_mul(2))
            .ok_or(EngineeringError::Capacity("draft baseline bytes"))?;
        let body=required(tx,"SELECT content FROM channel_revision WHERE channel_id=? AND revision=? AND content_bytes=?",
            [self.channel.into(),self.revision.into(),i64::try_from(self.bytes)?.into()]).await?.field::<Vec<u8>>("content")?;
        Ok(Original {
            body,
            _storage: storage,
        })
    }
}

/// Retain borrowed source rows while parsing only one model at a time.
pub(super) struct Original {
    body: Vec<u8>,
    _storage: ByteLease,
}

#[derive(Deserialize)]
struct View<'a> {
    #[serde(borrow)]
    topology: Topology<'a>,
}

#[derive(Deserialize)]
struct Topology<'a> {
    #[serde(borrow)]
    channel: &'a RawValue,
    #[serde(borrow)]
    devices: Vec<Members<'a>>,
}

type Members<'a> = (&'a RawValue, Vec<&'a RawValue>, Vec<&'a RawValue>);

/// Every baseline item remains bound to its business identity, even after removal.
pub(super) struct Baseline {
    head: i64,
    pub channel: ChannelModel,
    pub devices: HashMap<i32, DeviceModel>,
    pub points: HashMap<i32, PointModel>,
    pub actions: HashMap<i32, ActionModel>,
    addresses: HashSet<(i32, String)>,
    _storage: ByteLease,
}

fn decode<'a, T: Deserialize<'a>>(
    raw: &'a RawValue,
    storage: &mut ByteLease,
    deadline: Option<Instant>,
) -> NGResult<T> {
    if deadline.is_some_and(|v| Instant::now() >= v) {
        return Err(EngineeringError::Deadline.into());
    }
    let size = value_bound_from_slice(raw.get().as_bytes(), 0)
        .map_err(|_| EngineeringError::Integrity("baseline row encoding"))?;
    if !storage.grow(size.peak.saturating_add(512 + size_of::<T>() * 4)) {
        return Err(EngineeringError::Capacity("baseline row storage").into());
    }
    Ok(serde_json::from_str(raw.get())?)
}

impl Original {
    /// Both the archive and its independently framed topology must match. Do not trust
    /// an outer content hash if the original topology has been replaced.
    pub(super) fn decode(
        self,
        identity: &Identity,
        channel: &ChannelTopology,
        draft: &Draft,
        deadline: Option<Instant>,
    ) -> NGResult<Baseline> {
        if deadline.is_some_and(|end| Instant::now() >= end) {
            return Err(EngineeringError::Deadline.into());
        }
        let budget = self._storage.budget();
        let original =
            Decoder::new(budget).original(self.body, identity.bytes, identity.content)?;
        let _index = budget
            .reserve(identity.bytes.saturating_add(4096))
            .ok_or(EngineeringError::Capacity("archived row offsets"))?;
        let view: View = serde_json::from_slice(&original)?;
        let body = view.topology;
        let mut proof = Transcript::new(identity.bytes.saturating_mul(2));
        proof.row(0, &body.channel)?;
        for (device, _, _) in &body.devices {
            proof.row(1, device)?;
        }
        for (_, points, _) in &body.devices {
            for value in points {
                proof.row(2, value)?;
            }
        }
        for (_, _, actions) in &body.devices {
            for value in actions {
                proof.row(3, value)?;
            }
        }
        if proof.finish().0 != identity.topology {
            return Err(conflict("original topology fingerprint changed"));
        }
        let mut storage = ByteLease::new(budget.clone());
        let original: ChannelModel = decode(body.channel, &mut storage, deadline)?;
        let installed = &channel.channel;
        if original.id != identity.channel
            || original.id != installed.id
            || original.driver_id != installed.driver_id
            || draft.target.restoration.is_none()
                && (original.driver_config != installed.driver_config
                    || original.status != installed.status
                    || original.connection_policy != installed.connection_policy)
        {
            return Err(conflict(
                "the connection or operation state changed; reopen this channel",
            ));
        }
        let mut devices = HashMap::new();
        let mut points = HashMap::new();
        let mut actions = HashMap::new();
        let mut addresses = HashSet::new();
        for (raw, measurements, commands) in body.devices {
            let device: DeviceModel = decode(raw, &mut storage, deadline)?;
            let id = device.id;
            let parent = match draft.protocol {
                Protocol::Iec104 => projection::station(device.driver_config.as_ref())?,
                Protocol::Iec61850 => projection::domain(device.driver_config.as_ref())?.to_owned(),
                Protocol::OpcUa => String::new(),
            };
            if device.channel_id != installed.id || devices.insert(id, device).is_some() {
                return Err(conflict("ambiguous original device"));
            }
            for raw in measurements {
                let point: PointModel = decode(raw, &mut storage, deadline)?;
                let native = coordinate(draft.protocol, &parent, &point.driver_config)?;
                if !storage.grow(128 + native.capacity()) {
                    return Err(EngineeringError::Capacity("baseline address index").into());
                }
                addresses.insert((id, native));
                if point.device_id != id || points.insert(point.id, point).is_some() {
                    return Err(conflict("ambiguous original point"));
                }
            }
            for raw in commands {
                let action: ActionModel = decode(raw, &mut storage, deadline)?;
                if action.device_id != id || actions.insert(action.id, action).is_some() {
                    return Err(conflict("ambiguous original action"));
                }
            }
        }
        for target in &draft.target.devices {
            if let Some(id) = target.device_id {
                let original = devices
                    .get(&id)
                    .ok_or_else(|| conflict("the original device is missing"))?;
                let current = channel
                    .devices
                    .binary_search_by_key(&id, |d| d.0.id)
                    .ok()
                    .map(|n| &channel.devices[n].0)
                    .ok_or_else(|| conflict("the installed device was removed"))?;
                if original.driver_config != current.driver_config
                    || original.status != current.status
                {
                    return Err(conflict(
                        "device address or state changed; reopen the correct target",
                    ));
                }
            }
        }
        Ok(Baseline {
            head: identity.head,
            channel: original,
            devices,
            points,
            actions,
            addresses,
            _storage: storage,
        })
    }
}

impl Baseline {
    /// Reconstitute the original deterministic device and member order, retaining
    /// the existing charge during native validation and ownership transfer.
    pub(super) fn into_topology(mut self, credit: &mut ByteLease) -> NGResult<ChannelTopology> {
        if !credit.merge(&mut self._storage) {
            return Err(EngineeringError::Capacity("restored channel overlap").into());
        }
        let mut devices = self
            .devices
            .into_values()
            .map(|device| (device, Vec::new(), Vec::new()))
            .collect::<Vec<_>>();
        devices.sort_unstable_by_key(|v| v.0.id);
        for point in self.points.into_values() {
            let index = devices
                .binary_search_by_key(&point.device_id, |v| v.0.id)
                .map_err(|_| conflict("invalid historical point owner"))?;
            devices[index].1.push(point);
        }
        for action in self.actions.into_values() {
            let index = devices
                .binary_search_by_key(&action.device_id, |v| v.0.id)
                .map_err(|_| conflict("invalid historical action owner"))?;
            devices[index].2.push(action);
        }
        for (_, points, actions) in &mut devices {
            points.sort_unstable_by_key(|point| point.id);
            actions.sort_unstable_by_key(|action| action.id);
        }
        Ok(ChannelTopology {
            channel: self.channel,
            devices,
        })
    }

    /// Reject resurrection of a removed coordinate, retargeting and unreviewed grants.
    pub(super) fn protect(
        &self,
        row: &Selected,
        location: &(i32, String),
        current: Option<&PointModel>,
    ) -> bool {
        let device = location.0;
        let Some(installed) = current else {
            return !self.addresses.contains(location) && row.choice.reconciled.is_none();
        };
        if matches!(row.choice.intent, Intent::Associate { .. })
            && self.addresses.contains(location)
        {
            return false;
        }
        let Some(old) = self.points.get(&installed.id) else {
            return false;
        };
        old.device_id == device
            && installed.device_id == device
            && old.key == installed.key
            && old.access_mode == installed.access_mode
            && old.r#type == installed.r#type
            && old.data_type == installed.data_type
            && old.driver_config == installed.driver_config
            && old.transform_data_type == installed.transform_data_type
            && old.max_value == installed.max_value
            && old.min_value == installed.min_value
            && (row.choice.intent == Intent::Add || old == installed)
    }

    /// Identical values converge. Disjoint concurrent edits keep the online field.
    pub(super) fn overlaps(
        &self,
        row: &Selected,
        installed: &PointModel,
        next: &PointModel,
    ) -> Vec<SiteField> {
        let Some(old) = self.points.get(&installed.id) else {
            return Vec::new();
        };
        let accepted = row.choice.reconciled.as_ref().filter(|resolution| {
            resolution.point_id == installed.id && i64::from(resolution.revision) == self.head
        });
        let mut fields = Vec::new();
        macro_rules! compare {
            ($key:ident,$name:ident) => {
                if old.$key != installed.$key
                    && installed.$key != next.$key
                    && !accepted
                        .is_some_and(|resolution| resolution.fields.contains(&SiteField::$name))
                {
                    fields.push(SiteField::$name);
                }
            };
        }
        compare!(name, Name);
        compare!(unit, Unit);
        compare!(transform_scale, TransformScale);
        compare!(transform_offset, TransformOffset);
        compare!(transform_negate, TransformNegate);
        fields
    }
}
