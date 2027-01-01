//! Snapshot the exact subscribed recipients and effective control/feedback dependencies.
//! Never serialize credentials, transport configuration or application payloads into a review.

use super::{
    super::{conflict, statement, Record},
    catalog::Catalogue,
    projection::Delta,
};
use crate::{
    configuration_change::ChannelTopology,
    persistence::{self, access::Dependencies, app_sub::Ids},
    writer::fingerprint::Transcript,
};
use ng_gateway_domain::{
    domain::commissioning::{
        invalid,
        publication::{Impact, Recipient},
    },
    error::{engineering::EngineeringError, storage::StorageError, NGResult},
};
use ng_gateway_models::commissioning::{EntryKind, ReviewReason};
use ng_gateway_runtime::admission::ByteLease;
use sea_orm::DatabaseTransaction;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// Descriptor of an actual, installed control. Application subscriptions alone are never grants.
pub(in crate::commissioning) struct Control {
    pub(in crate::commissioning) device: i32,
    pub(in crate::commissioning) role: EntryKind,
    pub(in crate::commissioning) target: i32,
    pub(in crate::commissioning) app: i32,
    app_revision: i64,
}

/// A retained dependency is never automatically transferred to a new physical binding.
pub(in crate::commissioning) struct Feedback {
    pub(in crate::commissioning) device: i32,
    pub(in crate::commissioning) role: EntryKind,
    pub(in crate::commissioning) target: i32,
    pub(in crate::commissioning) observes: i32,
}

#[derive(Default)]
pub(in crate::commissioning) struct Effects {
    pub recipients: BTreeMap<i32, Recipient>,
    pub(in crate::commissioning) membership: BTreeSet<(i32, i32)>,
    pub(in crate::commissioning) controls: Vec<Control>,
    pub(in crate::commissioning) feedback: Vec<Feedback>,
}

fn retain(storage: &mut ByteLease, bytes: usize) -> NGResult<()> {
    if storage.grow(bytes) {
        Ok(())
    } else {
        Err(EngineeringError::Capacity("application dependency storage").into())
    }
}

impl Effects {
    /// One stable order for both the publication forecast and the sealed row.
    pub(super) fn applications(&self) -> NGResult<String> {
        let targets = self
            .recipients
            .values()
            .map(|app| (app.id, app.revision))
            .collect::<Vec<_>>();
        Ok(serde_json::to_string(&targets)?)
    }

    /// At confirmation the writer only regenerates the proof. It must not retain a second
    /// graph of constraints or wait for an application to respond.
    pub(in crate::commissioning) async fn read(
        tx: &DatabaseTransaction,
        channel_id: Option<i32>,
        evidence: &mut Transcript,
        mut storage: Option<&mut ByteLease>,
    ) -> NGResult<Self> {
        let mut effects = Self::default();
        let mut after = (0i32, 0i32);
        let mut maximum = 128i64;
        loop {
            let rows=persistence::read_page(tx,&mut maximum,|limit|statement(
                "SELECT a.id,a.name,a.desired_revision,a.applied_revision,a.status,p.plugin_type,p.checksum,
                s.id AS subscription,s.priority,s.all_devices,s.device_ids
                FROM app_sub s JOIN app a ON a.id=s.app_id JOIN plugin p ON p.id=a.plugin_id
                WHERE (a.id,s.id)>(?2,?3) AND (s.all_devices=1 OR EXISTS(
                    SELECT 1 FROM json_each(s.device_ids) x JOIN device d ON d.id=x.value WHERE d.channel_id=?1))
                ORDER BY a.id,s.id LIMIT ?4",[channel_id.into(),after.0.into(),after.1.into(),limit.into()]
            )).await.map_err(StorageError::database)?;
            let complete = rows.len() < maximum as usize;
            for item in rows {
                let row = Record(item);
                let id = row.field::<i32>("id")?;
                after = (id, row.field::<i32>("subscription")?);
                let all = row.field::<bool>("all_devices")?;
                let members = row.field::<Option<String>>("device_ids")?;
                let app = Recipient {
                    id,
                    name: row.field("name")?,
                    plugin: row.field("plugin_type")?,
                    revision: row.field("desired_revision")?,
                    applied: row.field("applied_revision")?,
                    enabled: row.field::<i16>("status")? == 0,
                    all_devices: all,
                };
                evidence.row(
                    4,
                    &(
                        &app,
                        row.field::<String>("checksum")?,
                        after.1,
                        row.field::<i16>("priority")?,
                        &members,
                    ),
                )?;
                if let Some(credit) = storage.as_deref_mut() {
                    retain(credit, 512 + app.name.len() * 2 + app.plugin.len() * 2)?;
                    if let Some(data) = members {
                        retain(credit, 64 + data.len().saturating_mul(24))?;
                        let ids: Ids = serde_json::from_str(&data)?;
                        effects
                            .membership
                            .extend(ids.0.into_iter().map(|device| (id, device)));
                    }
                }
                effects
                    .recipients
                    .entry(id)
                    .and_modify(|v| v.all_devices |= all)
                    .or_insert(app);
                if effects.recipients.len() > 1024 {
                    return Err(EngineeringError::Capacity("affected application count").into());
                }
            }
            if complete {
                break;
            }
        }
        let Some(channel) = channel_id else {
            return Ok(effects);
        };
        Dependencies::Exposure
            .visit(tx, channel, |item| {
                let row = Record(item);
                let grant = Control {
                    device: row.field("device_id")?,
                    role: row.tag("target_kind")?,
                    target: row.field("target_id")?,
                    app: row.field("application_id")?,
                    app_revision: row.field("app_revision")?,
                };
                evidence.row(
                    10,
                    &(
                        grant.device,
                        grant.role,
                        grant.target,
                        grant.app,
                        grant.app_revision,
                        row.field::<i64>("revision")?,
                        row.digest("binding_digest")?,
                    ),
                )?;
                if let Some(credit) = storage.as_deref_mut() {
                    retain(credit, 4 * size_of::<Control>())?;
                    effects.controls.push(grant);
                }
                Ok(())
            })
            .await?;
        Dependencies::Feedback
            .visit(tx, channel, |item| {
                let row = Record(item);
                let reference = Feedback {
                    device: row.field("device_id")?,
                    role: row.tag("target_kind")?,
                    target: row.field("target_id")?,
                    observes: row.field("point_id")?,
                };
                let stale = row.field::<bool>("stale")?;
                evidence.row(
                    11,
                    &(
                        reference.device,
                        reference.role,
                        reference.target,
                        reference.observes,
                        row.field::<String>("condition")?,
                        stale,
                    ),
                )?;
                if let Some(credit) = storage.as_deref_mut() {
                    if !stale {
                        retain(credit, 4 * size_of::<Feedback>())?;
                        effects.feedback.push(reference);
                    }
                }
                Ok(())
            })
            .await?;
        Ok(effects)
    }

