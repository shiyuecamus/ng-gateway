//! Build the operator's immutable comparison while the approved candidate is in scope.
//! Never decode entire historical versions merely to show a page of prior declarations.

#[cfg(test)]
mod queries;

use super::{
    super::{
        comparison::{MAX_PAGE, PER_PAGE},
        statement, Record,
    },
    baseline::Baseline,
    projection,
    rows::Selected,
};
use crate::{
    configuration_change::ChannelTopology,
    persistence::{
        action::Model as ActionModel, channel::Model as ChannelModel, device::Model as DeviceModel,
        integer_enum::AccessMode, point::Model as PointModel,
    },
    writer::fingerprint::{bounded_json, Transcript},
};
use futures_util::TryStreamExt;
use ng_gateway_domain::{
    domain::commissioning::{
        candidate::{coordinate, validate_entry},
        check_public_config,
        comparison::{Fragment, Item, ReviewTarget, SourceRow},
        publication::Impact,
        published_sources, Draft,
    },
    error::{engineering::EngineeringError, storage::StorageError, NGResult},
    json_bound::value_bound_from_slice,
    ports::commissioning::Document,
};
use ng_gateway_models::{
    commissioning::{
        binding::Sources, ComparisonClass, Entry, EntryKind, Protocol, ReviewReason, SiteField,
    },
    control::method::ActionTarget,
};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use ng_gateway_sdk::{ffi::wire, southward::commissioning::opcua_method_identity};
use sea_orm::{DatabaseTransaction, StreamTrait};
use serde::Serialize;
use serde_json::{
    json,
    value::{to_raw_value, RawValue},
    Value,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    mem::size_of,
    time::Instant,
};

/// Keep the previous row reference distinct from the immutable external declaration itself.
struct Previous {
    device: i32,
    location: SourceRow,
    descriptor: String,
}

/// Look up each adopted original with one indexed scan, independent of the current sample state.
pub(in crate::commissioning) const ACCEPTED:&str="WITH installed(kind,id,device) AS (
    SELECT 'point',p.id,d.id FROM device d CROSS JOIN point p ON p.device_id=d.id WHERE d.channel_id=?1
    UNION ALL
    SELECT 'action',a.id,d.id FROM device d CROSS JOIN action a ON a.device_id=d.id WHERE d.channel_id=?1
)
SELECT m.kind,m.device_id,m.target_id,m.source_id,m.ordinal,c.descriptor
FROM installed t CROSS JOIN configuration_member m ON m.channel_id=?1 AND m.kind=t.kind
    AND m.target_id=t.id AND m.device_id=t.device AND m.revision=(
        SELECT last.revision FROM configuration_member last WHERE last.channel_id=?1 AND last.kind=t.kind
           AND last.target_id=t.id AND last.source_id IS NOT NULL ORDER BY last.revision DESC LIMIT 1)
CROSS JOIN commissioning_candidate c ON c.source_id=m.source_id AND c.ordinal=m.ordinal";

// Existing members and new control targets use the selected and dependency indexes.
const MEMBER_INDEX_BYTES: usize = 96;

/// Only index the presence of source addresses. Labels and live values do not establish identity.
pub(super) struct Catalogue {
    pub(super) baseline: Option<Baseline>,
    prior: HashMap<(EntryKind, i32), Previous>,
    seen: HashSet<(EntryKind, String)>,
    selected: HashSet<(EntryKind, i32)>,
    pub(super) changed_controls: HashSet<(EntryKind, i32)>,
    changed_inputs: HashSet<i32>,
    restored_devices: HashSet<i32>,
    protocol: Protocol,
    device: Option<i32>,
    original_channel: Option<ChannelModel>,
    drafts: BTreeMap<ComparisonClass, Vec<Fragment>>,
    counts: BTreeMap<ComparisonClass, u32>,
    credit: ByteLease,
    limit: usize,
    deadline: Option<Instant>,
}

