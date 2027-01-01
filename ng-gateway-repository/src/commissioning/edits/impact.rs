//! Compare the canonical pre- and post-edit topology by installation-local identity.
//! Keep only bounded fingerprints between projection and comparison.

use super::{bounded_json, conflict, Dependencies, Effects, Impact, RuntimeBinding};
use crate::{
    commissioning::storage::{Activity, HistoryCharge},
    configuration_change::ChannelTopology,
    persistence::{
        action::Model as ActionModel,
        channel::Model as ChannelModel,
        device::Model as DeviceModel,
        integer_enum::{AccessMode, Status},
        point::Model as PointModel,
    },
};
use ng_gateway_domain::{
    domain::configuration::{
        edit::{Activation, Changes, Channel, Operation},
        ConfigurationChange,
    },
    error::{engineering::EngineeringError, storage::StorageError, NGResult},
};
use ng_gateway_models::{
    commissioning::{EntryKind, Protocol},
    identity::ConfigurationRevision,
};
use ng_gateway_runtime::admission::ByteLease;
use sea_orm::{raw_sql, ConnectionTrait, DatabaseTransaction};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

const MAX_ROW: usize = 16 * 1024 * 1024;

#[derive(PartialEq, Eq)]
struct Member {
    complete: [u8; 32],
    binding: [u8; 32],
    control: bool,
}

impl Member {
    fn new<T: Serialize, U: Serialize>(row: &T, binding: U, control: bool) -> NGResult<Self> {
        Ok(Self {
            complete: bounded_json(row, MAX_ROW)?.0,
            binding: bounded_json(&binding, MAX_ROW)?.0,
            control,
        })
    }

    fn point(p: &PointModel) -> NGResult<Self> {
        Self::new(p, p.binding(), p.access_mode != AccessMode::Read)
    }
    fn action(a: &ActionModel) -> NGResult<Self> {
        Self::new(a, (a.device_id, &a.command, &a.inputs, &a.target), true)
    }
    fn device(d: &DeviceModel) -> NGResult<Self> {
        Self::new(d, (d.channel_id, &d.device_name, &d.driver_config), false)
    }
}

#[derive(Default)]
struct Set {
    remaining: HashMap<i32, Member>,
    changed: HashSet<i32>,
    rebound: HashSet<i32>,
    controls: HashSet<i32>,
    counts: Changes,
}