    /// The changes below mirror the SQL fences for retired grants and stale feedback.
    /// This produces concrete rows for the operator before any formal mutation.
    pub(super) fn review(
        &self,
        topology: &ChannelTopology,
        delta: &Delta,
        catalogue: &mut Catalogue,
        impact: &mut Impact,
    ) -> NGResult<()> {
        let restoring = impact.restored_from.is_some() && impact.changed();
        let connection = restoring || catalogue.connection_replaced(topology);
        if !delta.members.removed_devices.is_empty() {
            let retiring = delta
                .members
                .removed_devices
                .iter()
                .copied()
                .collect::<HashSet<_>>();
            if self
                .membership
                .iter()
                .any(|(_, device)| retiring.contains(device))
            {
                return Err(conflict(
                    "a retired device is still referenced by an application subscription",
                ));
            }
        }
        let removed = delta
            .members
            .removed
            .iter()
            .copied()
            .collect::<HashSet<_>>();
        let retired_actions = delta
            .members
            .removed_actions
            .iter()
            .copied()
            .collect::<HashSet<_>>();
        let declarations = delta
            .grants
            .iter()
            .map(|g| (g.kind, g.id))
            .collect::<HashSet<_>>();
        let mut targets = declarations.clone();
        for grant in &delta.grants {
            for &id in &grant.applications {
                let Some(app) = self
                    .recipients
                    .get(&id)
                    .filter(|app| app.all_devices || self.membership.contains(&(id, grant.device)))
                else {
                    return Err(invalid(
                        "choose an application subscribed to the exact controlled device",
                    ));
                };
                catalogue.dependency(grant.device,grant.kind,grant.id,ReviewReason::GrantAdded,json!({
                    "application_id":id,"application_name":app.name,"application_revision":app.revision.to_string(),
                }))?;
            }
        }
        for grant in &self.controls {
            if connection
                || declarations.contains(&(grant.role, grant.target))
                || grant.role == EntryKind::Point && catalogue.changed_feedback_source(grant.target)
                || grant.role == EntryKind::Action && retired_actions.contains(&grant.target)
            {
                targets.insert((grant.role, grant.target));
                impact.retired_grants += 1;
                catalogue.dependency(grant.device,grant.role,grant.target,ReviewReason::GrantRetired,json!({
                    "application_id":grant.app,"application_name":self.recipients.get(&grant.app).map(|a|&a.name),
                    "application_revision":grant.app_revision.to_string(),
                }))?;
            }
        }
        for binding in &self.feedback {
            let target = (binding.role, binding.target);
            if declarations.contains(&target)
                || binding.role == EntryKind::Point && removed.contains(&binding.target)
                || binding.role == EntryKind::Action && retired_actions.contains(&binding.target)
            {
                targets.insert(target);
                catalogue.dependency(
                    binding.device,
                    binding.role,
                    binding.target,
                    ReviewReason::FeedbackReplaced,
                    json!({"point_id":binding.observes}),
                )?;
            } else if removed.contains(&binding.observes) {
                return Err(conflict("the point still supplies control feedback; detach or replace the feedback before deletion"));
            } else if connection
                || catalogue.changed_feedback_source(binding.observes)
                || binding.role == EntryKind::Point
                    && catalogue.changed_feedback_source(binding.target)
            {
                targets.insert(target);
                impact.stale_feedback += 1;
                catalogue.dependency(
                    binding.device,
                    binding.role,
                    binding.target,
                    ReviewReason::FeedbackStale,
                    json!({"point_id":binding.observes}),
                )?;
            }
        }
        impact.control_targets = u32::try_from(targets.union(&catalogue.changed_controls).count())?;
        Ok(())
    }
}