/// One version's own native address. Never infer the base or installed
/// coordinate from the incoming source, even when the business ID is unchanged.
#[derive(Serialize, PartialEq)]
pub(super) struct Addressed<'a, T> {
    pub(super) native_id: String,
    #[serde(flatten)]
    record: &'a T,
}

impl<'a> Addressed<'a, PointModel> {
    pub(super) fn point(
        protocol: Protocol,
        owner: &DeviceModel,
        point: &'a PointModel,
    ) -> NGResult<Self> {
        if owner.id != point.device_id {
            return Err(EngineeringError::Integrity("comparison point owner").into());
        }
        let parent = if protocol == Protocol::Iec104 {
            projection::station(owner.driver_config.as_ref())?
        } else {
            String::new()
        };
        Ok(Self {
            native_id: coordinate(protocol, &parent, &point.driver_config)?,
            record: point,
        })
    }
}

impl<'a> From<&'a ActionModel> for Addressed<'a, ActionModel> {
    fn from(record: &'a ActionModel) -> Self {
        let native_id = match &record.target.0 {
            ActionTarget::OpcuaMethod(method) => {
                let sig = &method.signature;
                opcua_method_identity(&sig.server_uri, &sig.object_id, &sig.method_id)
            }
            ActionTarget::Parameters => format!("command:{}", record.id),
        };
        Self { native_id, record }
    }
}

fn definition(entry: &Entry) -> NGResult<Box<RawValue>> {
    Ok(to_raw_value(&json!({
        "native_id":entry.native_id,"name":entry.label,"key":entry.key,"unit":entry.unit,
        "data_type":entry.data_type,"access_mode":match (entry.readable,entry.writable){
            (true,true)=>Some(2),(true,false)=>Some(0),(false,true)=>Some(1),_=>None,
        },
        "driver_config":entry.configuration,"unavailable":entry.unavailable,
    }))?)
}

pub(super) fn public(value: &impl Serialize) -> NGResult<Box<RawValue>> {
    let value = serde_json::to_value(value)?;
    let Some(object) = value.as_object() else {
        return Err(EngineeringError::Integrity("invalid model projection").into());
    };
    if object
        .get("driver_config")
        .is_some_and(|config| check_public_config(config).is_err())
    {
        return Ok(to_raw_value(&json!({"redacted":true}))?);
    }
    Ok(to_raw_value(&value)?)
}

fn scope(
    kind: ReviewTarget,
    id: i32,
    key: String,
    reason: ReviewReason,
    proposed: Box<RawValue>,
) -> Item {
    Item {
        overlaps: Vec::new(),
        kind,
        reason,
        device_id: None,
        existing_id: None,
        proposed_id: Some(id),
        key,
        previous: None,
        source: None,
        adopted: None,
        base: None,
        current: None,
        offered: None,
        proposed: Some(proposed),
        choice: None,
    }
}