impl Set {
    fn capture(&mut self, id: i32, item: Member) -> NGResult<()> {
        if self.remaining.insert(id, item).is_some() {
            return Err(EngineeringError::Integrity("duplicate installed identity").into());
        }
        Ok(())
    }
    fn compare(&mut self, id: i32, item: Member) {
        match self.remaining.remove(&id) {
            Some(previous) if previous.complete == item.complete => self.counts.retained += 1,
            previous => {
                self.changed.insert(id);
                let rebound = previous
                    .as_ref()
                    .is_none_or(|old| old.binding != item.binding);
                if rebound && (item.control || previous.as_ref().is_some_and(|old| old.control)) {
                    self.controls.insert(id);
                }
                if previous.is_some() {
                    self.counts.changed += 1;
                    if rebound {
                        self.rebound.insert(id);
                    }
                } else {
                    self.counts.added += 1;
                }
            }
        }
    }
    fn finish(&mut self) -> NGResult<()> {
        self.counts.removed = u32::try_from(self.remaining.len())?;
        for (&id, item) in &self.remaining {
            self.changed.insert(id);
            self.rebound.insert(id);
            if item.control {
                self.controls.insert(id);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Prior {
    name: String,
    driver: i32,
    connection: Option<[u8; 32]>,
    configuration: Option<[u8; 32]>,
    enabled: bool,
    expected: Option<ConfigurationRevision>,
    applied: Option<ConfigurationRevision>,
    devices: Set,
    points: Set,
    actions: Set,
}

fn connection(row: &ChannelModel) -> NGResult<[u8; 32]> {
    Ok(bounded_json(&(row.driver_id, &row.name, &row.driver_config), MAX_ROW)?.0)
}

impl Prior {
    pub(super) fn capture(
        topology: &ChannelTopology,
        head: ConfigurationRevision,
        applied: Option<ConfigurationRevision>,
        credit: &mut ByteLease,
    ) -> NGResult<Self> {
        let mut prior = Self {
            name: topology.channel.name.clone(),
            driver: topology.channel.driver_id,
            connection: Some(connection(&topology.channel)?),
            configuration: Some(bounded_json(&topology.channel, MAX_ROW)?.0),
            enabled: topology.channel.status == Status::Enabled,
            expected: Some(head),
            applied,
            ..Default::default()
        };
        for (d, points, actions) in &topology.devices {
            if !credit.grow((1 + points.len() + actions.len()).saturating_mul(384)) {
                return Err(EngineeringError::Capacity("management difference index").into());
            }
            prior.devices.capture(d.id, Member::device(d)?)?;
            for row in points {
                prior.points.capture(row.id, Member::point(row)?)?;
            }
            for row in actions {
                prior.actions.capture(row.id, Member::action(row)?)?;
            }
        }
        Ok(prior)
    }

    fn compare(&mut self, after: &ChannelTopology) -> NGResult<()> {
        for (d, points, actions) in &after.devices {
            self.devices.compare(d.id, Member::device(d)?);
            for row in points {
                self.points.compare(row.id, Member::point(row)?);
            }
            for row in actions {
                self.actions.compare(row.id, Member::action(row)?);
            }
        }
        Ok(())
    }

    fn role(&self, kind: EntryKind) -> NGResult<&Set> {
        match kind {
            EntryKind::Point => Ok(&self.points),
            EntryKind::Action => Ok(&self.actions),
            _ => Err(EngineeringError::Integrity("invalid control role").into()),
        }
    }
}

/// Formal verification enrollment is independent of an engineering file. Each
/// list belongs to exactly one committed channel and is sealed in the review.
#[derive(Default, Serialize)]
pub(crate) struct Enrollment {
    points: Vec<i32>,
    // Derived from the fingerprinted topology and not part of membership identity.
    #[serde(skip)]
    key_bytes: usize,
    applications: Vec<(i32, i64)>,
}

impl Enrollment {
    fn prepare(
        prior: &Prior,
        installed: &ChannelTopology,
        scope: &Effects,
        full: bool,
        credit: &mut ByteLease,
    ) -> NGResult<Self> {
        let selected = |device: &DeviceModel, row: &PointModel| {
            row.access_mode != AccessMode::Write
                && device.status == Status::Enabled
                && (full
                    || prior.devices.changed.contains(&device.id)
                    || prior.points.changed.contains(&row.id))
        };
        let count = installed
            .devices
            .iter()
            .map(|(device, points, _)| points.iter().filter(|p| selected(device, p)).count())
            .sum::<usize>();
        if count == 0 {
            return Ok(Self::default());
        }
        let bytes = count
            .checked_mul(size_of::<i32>())
            .and_then(|n| n.checked_add(scope.recipients.len() * size_of::<(i32, i64)>() * 2))
            .and_then(|n| n.checked_add(count.min(installed.devices.len()) * 64))
            .ok_or(EngineeringError::Capacity("enrollment bytes"))?;
        if !credit.grow(bytes) {
            return Err(EngineeringError::Capacity("enrollment bytes").into());
        }
        let mut points = Vec::new();
        points
            .try_reserve_exact(count)
            .map_err(|_| EngineeringError::Capacity("enrollment points"))?;
        let mut selected_devices = BTreeSet::new();
        let mut key_bytes = 0usize;
        for (device, members, _) in &installed.devices {
            let start = points.len();
            for point in members.iter().filter(|point| selected(device, point)) {
                key_bytes = key_bytes
                    .checked_add(point.key.len())
                    .ok_or(EngineeringError::Capacity("verification membership keys"))?;
                points.push(point.id);
            }
            if points.len() != start {
                selected_devices.insert(device.id);
            }
        }
        points.sort_unstable();
        if points.windows(2).any(|w| w[0] == w[1]) {
            return Err(EngineeringError::Integrity("duplicate enrollment point").into());
        }
        let applications = scope
            .recipients
            .values()
            .filter(|a| {
                a.all_devices
                    || scope
                        .membership
                        .range((a.id, i32::MIN)..=(a.id, i32::MAX))
                        .any(|(_, id)| selected_devices.contains(id))
            })
            .map(|a| (a.id, a.revision))
            .collect();
        Ok(Self {
            points,
            key_bytes,
            applications,
        })
    }

    /// SQL cost includes the frozen member row per selected target and the
    /// bound list passed through json_each, separately from retained topology.
    pub(crate) fn work(&self) -> usize {
        self.points.len() + self.applications.len()
    }

    pub(crate) fn retained(&self) -> usize {
        self.points.capacity() * size_of::<i32>()
            + self.applications.capacity() * size_of::<(i32, i64)>()
    }

    pub(super) fn charge(&self, history: &mut HistoryCharge) -> NGResult<()> {
        history.members(self.points.len(), self.key_bytes, Activity::Editing)
    }

    pub(super) fn applications(&self) -> NGResult<String> {
        Ok(serde_json::to_string(&self.applications)?)
    }

    pub(super) async fn install(
        &self,
        tx: &DatabaseTransaction,
        change: &str,
        channel: i32,
        revision: i64,
    ) -> NGResult<()> {
        for chunk in self.points.chunks(256) {
            let ids = serde_json::to_string(chunk)?;
            let statement = raw_sql!(
                Sqlite,
                r#"
                INSERT INTO configuration_member(
                    change_id,channel_id,revision,device_id,kind,target_id,
                    source_id,ordinal,business_key,rebind,collect
                )
                SELECT {change},{channel},{revision},p.device_id,'point',p.id,
                       NULL,NULL,p.key,0,1
                  FROM json_each({ids}) AS s
                 CROSS JOIN point AS p ON p.id=s.value
                 CROSS JOIN device AS d ON d.id=p.device_id
                 WHERE p.access_mode IN (0,2) AND d.status=0 AND d.channel_id={channel}
            "#
            );
            let result = tx
                .execute_raw(statement)
                .await
                .map_err(StorageError::database)?;
            if result.rows_affected() != u64::try_from(chunk.len())? {
                return Err(conflict("verification members changed during installation"));
            }
        }
        Ok(())
    }
}

pub(crate) struct Analysis {
    pub impact: Impact,
    pub enrollment: BTreeMap<i32, Enrollment>,
}

pub(super) struct Scope {
    pub prior: BTreeMap<i32, Prior>,
    pub live: BTreeMap<i32, RuntimeBinding>,
}

impl Scope {
    pub(super) fn driver(&self, id: i32) -> NGResult<i32> {
        self.prior
            .get(&id)
            .map(|p| p.driver)
            .ok_or_else(|| conflict("channel disappeared before retirement"))
    }

    pub(super) fn analyze(
        mut self,
        change: &ConfigurationChange,
        after: &[ChannelTopology],
        links: &Dependencies,
        tracked: &BTreeMap<i32, Protocol>,
        credit: &mut ByteLease,
    ) -> NGResult<Analysis> {
        let mut enrollment = BTreeMap::new();
        let mut channels = Vec::new();
        let mut reconnect_channels = Vec::new();
        let mut apps = BTreeSet::new();
        let mut controls = HashSet::new();
        let mut retired_grants = 0;
        let mut stale_feedback = 0;
        let mut destination = BTreeMap::new();
        let mut effective = false;
        for target in after {
            destination.insert(target.channel.id, target);
        }
        for (id, runtime) in self.live {
            let mut old = self.prior.remove(&id).unwrap_or_default();
            let target = destination.remove(&id);
            let expected = old.expected;
            let scope = links
                .effects
                .get(&expected.map(|_| id))
                .ok_or_else(|| conflict("missing edit dependency scope"))?;
            apps.extend(scope.recipients.keys().copied());
            let changed_route = if let Some(topology) = target {
                old.compare(topology)?;
                effective |= old.configuration != Some(bounded_json(&topology.channel, MAX_ROW)?.0);
                let current = connection(&topology.channel)?;
                old.connection.is_some_and(|prior| current != prior)
            } else {
                true
            };
            old.devices.finish()?;
            old.points.finish()?;
            old.actions.finish()?;
            effective |= target.is_none()
                || !old.devices.changed.is_empty()
                || !old.points.changed.is_empty()
                || !old.actions.changed.is_empty();
            if scope
                .membership
                .iter()
                .any(|(_, device)| old.devices.remaining.contains_key(device))
            {
                return Err(conflict(
                    "detach explicit device subscriptions before moving or removing their device",
                ));
            }
            for grant in &scope.controls {
                if changed_route
                    || old.devices.rebound.contains(&grant.device)
                    || old.role(grant.role)?.rebound.contains(&grant.target)
                {
                    retired_grants += 1;
                    controls.insert((grant.role, grant.target));
                }
            }
            for rule in &scope.feedback {
                let role = old.role(rule.role)?;
                if old.points.remaining.contains_key(&rule.observes)
                    && !role.remaining.contains_key(&rule.target)
                {
                    return Err(conflict("a removed point still supplies a feedback rule"));
                }
                if changed_route
                    || old.devices.rebound.contains(&rule.device)
                    || old.points.rebound.contains(&rule.observes)
                    || role.rebound.contains(&rule.target)
                {
                    stale_feedback += 1;
                    controls.insert((rule.role, rule.target));
                }
            }
            controls.extend(old.points.controls.iter().map(|&id| (EntryKind::Point, id)));
            controls.extend(
                old.actions
                    .controls
                    .iter()
                    .map(|&id| (EntryKind::Action, id)),
            );
            let active = old.enabled
                || runtime
                    .generation
                    .is_some_and(|installation| installation.has_session());
            let activation = match target {
                None => Activation::Removed,
                Some(new) if new.channel.status == Status::Disabled => Activation::Disabled,
                Some(_) if !active => Activation::Start,
                Some(_)
                    if runtime.extend_reads
                        && after.len() == 1
                        && old.expected == old.applied
                        && matches!(change, ConfigurationChange::CreatePoints(_))
                        && old.points.controls.is_empty() =>
                {
                    Activation::InSession
                }
                Some(_) => Activation::Reconnect,
            };
            if active && activation != Activation::InSession {
                reconnect_channels.push(id);
            }
            let members = if let Some(installed) = target.filter(|t| {
                tracked.contains_key(&t.channel.driver_id) && t.channel.status == Status::Enabled
            }) {
                Enrollment::prepare(&old, installed, scope, !active || changed_route, credit)?
            } else {
                Enrollment::default()
            };
            let verification_points = u32::try_from(members.points.len())?;
            enrollment.insert(id, members);
            let next = expected
                .map_or(0, i64::from)
                .checked_add(1)
                .ok_or(EngineeringError::Integrity("revision overflow"))?;
            channels.push(Channel {
                channel_id: id,
                name: target.map_or_else(|| old.name, |t| t.channel.name.clone()),
                expected,
                applied: old.applied,
                target: ConfigurationRevision::try_from(next)
                    .map_err(|_| EngineeringError::Integrity("invalid revision"))?,
                activation,
                verification_points,
                devices: old.devices.counts,
                points: old.points.counts,
                actions: old.actions.counts,
            });
        }
        if !self.prior.is_empty() || !destination.is_empty() || channels.is_empty() {
            return Err(conflict("incomplete management footprint"));
        }
        if !effective {
            return Err(EngineeringError::Unchanged.into());
        }
        Ok(Analysis {
            enrollment,
            impact: Impact {
                action: Operation::from(change),
                channels,
                controls: u32::try_from(controls.len())?,
                retired_grants,
                stale_feedback,
                applications: apps.into_iter().collect(),
                reconnect_channels,
            },
        })
    }
}
