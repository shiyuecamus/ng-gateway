//! Expand only selections endorsed by the typed model compiler. Never rebuild an installed subtree
//! from a partial SCL/MMS list. A channel's native report/GOOSE membership remains complete.

use super::{domain, Projection, Selected};
use crate::{
    channel_configuration::identifiers::Table,
    commissioning::conflict,
    persistence::{
        channel::ActiveModel as ChannelActiveModel, device::Model as DeviceModel,
        integer_enum::Status,
    },
};
use ng_gateway_domain::{
    domain::{
        commissioning::{
            candidate::{Intent, Selection},
            comparison::SourceRow,
            iec61850::Project,
            invalid, Draft,
        },
        engineering_publication::CompiledAcquisition,
    },
    enums::common::{AccessMode, CollectionType},
    error::{engineering::EngineeringError, storage::StorageError, NGResult},
};
use ng_gateway_models::commissioning::binding::Iec61850;
use sea_orm::{ActiveValue::Set, TryIntoModel};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

impl Projection {
    pub(in crate::commissioning::publication) fn engineering(
        &mut self,
        draft: &Draft,
        project: &Project,
        changed: bool,
    ) -> NGResult<()> {
        let reference = project.stored.reference;
        let mapping = &project.mapping.page;
        let proposal = &project.request;
        proposal.check_target(draft)?;
        if draft.engineering != Some(reference)
            || reference.asset != mapping.digest
            || mapping.points.len() != reference.points
            || self.topology.channel.driver_id != proposal.channel.driver_id
            || draft.channel_id.is_none()
                && draft.target.channel.as_ref() != Some(&proposal.connection())
        {
            return Err(conflict(
                "the IEC mapping no longer matches the selected channel",
            ));
        }
        let mut by_domain = HashMap::new();
        let mut names = HashSet::new();
        for (position, (device, _, _)) in self.topology.devices.iter().enumerate() {
            let logical = domain(device.driver_config.as_ref())?;
            if by_domain.insert(logical.to_owned(), position).is_some() {
                return Err(invalid("ambiguous MMS domain"));
            }
            names.insert(device.device_name.clone());
        }
        let mut devices = Vec::with_capacity(mapping.devices.len());
        for (index, logical) in mapping.devices.iter().enumerate() {
            let position = if let Some(&position) = by_domain.get(&logical.domain) {
                position
            } else {
                if draft.device_id.is_some() {
                    return Err(invalid("the IEC domain is outside the selected device"));
                }
                let name = mapping.device_name(index)?.to_owned();
                if !names.insert(name.clone()) {
                    return Err(conflict(
                        "IEC device name already belongs to another domain",
                    ));
                }
                let position = self.topology.devices.len();
                let row = DeviceModel {
                    id: self.next.next(Table::Device)?,
                    channel_id: self.topology.channel.id,
                    device_name: name,
                    device_type: "IEC61850".into(),
                    status: Status::Enabled,
                    driver_config: Some(serde_json::json!({"logicalDevice":logical.domain})),
                };
                self.delta.members.devices.push(row.clone());
                self.topology.devices.push((row, Vec::new(), Vec::new()));
                self.impact.new_devices += 1;
                by_domain.insert(logical.domain.clone(), position);
                position
            };
            if draft
                .device_id
                .is_some_and(|id| id != self.topology.devices[position].0.id)
            {
                return Err(invalid(
                    "engineering proposal exceeds its selected device scope",
                ));
            }
            devices.push(position);
        }
        let mut ids = Vec::with_capacity(mapping.points.len());
        for (index, point) in mapping.points.iter().enumerate() {
            let position = *devices
                .get(point.device_index)
                .ok_or(EngineeringError::Integrity("IEC device ordinal"))?;
            let entry = mapping.candidate(index)?;
            let device_id = self.topology.devices[position].0.id;
            let previous = self
                .index
                .by_address
                .get(&(device_id, entry.native_id.clone()))
                .and_then(|rows| match rows.as_slice() {
                    [i] => self.topology.devices[position].1.get(*i),
                    _ => None,
                });
            let read_only = point.access_mode == AccessMode::Read;
            // A read-only reimport cannot revoke a separately engineered writer.
            let retain_writer = read_only
                && previous.is_some_and(|p| {
                    matches!(
                        Iec61850::try_from(&p.driver_config),
                        Ok(Iec61850::ReadWrite { .. })
                    )
                });
            let selected = Selected {
                location: SourceRow {
                    source_id: reference.source_id,
                    ordinal: u32::try_from(index + 1)?,
                },
                observed: false,
                endpoint: None,
                entry,
                engineered: Some((position, point.r#type)),
                choice: Selection {
                    reconciled: None,
                    device_ref: format!("domain-{}", point.device_index),
                    intent: Intent::Add,
                    name: Some(point.name.clone()),
                    key: Some(point.key.clone()),
                    data_type: Some(point.data_type),
                    access: (!retain_writer).then_some(point.access_mode),
                    unit: None,
                    scale: None,
                    offset: None,
                    negate: None,
                    write_binding: None,
                    applications: Vec::new(),
                    feedback: Vec::new(),
                },
            };
            if let Some(id) = self.project(selected)? {
                ids.push(id);
            }
        }
        self.impact.engineering_changed = changed;
        if self.impact.conflict_count != 0 {
            return Ok(());
        }
        let (mut mode, mut configuration) =
            mapping.driver_config(&proposal.channel.connection_config, &ids)?;
        let prior = &self.topology.channel;
        if draft.channel_id.is_some() {
            let protocol = prior.driver_config.get("protocol");
            if protocol.is_some()
                && configuration.get("protocol") != protocol
                && !self.index.by_address.is_empty()
            {
                return Err(invalid(
                    "a populated IEC channel cannot switch its transport protocol",
                ));
            }
            match &mapping.acquisition {
                CompiledAcquisition::Mms { .. } => {
                    preserve_sources(
                        prior.driver_config.get("reportSources"),
                        &mut configuration["reportSources"],
                        true,
                    )?;
                    if configuration["reportSources"]
                        .as_array()
                        .is_some_and(|items| !items.is_empty())
                    {
                        mode = CollectionType::Report;
                    }
                }
                CompiledAcquisition::Goose { .. } => {
                    preserve_sources(
                        prior.driver_config.get("sources"),
                        &mut configuration["sources"],
                        false,
                    )?;
                }
            }
        }
        let mut channel = proposal.connection();
        channel.collection_type = mode;
        if mode == CollectionType::Report {
            channel.period = None;
        }
        channel.driver_config = configuration;
        let mut row = ChannelActiveModel::try_from(channel).map_err(StorageError::database)?;
        row.id = Set(prior.id);
        let next = row.try_into_model().map_err(StorageError::database)?;
        self.impact.channel_changed = draft.channel_id.is_some() && prior != &next;
        self.topology.channel = next;
        Ok(())
    }
}

/// Preserve distinct source identities and unselected point associations. A different ConfRev,
/// member order or source declaration needs an explicit complete re-engineering decision.
fn preserve_sources(prior: Option<&Value>, new: &mut Value, report: bool) -> NGResult<()> {
    let Some(prior) = prior else {
        return Ok(());
    };
    let role = if report { "rcb" } else { "id" };
    let prior = prior
        .as_array()
        .ok_or_else(|| invalid("invalid installed IEC sources"))?;
    let new = new
        .as_array_mut()
        .ok_or_else(|| invalid("invalid mapped IEC sources"))?;
    let mut positions = HashMap::new();
    let identity = |item: &Value| -> NGResult<String> {
        Ok(serde_json::to_string(
            item.get(role)
                .ok_or_else(|| invalid("missing IEC source identity"))?,
        )?)
    };
    for (i, source) in new.iter().enumerate() {
        if positions.insert(identity(source)?, i).is_some() {
            return Err(invalid("duplicate IEC source identity"));
        }
    }
    for source in prior {
        let key = identity(source)?;
        let Some(&index) = positions.get(&key) else {
            positions.insert(key, new.len());
            new.push(source.clone());
            continue;
        };
        let candidate = &mut new[index];
        if candidate == source {
            continue;
        }
        if !report {
            return Err(conflict(
                "a GOOSE source cannot silently change its declaration or publisher",
            ));
        }
        let mut installed = source.clone();
        let existing = installed
            .get_mut("points")
            .ok_or_else(|| invalid("missing RCB point bindings"))?
            .take();
        let mut points = candidate
            .get_mut("points")
            .ok_or_else(|| invalid("missing selected RCB point bindings"))?
            .take();
        if installed != *candidate {
            return Err(conflict(
                "RCB declaration, data-set membership or ConfRev changed",
            ));
        }
        let records = points
            .as_array_mut()
            .ok_or_else(|| invalid("invalid RCB bindings"))?;
        let mut by_id = HashMap::new();
        for (i, entry) in records.iter().enumerate() {
            let id = entry["pointId"]
                .as_i64()
                .ok_or_else(|| invalid("missing RCB point identity"))?;
            if by_id.insert(id, i).is_some() {
                return Err(invalid("duplicate RCB point binding"));
            }
        }
        for binding in existing
            .as_array()
            .ok_or_else(|| invalid("invalid installed RCB bindings"))?
        {
            let id = binding["pointId"]
                .as_i64()
                .ok_or_else(|| invalid("missing installed RCB point ID"))?;
            if let Some(&i) = by_id.get(&id) {
                if records[i] != *binding {
                    return Err(conflict(
                        "a retained RCB point moved to another data-set member",
                    ));
                }
            } else {
                by_id.insert(id, records.len());
                records.push(binding.clone());
            }
        }
        candidate["points"] = points;
    }
    Ok(())
}