impl Catalogue {
    pub(super) async fn open(
        tx: &DatabaseTransaction,
        draft: &Draft,
        topology: &ChannelTopology,
        budget: ByteBudget,
        limit: usize,
        deadline: Option<Instant>,
    ) -> NGResult<Self> {
        let mut catalogue = Self {
            baseline: None,
            changed_controls: HashSet::new(),
            changed_inputs: HashSet::new(),
            restored_devices: HashSet::new(),
            prior: HashMap::new(),
            seen: HashSet::new(),
            selected: HashSet::new(),
            protocol: draft.protocol,
            device: draft.device_id,
            original_channel: None,
            drafts: BTreeMap::new(),
            counts: BTreeMap::new(),
            credit: ByteLease::new(budget),
            limit,
            deadline,
        };
        catalogue.retain(65536)?;
        let Some(id) = draft.channel_id else {
            return Ok(catalogue);
        };
        catalogue.retain(
            wire::encoded_len(limit, &topology.channel)
                .map_err(|_| EngineeringError::Capacity("reviewed channel"))?
                .saturating_mul(16),
        )?;
        catalogue.original_channel = Some(topology.channel.clone());
        let mut rows = tx
            .stream_raw(statement(ACCEPTED, [id.into()]))
            .await
            .map_err(StorageError::database)?;
        while let Some(item) = rows.try_next().await.map_err(StorageError::database)? {
            let row = Record(item);
            let descriptor = row.field::<String>("descriptor")?;
            catalogue.retain(descriptor.capacity() + 4 * size_of::<Previous>() + 128)?;
            let previous = Previous {
                device: row.field("device_id")?,
                location: SourceRow {
                    source_id: row.id("source_id")?,
                    ordinal: row.field("ordinal")?,
                },
                descriptor,
            };
            if catalogue
                .prior
                .insert((row.tag("kind")?, row.field("target_id")?), previous)
                .is_some()
            {
                return Err(EngineeringError::Integrity("ambiguous accepted declaration").into());
            }
        }
        drop(rows);
        let mut entries=tx.stream_raw(statement(
         "SELECT c.native_id,c.purpose FROM commissioning_source s CROSS JOIN commissioning_candidate c
          ON c.source_id=s.source_id WHERE s.draft_id=? AND s.sealed=1 AND c.purpose IN ('point','action')",
          [draft.version.draft_id.to_string().into()])).await.map_err(StorageError::database)?;
        while let Some(raw) = entries.try_next().await.map_err(StorageError::database)? {
            let row = Record(raw);
            let native = row.field::<String>("native_id")?;
            let role = row.tag::<EntryKind>("purpose")?;
            catalogue.retain(native.capacity() + 128)?;
            catalogue.seen.insert((role, native));
        }
        Ok(catalogue)
    }

