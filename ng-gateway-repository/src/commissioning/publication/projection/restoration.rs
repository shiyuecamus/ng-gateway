//! Rebuild one earlier topology as a new, explicitly reviewed revision. Historical
//! grants and operator actions are deliberately absent from the proposed delta.

use super::{catalog::Addressed, domain, station, Origin, Projection, Status, StoredAccess};
use crate::{
    commissioning::{
        self, conflict,
        source::{self, Batch, Opening},
    },
    configuration_change::ChannelTopology,
    persistence::{action::Model as ActionModel, point::Model as PointModel},
};
use ng_gateway_domain::{
    domain::commissioning::{
        history::Reference, limits::CommissioningSettings, DraftVersion, Source,
    },
    error::{engineering::EngineeringError, NGResult},
};
use ng_gateway_models::{
    commissioning::{Coverage, Entry, EntryKind, Protocol, SourceKind},
    control::method::ActionTarget,
};
use ng_gateway_runtime::admission::ByteLease;
use ng_gateway_sdk::ffi::wire;
use sea_orm::DatabaseTransaction;
use serde_json::json;
use std::{collections::HashMap, mem, sync::Arc};
use uuid::Uuid;

/// A version-derived source is sealed with the new topology, only after confirmation.
/// Component IDs remain local to this installation and are never taken from a client.
pub(in crate::commissioning::publication) struct Restoring {
    id: Uuid,
    opening: Opening,
    limits: Arc<CommissioningSettings>,
    batches: Vec<Batch>,
    pub bytes: usize,
    pub work: usize,
}

impl Restoring {
    pub(in crate::commissioning::publication) async fn install(
        self,
        tx: &DatabaseTransaction,
        v: DraftVersion,
    ) -> NGResult<()> {
        self.opening.begin(tx, v, &self.limits).await?;
        for batch in self.batches {
            batch.append(tx, v, &self.limits).await?;
        }
        source::seal(tx, v, self.id).await
    }
}

struct Pages {
    id: Uuid,
    batches: Vec<Batch>,
    current: Vec<Entry>,
    after: u32,
    bytes: usize,
}

impl Pages {
    fn push(&mut self, entry: Entry, credit: &mut ByteLease) -> NGResult<u32> {
        let size = wire::encoded_len(131072, &entry)
            .map_err(|_| EngineeringError::Capacity("one archived member"))?;
        if !self.current.is_empty()
            && (self.current.len() >= 256 || self.bytes + size + 2 > 1024 * 1024)
        {
            self.flush(credit)?;
        }
        self.bytes += size + 1;
        self.current.push(entry);
        Ok(self.after + u32::try_from(self.current.len())?)
    }
    fn flush(&mut self, credit: &mut ByteLease) -> NGResult<()> {
        if self.current.is_empty() {
            return Ok(());
        }
        let count = u32::try_from(self.current.len())?;
        if !credit.grow((self.bytes + 1).next_power_of_two() + 4 * size_of::<Batch>()) {
            return Err(EngineeringError::Capacity("historical source page").into());
        }
        let batch = Batch::prepare(self.id, self.after, mem::take(&mut self.current))?;
        self.batches.push(batch);
        self.after += count;
        self.bytes = 1;
        Ok(())
    }
}

fn point_entry(native_id: String, parent: &str, point: &PointModel) -> Entry {
    Entry {
        native_id,
        parent: parent.to_owned(),
        label: point.name.clone(),
        purpose: EntryKind::Point,
        key: Some(point.key.clone()),
        data_type: Some(point.data_type.into()),
        unit: point.unit.clone(),
        readable: point.access_mode != StoredAccess::Write,
        writable: point.access_mode != StoredAccess::Read,
        configuration: point.driver_config.clone(),
        sample: None,
        unavailable: None,
    }
}

fn action_entry(native_id: String, parent: &str, action: &ActionModel) -> NGResult<Entry> {
    let configuration = match &action.target.0 {
        ActionTarget::OpcuaMethod(_) => serde_json::to_value(&action.target)?,
        ActionTarget::Parameters => json!({"target":action.target,"inputs":action.inputs}),
    };
    Ok(Entry {
        native_id,
        parent: parent.into(),
        label: action.name.clone(),
        purpose: EntryKind::Action,
        key: Some(action.command.clone()),
        data_type: None,
        unit: None,
        readable: false,
        writable: true,
        configuration,
        sample: None,
        unavailable: None,
    })
}

