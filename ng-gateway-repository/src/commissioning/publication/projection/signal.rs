//! Resolve against the frozen topology first. Only an accepted resolution
//! may allocate an identifier, reserve a business key or modify the topology.

use super::{apply, Delta, Grant, Index, Origin, Projection, Selected};
use crate::{
    channel_configuration::identifiers::Table,
    persistence::{
        integer_enum::{AccessMode as StoredAccess, DataPointType, Status},
        point::Model as PointModel,
    },
};
use ng_gateway_domain::{
    domain::commissioning::{
        binding::{Binding, Located, Prior, Signal},
        candidate::Intent,
    },
    error::{engineering::EngineeringError, NGResult},
};
use ng_gateway_models::{
    commissioning::{EntryKind, ReviewReason},
    value::data_type::DataType,
};
use std::mem;

/// Each address lives inside precisely one installed or proposed device.
#[derive(PartialEq, Eq, Hash)]
pub(super) struct Address {
    key: (i32, String),
    alias: Option<i32>,
}

struct Blocked {
    current: Option<i32>,
    reason: ReviewReason,
}

impl Blocked {
    fn at(current: Option<i32>, reason: ReviewReason) -> Self {
        Self { current, reason }
    }
}

/// Association is an explicit read-address substitution. It never inherits a writer.
#[derive(Clone, Copy)]
enum Target {
    New,
    Same(usize),
    Rebind(usize),
    Remove(usize),
}

impl Target {
    fn position(self) -> Option<usize> {
        match self {
            Self::New => None,
            Self::Same(pos) | Self::Rebind(pos) | Self::Remove(pos) => Some(pos),
        }
    }
}

impl Index {
    fn address(
        &self,
        location: &Address,
        points: &[PointModel],
        input: &Signal<'_>,
    ) -> Result<Option<usize>, Blocked> {
        if self.coordinates.contains(location) {
            return Err(Blocked::at(
                None,
                ReviewReason::MultipleCandidatesForOneAddress,
            ));
        }
        let found = match self.by_address.get(&location.key).map(Vec::as_slice) {
            None => None,
            Some([pos]) => Some(*pos),
            Some(positions) => {
                let Some(id) = input.installed else {
                    return Err(Blocked::at(None, ReviewReason::AmbiguousInstalledAddress));
                };
                positions
                    .iter()
                    .copied()
                    .find(|pos| points[*pos].id == id.point)
            }
        };
        let current = found.map(|pos| points[pos].id);
        input
            .check_alias(Some(location.key.0), current)
            .map_err(|reason| Blocked::at(current, reason))?;
        Ok(found)
    }

    fn target(
        &self,
        row: &Selected,
        device: usize,
        points: &[PointModel],
        position: Option<usize>,
    ) -> Result<Target, Blocked> {
        let found = position.map(|pos| points[pos].id);
        let target = match row.choice.intent {
            Intent::Remove { existing_id } => match position {
                Some(pos) if found == Some(existing_id) => Target::Remove(pos),
                _ => {
                    return Err(Blocked::at(
                        found,
                        ReviewReason::RemovalRequiresExactInstalledMatch,
                    ))
                }
            },
            Intent::Associate { point_id } => {
                if found.is_some() {
                    return Err(Blocked::at(found, ReviewReason::AddressAlreadyInUse));
                }
                let Some(&(owner, pos)) = self.by_id.get(&point_id) else {
                    return Err(Blocked::at(None, ReviewReason::UnknownAssociation));
                };
                if owner != device
                    || !row.entry.readable
                    || points[pos].access_mode == StoredAccess::Write
                {
                    return Err(Blocked::at(
                        Some(point_id),
                        ReviewReason::AssociationRequiresSameDeviceAndReadAccess,
                    ));
                }
                Target::Rebind(pos)
            }
            Intent::Add => position.map_or(Target::New, Target::Same),
        };
        if let Some(id) = target.position().map(|pos| points[pos].id) {
            if self.claimed.contains(&id) {
                return Err(Blocked::at(
                    Some(id),
                    ReviewReason::MultipleCandidatesForOneBusinessPoint,
                ));
            }
        }
        Ok(target)
    }
}