    fn retain(&mut self, bytes: usize) -> NGResult<()> {
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(EngineeringError::Deadline.into());
        }
        if !self.credit.grow(bytes) {
            return Err(EngineeringError::Capacity("comparison working bytes").into());
        }
        Ok(())
    }

    /// Fragments are ordered and bounded by both rows and bytes. Encoding never retains an
    /// additional vector of materialized entries across the whole review.
    fn push(&mut self, class: ComparisonClass, item: Item) -> NGResult<()> {
        let count = wire::encoded_len(MAX_PAGE - 2, &item).map_err(|_| {
            EngineeringError::Capacity("a single comparison exceeds the review page bound")
        })?;
        let offset = self.counts.get(&class).copied().unwrap_or_default();
        let needed = count + 2;
        let allocate = self
            .drafts
            .get(&class)
            .and_then(|pages| pages.last())
            .is_none_or(|page| page.count == PER_PAGE || page.body.len() + needed > MAX_PAGE);
        let size = if allocate {
            needed + size_of::<Fragment>() * 4
        } else {
            needed
        };
        self.retain(size)?;
        let list = self.drafts.entry(class).or_default();
        if allocate {
            list.push(Fragment {
                class,
                start: offset,
                count: 0,
                digest: [0; 32],
                body: String::new(),
            });
        }
        let page = list.last_mut().ok_or(EngineeringError::Integrity(
            "missing active comparison page",
        ))?;
        let row = serde_json::to_string(&item)?;
        page.body
            .try_reserve_exact(needed)
            .map_err(|_| EngineeringError::Capacity("comparison row buffer"))?;
        if page.count == 0 {
            page.body.push('[');
        } else {
            page.body.pop();
            page.body.push(',');
        }
        page.body.push_str(&row);
        page.body.push(']');
        page.count += 1;
        *self.counts.entry(class).or_insert(0) += 1;
        Ok(())
    }

    fn previous(
        &self,
        kind: EntryKind,
        device: i32,
        id: i32,
    ) -> NGResult<(Option<SourceRow>, Option<Box<RawValue>>)> {
        let Some(value) = self.prior.get(&(kind, id)).filter(|p| p.device == device) else {
            return Ok((None, None));
        };
        let peak = value_bound_from_slice(value.descriptor.as_bytes(), 0)
            .map_err(|_| EngineeringError::Integrity("prior input"))?
            .peak;
        let _credit = self
            .credit
            .budget()
            .reserve(peak.saturating_add(value.descriptor.len() * 6))
            .ok_or(EngineeringError::Capacity("prior declaration"))?;
        let entry: Entry = serde_json::from_str(&value.descriptor)?;
        validate_entry(&entry)?;
        if entry.purpose != kind {
            return Err(EngineeringError::Integrity("prior source role").into());
        }
        Ok((Some(value.location), Some(definition(&entry)?)))
    }

    fn base_row(
        &mut self,
        kind: EntryKind,
        device: i32,
        id: Option<i32>,
        key: &str,
        reason: ReviewReason,
    ) -> NGResult<Item> {
        let (previous, adopted) = if let Some(id) = id {
            self.retain(MEMBER_INDEX_BYTES)?;
            self.selected.insert((kind, id));
            self.previous(kind, device, id)?
        } else {
            (None, None)
        };
        let base = match (&self.baseline, id, kind) {
            (Some(earlier), Some(id), EntryKind::Point) => earlier
                .points
                .get(&id)
                .filter(|p| p.device_id == device)
                .map(|point| {
                    let owner = earlier
                        .devices
                        .get(&device)
                        .ok_or(EngineeringError::Integrity("comparison base device"))?;
                    public(&Addressed::point(self.protocol, owner, point)?)
                })
                .transpose()?,
            (Some(earlier), Some(id), EntryKind::Action) => earlier
                .actions
                .get(&id)
                .filter(|a| a.device_id == device)
                .map(|action| public(&Addressed::from(action)))
                .transpose()?,
            _ => None,
        };
        Ok(Item {
            overlaps: Vec::new(),
            kind: ReviewTarget::Member(kind),
            device_id: (device > 0).then_some(device),
            existing_id: id,
            proposed_id: id,
            key: key.to_owned(),
            reason,
            previous,
            adopted,
            base,
            current: None,
            offered: None,
            proposed: None,
            source: None,
            choice: None,
        })
    }

    fn selected(item: &mut Item, row: &Selected) -> NGResult<()> {
        item.source = Some(row.location);
        item.offered = Some(definition(&row.entry)?);
        item.choice = Some(to_raw_value(&row.choice)?);
        Ok(())
    }

    pub(super) fn conflict(
        &mut self,
        row: &Selected,
        owner: &DeviceModel,
        prior: &PointModel,
        proposal: &PointModel,
        overlaps: Vec<SiteField>,
    ) -> NGResult<()> {
        let mut item = self.base_row(
            EntryKind::Point,
            prior.device_id,
            Some(prior.id),
            &prior.key,
            ReviewReason::ConcurrentFieldConflict,
        )?;
        Self::selected(&mut item, row)?;
        item.current = Some(public(&Addressed::point(self.protocol, owner, prior)?)?);
        item.proposed = Some(public(&Addressed::point(self.protocol, owner, proposal)?)?);
        item.overlaps = overlaps;
        self.push(ComparisonClass::Conflict, item)
    }

    pub(super) fn connection_replaced(&self, topology: &ChannelTopology) -> bool {
        self.original_channel.as_ref().is_some_and(|before| {
            before.driver_id != topology.channel.driver_id
                || before.name != topology.channel.name
                || before.driver_config != topology.channel.driver_config
        })
    }

    pub(super) fn changed_feedback_source(&self, id: i32) -> bool {
        self.changed_inputs.contains(&id)
    }

    pub(super) fn dependency(
        &mut self,
        device: i32,
        role: EntryKind,
        target: i32,
        reason: ReviewReason,
        details: Value,
    ) -> NGResult<()> {
        let mut row = scope(
            ReviewTarget::Member(role),
            target,
            format!("#{target}"),
            reason,
            to_raw_value(&details)?,
        );
        row.device_id = Some(device);
        if reason != ReviewReason::GrantAdded {
            row.existing_id = Some(target);
            row.current = row.proposed.take();
            row.proposed_id = None;
        }
        self.push(ComparisonClass::Scope, row)
    }

    pub(super) fn point(
        &mut self,
        row: &Selected,
        owner: &DeviceModel,
        prior: Option<&PointModel>,
        next: Option<&PointModel>,
        reason: ReviewReason,
    ) -> NGResult<()> {
        let target = next
            .or(prior)
            .ok_or(EngineeringError::Integrity("missing reviewed point"))?;
        if prior.map(PointModel::binding) != next.map(PointModel::binding) {
            if let Some(previous) = prior {
                self.changed_inputs.insert(previous.id);
            }
            // Control review follows the binding, including new writers without grants.
            if prior
                .into_iter()
                .chain(next)
                .any(|point| point.access_mode != AccessMode::Read)
            {
                if prior.is_none() {
                    self.retain(MEMBER_INDEX_BYTES)?;
                }
                self.changed_controls.insert((EntryKind::Point, target.id));
            }
        }
        let mut item = self.base_row(
            EntryKind::Point,
            target.device_id,
            prior.map(|p| p.id),
            &target.key,
            reason,
        )?;
        Self::selected(&mut item, row)?;
        let actual = |member: &PointModel| public(&Addressed::point(self.protocol, owner, member)?);
        item.current = prior.map(actual).transpose()?;
        item.proposed = next.map(actual).transpose()?;
        item.proposed_id = next.map(|p| p.id);
        if let Some(point) = next {
            self.selected.insert((EntryKind::Point, point.id));
        }
        let class = match (prior, next) {
            (_, None) => ComparisonClass::Removed,
            (None, Some(_)) => ComparisonClass::Added,
            (Some(a), Some(b))
                if a == b
                    && row.choice.applications.is_empty()
                    && row.choice.feedback.is_empty() =>
            {
                ComparisonClass::Retained
            }
            _ => ComparisonClass::Changed,
        };
        self.push(class, item)
    }

    pub(super) fn action(
        &mut self,
        row: &Selected,
        target: &ActionModel,
        class: ComparisonClass,
    ) -> NGResult<()> {
        let existing = class == ComparisonClass::Retained;
        let mut item = self.base_row(
            EntryKind::Action,
            target.device_id,
            existing.then_some(target.id),
            &target.command,
            if existing {
                ReviewReason::Retained
            } else {
                ReviewReason::AddNativeMethod
            },
        )?;
        Self::selected(&mut item, row)?;
        let actual = public(&Addressed::from(target))?;
        if existing {
            item.current = Some(actual.clone());
        } else {
            self.retain(MEMBER_INDEX_BYTES)?;
            self.changed_controls.insert((EntryKind::Action, target.id));
        }
        item.proposed_id = Some(target.id);
        item.proposed = Some(actual);
        self.selected.insert((EntryKind::Action, target.id));
        self.push(class, item)
    }

    pub(super) fn blocked(
        &mut self,
        row: &Selected,
        device: i32,
        id: Option<i32>,
        current: Option<Box<RawValue>>,
        reason: ReviewReason,
    ) -> NGResult<()> {
        let key = row
            .choice
            .key
            .as_deref()
            .or(row.entry.key.as_deref())
            .unwrap_or(&row.entry.label);
        let mut item = self.base_row(row.entry.purpose, device, id, key, reason)?;
        Self::selected(&mut item, row)?;
        item.current = current;
        item.proposed_id = None;
        self.push(ComparisonClass::Conflict, item)
    }

    pub(super) fn restored_device(
        &mut self,
        current: Option<&DeviceModel>,
        next: Option<&DeviceModel>,
    ) -> NGResult<()> {
        let record = next
            .or(current)
            .ok_or(EngineeringError::Integrity("empty restoration device"))?;
        let mut item = scope(
            ReviewTarget::Member(EntryKind::Device),
            record.id,
            record.device_name.clone(),
            match (current, next) {
                (Some(_), None) => ReviewReason::RetireDevice,
                (None, Some(_)) => ReviewReason::RestoreDevice,
                (Some(a), Some(b)) if a != b => ReviewReason::DeviceChanged,
                _ => ReviewReason::SameDevice,
            },
            public(record)?,
        );
        item.device_id = Some(record.id);
        item.existing_id = current.map(|d| d.id);
        item.current = current.map(public).transpose()?;
        item.proposed_id = next.map(|d| d.id);
        if next.is_none() {
            item.proposed = None;
        }
        self.restored_devices.insert(record.id);
        self.push(ComparisonClass::Scope, item)
    }

    pub(super) fn restored_member<T: Serialize + PartialEq>(
        &mut self,
        role: EntryKind,
        device: i32,
        id: i32,
        key: &str,
        current: Option<&Addressed<'_, T>>,
        next: Option<&Addressed<'_, T>>,
    ) -> NGResult<()> {
        let (class, reason) = match (current, next) {
            (None, Some(_)) => (ComparisonClass::Added, ReviewReason::RestoreMember),
            (Some(_), None) => (ComparisonClass::Removed, ReviewReason::RetireMember),
            (Some(a), Some(b)) if a == b => (ComparisonClass::Retained, ReviewReason::Retained),
            (Some(_), Some(_)) => (ComparisonClass::Changed, ReviewReason::RestoreMember),
            _ => return Err(EngineeringError::Integrity("empty restored member").into()),
        };
        let mut item = self.base_row(role, device, current.map(|_| id), key, reason)?;
        item.current = current.map(public).transpose()?;
        item.proposed = next.map(public).transpose()?;
        item.proposed_id = next.map(|_| id);
        self.selected.insert((role, id));
        self.push(class, item)
    }

    /// A scope row can hold three channel versions. Large report/GOOSE lists
    /// remain in the reviewed worksheet and immutable version. Bind their
    /// ordering and content here without cloning a complete native JSON tree.
    fn channel_view(&self, channel: &ChannelModel) -> NGResult<Box<RawValue>> {
        let raw = &channel.driver_config;
        let sources = match published_sources(self.protocol, raw) {
            Err(_) => return Ok(to_raw_value(&json!({"redacted":true}))?),
            Ok(None) => return Ok(to_raw_value(channel)?),
            Ok(Some(sources)) => sources,
        };
        let (digest, bytes) = bounded_json(&sources.entries(), self.limit)?;
        if bytes <= MAX_PAGE / 4 {
            return Ok(to_raw_value(channel)?);
        }
        let fields = raw
            .as_object()
            .ok_or(EngineeringError::Integrity("invalid engineering channel"))?;
        let configuration = fields
            .iter()
            .filter(|(key, _)| key.as_str() != sources.field())
            .collect::<BTreeMap<_, _>>();
        let count = match sources {
            Sources::Reports(_) => "report_source_count",
            Sources::Goose(_) => "goose_source_count",
        };
        Ok(to_raw_value(&json!({
            "id":channel.id,"name":channel.name,"driver_id":channel.driver_id,
            "collection_type":channel.collection_type,"period":channel.period,
            "report_type":channel.report_type,"connection_policy":channel.connection_policy,
            "status":channel.status,"driver_config":configuration,
            (count):sources.entries().len(),"bindings_bytes":bytes,"bindings_sha256":hex::encode(digest),
        }))?)
    }

    pub(super) fn finish(
        mut self,
        topology: &ChannelTopology,
        added: &[DeviceModel],
        impact: &mut Impact,
    ) -> NGResult<Document> {
        let channel = &topology.channel;
        let mut item = scope(
            ReviewTarget::Channel,
            channel.id,
            channel.name.clone(),
            if self.original_channel.is_none() {
                ReviewReason::NewChannel
            } else if impact.channel_changed {
                ReviewReason::ChannelChanged
            } else {
                ReviewReason::SameChannel
            },
            self.channel_view(channel)?,
        );
        item.base = self
            .baseline
            .as_ref()
            .map(|v| self.channel_view(&v.channel))
            .transpose()?;
        item.current = self
            .original_channel
            .as_ref()
            .map(|channel| self.channel_view(channel))
            .transpose()?;
        item.existing_id = self.original_channel.as_ref().map(|v| v.id);
        self.push(ComparisonClass::Scope, item)?;
        let created: HashSet<_> = added.iter().map(|d| d.id).collect();
        for (row, points, actions) in &topology.devices {
            if self.restored_devices.contains(&row.id) {
                continue;
            }
            let mut item = scope(
                ReviewTarget::Member(EntryKind::Device),
                row.id,
                row.device_name.clone(),
                if created.contains(&row.id) {
                    ReviewReason::NewDevice
                } else {
                    ReviewReason::SameDevice
                },
                public(row)?,
            );
            item.device_id = Some(row.id);
            item.base = self
                .baseline
                .as_ref()
                .and_then(|v| v.devices.get(&row.id))
                .map(public)
                .transpose()?;
            if !created.contains(&row.id) {
                item.current = Some(public(row)?);
                item.existing_id = Some(row.id);
            }
            self.push(ComparisonClass::Scope, item)?;
            let outside = self.device.is_some_and(|id| id != row.id);
            let parent = match self.protocol {
                Protocol::Iec104 => projection::station(row.driver_config.as_ref())?,
                Protocol::Iec61850 => projection::domain(row.driver_config.as_ref())?.to_owned(),
                Protocol::OpcUa => String::new(),
            };
            for point in points {
                if self.selected.contains(&(EntryKind::Point, point.id)) {
                    continue;
                }
                let native = coordinate(self.protocol, &parent, &point.driver_config)?;
                let key = (EntryKind::Point, native);
                let outside = outside || self.seen.contains(&key);
                let mut item = self.base_row(
                    EntryKind::Point,
                    row.id,
                    Some(point.id),
                    &point.key,
                    if outside {
                        ReviewReason::OutsideSelection
                    } else {
                        ReviewReason::NotSeen
                    },
                )?;
                item.current = Some(public(&Addressed {
                    record: point,
                    native_id: key.1,
                })?);
                self.push(
                    if outside {
                        ComparisonClass::Outside
                    } else {
                        ComparisonClass::Unseen
                    },
                    item,
                )?;
            }
            for action in actions {
                if self.selected.contains(&(EntryKind::Action, action.id)) {
                    continue;
                }
                let mut item = self.base_row(
                    EntryKind::Action,
                    row.id,
                    Some(action.id),
                    &action.command,
                    ReviewReason::OutsideSelection,
                )?;
                item.current = Some(public(&Addressed::from(action))?);
                self.push(ComparisonClass::Outside, item)?;
            }
        }
        let mut proof = Transcript::new(self.limit);
        let mut pages = Vec::new();
        let count = self.drafts.values().map(Vec::len).sum::<usize>();
        pages
            .try_reserve_exact(count)
            .map_err(|_| EngineeringError::Capacity("comparison pages"))?;
        for (class, group) in self.drafts {
            for mut page in group {
                page.digest = Sha256::digest(page.body.as_bytes()).into();
                proof.row(0, &(class, page.start, page.count, page.digest))?;
                pages.push(page);
            }
        }
        impact.comparison_digest = proof.finish().0;
        impact.breakdown = self.counts;
        let mut document = Document {
            pages,
            credit: self.credit,
        };
        let bytes = document.bytes();
        if bytes > self.limit || !document.credit.shrink_to(bytes) {
            return Err(
                EngineeringError::Capacity("review pages exceed the publication budget").into(),
            );
        }
        Ok(document)
    }
}