impl Projection {
    pub(in crate::commissioning::publication) fn restore(
        &mut self,
        source: Reference,
        mut target: ChannelTopology,
        limits: Arc<CommissioningSettings>,
        credit: &mut ByteLease,
    ) -> NGResult<Restoring> {
        let current = &self.topology;
        let mut pages = Pages {
            id: source.source,
            batches: Vec::new(),
            current: Vec::new(),
            after: 0,
            bytes: 1,
        };
        let _working = credit
            .budget()
            .reserve(4 * 1024 * 1024)
            .ok_or(EngineeringError::Capacity("historical source preparation"))?;
        self.impact.channel_changed = current.channel != target.channel;
        self.impact.retained = 0;
        let count = target
            .devices
            .iter()
            .map(|(_, points, actions)| points.len() + actions.len())
            .sum::<usize>();
        if count > limits.max_candidates {
            return Err(EngineeringError::Limit {
                resource: "draft_candidates",
                requested: count,
                maximum: limits.max_candidates,
            }
            .into());
        }
        if !credit
            .grow((self.index.by_id.len() + count).saturating_mul(384) + target.devices.len() * 512)
        {
            return Err(EngineeringError::Capacity("historical comparison index").into());
        }
        let mut existing_devices = current
            .devices
            .iter()
            .map(|(d, _, _)| (d.id, d))
            .collect::<HashMap<_, _>>();
        let mut existing_points = current
            .devices
            .iter()
            .flat_map(|(_, items, _)| items.iter().map(|item| (item.id, item)))
            .collect::<HashMap<_, _>>();
        let mut existing_actions = current
            .devices
            .iter()
            .flat_map(|(_, _, items)| items.iter().map(|item| (item.id, item)))
            .collect::<HashMap<_, _>>();
        for (device, points, actions) in &target.devices {
            let old = existing_devices.remove(&device.id);
            self.catalog.restored_device(old, Some(device))?;
            match old {
                None => {
                    self.delta.members.devices.push(device.clone());
                    self.impact.new_devices += 1;
                }
                Some(prior) if prior != device => {
                    self.delta
                        .members
                        .edited_devices
                        .push(device.clone().edit(prior));
                    self.impact.edited_devices += 1;
                }
                Some(_) => {}
            }
            let parent = match self.protocol {
                Protocol::Iec104 => station(device.driver_config.as_ref())?,
                Protocol::Iec61850 => domain(device.driver_config.as_ref())?.to_owned(),
                Protocol::OpcUa => String::new(),
            };
            for point in points {
                let prior = existing_points.remove(&point.id);
                if prior.is_some_and(|old| old.device_id != device.id) {
                    return Err(conflict("a historical point moved to another device"));
                }
                let previous = prior
                    .map(|member| {
                        Addressed::point(
                            self.protocol,
                            old.ok_or(EngineeringError::Integrity("missing previous device"))?,
                            member,
                        )
                    })
                    .transpose()?;
                let desired = Addressed::point(self.protocol, device, point)?;
                let unchanged = previous.as_ref() == Some(&desired);
                let rebound = previous
                    .as_ref()
                    .is_some_and(|item| item.native_id != desired.native_id);
                self.catalog.restored_member(
                    EntryKind::Point,
                    device.id,
                    point.id,
                    &point.key,
                    previous.as_ref(),
                    Some(&desired),
                )?;
                if point.access_mode != StoredAccess::Read
                    || prior.is_some_and(|old| old.access_mode != StoredAccess::Read)
                {
                    self.catalog
                        .changed_controls
                        .insert((EntryKind::Point, point.id));
                }
                let entry = point_entry(desired.native_id, &parent, point);
                let collect = entry.readable && device.status == Status::Enabled;
                let ordinal = pages.push(entry, credit)?;
                self.delta.origins.push(Origin {
                    device: device.id,
                    business_key: point.key.clone(),
                    collect,
                    kind: EntryKind::Point,
                    id: point.id,
                    source: source.source,
                    ordinal,
                    rebind: rebound
                        || prior.is_some_and(|old| old.driver_config != point.driver_config),
                });
                if unchanged {
                    self.impact.retained += 1;
                    continue;
                }
                self.impact.unobserved += u32::from(collect);
                if let Some(prior) = prior {
                    self.delta.members.edited.push(point.clone().edit(prior));
                    self.impact.changed += 1;
                } else {
                    self.delta.members.added.push(point.clone());
                    self.impact.new_points += 1;
                }
            }
            for action in actions {
                let old = existing_actions.remove(&action.id);
                if old.is_some_and(|prior| prior.device_id != device.id) {
                    return Err(conflict("a historical action moved to another device"));
                }
                let desired = Addressed::from(action);
                self.catalog.restored_member(
                    EntryKind::Action,
                    device.id,
                    action.id,
                    &action.command,
                    old.map(Addressed::from).as_ref(),
                    Some(&desired),
                )?;
                self.catalog
                    .changed_controls
                    .insert((EntryKind::Action, action.id));
                let ordinal =
                    pages.push(action_entry(desired.native_id, &parent, action)?, credit)?;
                self.delta.origins.push(Origin {
                    device: device.id,
                    business_key: action.command.clone(),
                    collect: false,
                    kind: EntryKind::Action,
                    id: action.id,
                    source: source.source,
                    ordinal,
                    rebind: false,
                });
                match old {
                    None => {
                        self.delta.members.actions.push(action.clone());
                        self.impact.new_actions += 1;
                    }
                    Some(previous) if previous != action => {
                        self.delta
                            .members
                            .edited_actions
                            .push(action.clone().edit(previous));
                        self.impact.changed += 1;
                    }
                    Some(_) => self.impact.retained += 1,
                }
            }
        }
        // Walk the original order again; HashMap iteration must not determine the confirmation digest.
        for (device, points, actions) in &current.devices {
            if existing_devices.contains_key(&device.id) {
                self.catalog.restored_device(Some(device), None)?;
                self.delta.members.removed_devices.push(device.id);
                self.impact.removed_devices += 1;
            }
            for point in points
                .iter()
                .filter(|p| existing_points.contains_key(&p.id))
            {
                self.catalog.restored_member(
                    EntryKind::Point,
                    device.id,
                    point.id,
                    &point.key,
                    Some(&Addressed::point(self.protocol, device, point)?),
                    None,
                )?;
                if point.access_mode != StoredAccess::Read {
                    self.catalog
                        .changed_controls
                        .insert((EntryKind::Point, point.id));
                }
                self.delta.members.removed.push(point.id);
                self.impact.removed += 1;
            }
            for action in actions
                .iter()
                .filter(|a| existing_actions.contains_key(&a.id))
            {
                self.catalog.restored_member(
                    EntryKind::Action,
                    device.id,
                    action.id,
                    &action.command,
                    Some(&Addressed::from(action)),
                    None,
                )?;
                self.catalog
                    .changed_controls
                    .insert((EntryKind::Action, action.id));
                self.delta.members.removed_actions.push(action.id);
                self.impact.removed += 1;
            }
        }
        pages.flush(credit)?;
        let opening = Opening::prepare(Source {
            retired: 0,
            id: source.source,
            kind: SourceKind::Revision,
            label: format!("revision {}", source.target.revision),
            digest: source.target.digest,
            asset: None,
            coverage: Coverage {
                complete: true,
                ..Default::default()
            },
            entries: count,
            created_ms: commissioning::now_ms(),
        })?;
        let bytes = pages
            .batches
            .iter()
            .map(|b| b.rows.capacity())
            .sum::<usize>()
            + pages.batches.capacity() * size_of::<Batch>()
            + 1024;
        let work = count
            + pages.batches.len()
            + self.impact.removed as usize
            + self.impact.removed_devices as usize
            + 2;
        mem::swap(&mut self.topology, &mut target);
        Ok(Restoring {
            id: source.source,
            opening,
            limits,
            batches: pages.batches,
            bytes,
            work,
        })
    }
}