impl Selected {
    fn data_type(&self, previous: Option<&PointModel>) -> Result<DataType, ReviewReason> {
        let declared = self
            .entry
            .data_type
            .or(self.choice.data_type)
            .ok_or(ReviewReason::MissingDataType)?;
        if self.choice.data_type.is_some_and(|kind| kind != declared)
            || previous.is_some_and(|p| p.data_type != declared.into())
        {
            return Err(ReviewReason::TypeConflict);
        }
        Ok(declared)
    }

    fn site_fields(&self, point: &mut PointModel) {
        if let Some((_, kind)) = self.engineered {
            point.r#type = kind.into();
        }
        if let Some(name) = &self.choice.name {
            point.name.clone_from(name);
        }
        apply(&mut point.unit, &self.choice.unit);
        apply(&mut point.transform_scale, &self.choice.scale);
        apply(&mut point.transform_offset, &self.choice.offset);
        if let Some(negate) = self.choice.negate {
            point.transform_negate = negate;
        }
    }

    fn new_point(
        &self,
        device_id: i32,
        id: i32,
        key: String,
        kind: DataType,
        binding: Binding,
    ) -> PointModel {
        PointModel {
            id,
            device_id,
            key,
            name: self.entry.label.clone(),
            r#type: DataPointType::Telemetry,
            data_type: kind.into(),
            access_mode: binding.access.into(),
            unit: self.entry.unit.clone(),
            min_value: None,
            max_value: None,
            transform_data_type: None,
            transform_scale: None,
            transform_offset: None,
            transform_negate: false,
            driver_config: binding.configuration,
        }
    }
}

/// Both review and SQL originate from the same resolved operation.
enum Effect {
    Create,
    Keep,
    Edit(usize),
    Rebind(usize),
}

impl Effect {
    fn reason(&self, row: &Selected, point: &PointModel) -> ReviewReason {
        match self {
            Self::Keep if row.entry.label != point.name || row.entry.unit != point.unit => {
                ReviewReason::KeptSiteFields
            }
            Self::Keep => ReviewReason::Retained,
            Self::Edit(_) => ReviewReason::FieldOverride,
            Self::Rebind(_) => ReviewReason::ReadAddressChangedGrantsRemoved,
            Self::Create if row.observed => ReviewReason::AddObserved,
            Self::Create => ReviewReason::AddAwaitingFirstSample,
        }
    }
}

impl Delta {
    fn include(&mut self, row: &Selected, point: &PointModel, status: Status, effect: &Effect) {
        self.origins.push(Origin {
            device: point.device_id,
            business_key: point.key.clone(),
            collect: point.access_mode != StoredAccess::Write && status == Status::Enabled,
            kind: EntryKind::Point,
            id: point.id,
            source: row.location.source_id,
            ordinal: row.location.ordinal,
            rebind: matches!(effect, Effect::Rebind(_)),
        });
        let replace = matches!(effect, Effect::Edit(_)) && row.choice.access.is_some();
        let declared = !row.choice.applications.is_empty() || !row.choice.feedback.is_empty();
        if point.access_mode != StoredAccess::Read
            && (replace || (matches!(effect, Effect::Create) && declared))
        {
            self.grants.push(Grant {
                replace,
                kind: EntryKind::Point,
                id: point.id,
                device: point.device_id,
                applications: row.choice.applications.clone(),
                rules: row.choice.feedback.clone(),
                feedback: Vec::new(),
            });
        }
    }
}

impl Projection {
    fn locate(
        &self,
        row: &Selected,
        d: usize,
        input: &Signal<'_>,
        location: &Address,
    ) -> Result<Target, Blocked> {
        let points = &self.topology.devices[d].1;
        let current = self.index.address(location, points, input)?;
        let target = self.index.target(row, d, points, current)?;
        let previous = target.position().map(|pos| &points[pos]);
        if self
            .catalog
            .baseline
            .as_ref()
            .is_some_and(|base| !base.protect(row, &location.key, previous))
        {
            return Err(Blocked::at(
                previous.map(|p| p.id),
                ReviewReason::ConcurrentBindingConflict,
            ));
        }
        Ok(target)
    }

    pub(super) fn signal(
        &mut self,
        row: &Selected,
        d: usize,
        candidate: Located<'_>,
    ) -> NGResult<Option<i32>> {
        let (device, points, _) = &self.topology.devices[d];
        let device_id = device.id;
        let Located {
            coordinate,
            signal: input,
        } = candidate;
        let location = Address {
            key: (device_id, coordinate),
            alias: input.installed.map(|id| id.point),
        };
        let target = match self.locate(row, d, &input, &location) {
            Ok(target) => target,
            Err(failure) => return self.block(row, failure.current, failure.reason),
        };
        let previous = target.position().map(|pos| &points[pos]);
        let old = previous.map(|p| p.id);
        if let Target::Remove(pos) = target {
            let existing = points[pos].id;
            self.catalog
                .point(row, device, previous, None, ReviewReason::Remove)?;
            self.index.coordinates.insert(location);
            self.index.claimed.insert(existing);
            self.delta.members.removed.push(existing);
            self.impact.removed += 1;
            self.impact.retained -= 1;
            self.note(row, old, ReviewReason::Remove);
            return Ok(Some(existing));
        }
        let kind = match row.data_type(previous) {
            Ok(kind) => kind,
            Err(reason) => return self.block(row, old, reason),
        };
        let prior = previous.map(|p| Prior {
            access: p.access_mode.into(),
            configuration: &p.driver_config,
        });
        let binding = match input.bind(&row.choice, prior, row.engineered.is_some()) {
            Ok(proposed) => proposed,
            Err(reason) => return self.block(row, old, reason),
        };
        let mut next = self.next;
        let mut point = if let Some(installed) = previous {
            if row
                .choice
                .key
                .as_deref()
                .is_some_and(|key| key != installed.key)
            {
                return self.block(row, old, ReviewReason::BusinessKeyIsStable);
            }
            let mut proposal = installed.clone();
            proposal.access_mode = binding.access.into();
            proposal.driver_config = binding.configuration;
            proposal
        } else {
            let Some(key) = row.choice.key.as_ref().or(row.entry.key.as_ref()) else {
                return self.block(row, None, ReviewReason::MissingBusinessKey);
            };
            if let Some(&id) = self.index.keys.get(&(device_id, key.clone())) {
                return self.block(
                    row,
                    Some(id),
                    ReviewReason::BusinessKeyTakenAddressIsDistinct,
                );
            }
            row.new_point(
                device_id,
                next.next(Table::Point)?,
                key.clone(),
                kind,
                binding,
            )
        };
        row.site_fields(&mut point);
        if let (Some(base), Some(prior)) = (&self.catalog.baseline, previous) {
            let overlaps = base.overlaps(row, prior, &point);
            if !overlaps.is_empty() {
                self.catalog
                    .conflict(row, device, prior, &point, overlaps)?;
                self.reject(row, old, ReviewReason::ConcurrentFieldConflict);
                return Ok(None);
            }
        }
        let effect = match target {
            Target::New => Effect::Create,
            Target::Same(_)
                if previous == Some(&point)
                    && row.choice.feedback.is_empty()
                    && row.choice.applications.is_empty() =>
            {
                Effect::Keep
            }
            Target::Same(pos) => Effect::Edit(pos),
            Target::Rebind(pos) => Effect::Rebind(pos),
            Target::Remove(_) => {
                return Err(EngineeringError::Integrity("removal entered point assignment").into())
            }
        };
        let id = point.id;
        let reason = effect.reason(row, &point);
        self.catalog
            .point(row, device, previous, Some(&point), reason)?;
        self.next = next;
        self.index.coordinates.insert(location);
        self.index.claimed.insert(id);
        self.delta.include(row, &point, device.status, &effect);
        if reason != ReviewReason::Retained {
            self.note(row, old, reason);
        }
        if !matches!(effect, Effect::Keep)
            && !row.observed
            && point.access_mode != StoredAccess::Write
        {
            self.impact.unobserved += 1;
        }
        match effect {
            Effect::Create => {
                self.index.keys.insert((device_id, point.key.clone()), id);
                self.delta.members.added.push(point.clone());
                self.topology.devices[d].1.push(point);
                self.impact.new_points += 1;
            }
            Effect::Edit(pos) | Effect::Rebind(pos) => {
                let prior = mem::replace(&mut self.topology.devices[d].1[pos], point.clone());
                self.delta.members.edited.push(point.edit(&prior));
                self.impact.changed += 1;
                self.impact.retained -= 1;
            }
            Effect::Keep => {}
        }
        Ok(Some(id))
    }
}
