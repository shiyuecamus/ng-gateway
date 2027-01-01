//! Build a review and an opaque single-use change from exactly the same evidence.

mod baseline;
pub(super) mod catalog;
mod commit;
pub(super) mod effects;
pub(super) mod projection;
mod rows;
mod scope;

use self::{
    catalog::Catalogue,
    commit::{GrantPlan, Plan},
    projection::{Delta, Projection},
    rows::Rows,
    scope::Dependencies,
};
use super::{
    conflict, read,
    storage::{Activity, HistoryCharge},
    SqliteCommissioning,
};
use crate::{
    channel_configuration::identifiers::{Table, Watermarks},
    commissioning,
    configuration_change::{channel_input, history::Revision, ChannelTopology},
    persistence::channel::ActiveModel,
    writer::fingerprint::bounded_json,
};
use ng_gateway_domain::{
    domain::commissioning::{
        iec61850::Project,
        invalid,
        publication::{Preview, ReviewContext, ReviewDigest},
    },
    domain::control::feedback::Requirement,
    error::{engineering::EngineeringError, storage::StorageError, NGResult},
    ports::commissioning::Candidate,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::{Buffer, Shared},
};
use sea_orm::{ActiveValue::Set, TryIntoModel};
use std::{sync::Arc, time::Instant};
use uuid::Uuid;

/// Compute after releasing the short read snapshot. The writer independently checks
/// the same inputs, including the original row contents, before inserting any object.
pub(super) async fn prepare(
    store: &SqliteCommissioning,
    context: ReviewContext,
    budget: ByteBudget,
    project: Option<Project>,
) -> NGResult<Candidate> {
    let maximum = store.writer.application_work_limit();
    let byte_limit = store.writer.application_byte_limit();
    let check = || {
        if context
            .authority
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            Err(EngineeringError::Deadline.into())
        } else {
            Ok(())
        }
    };
    check()?;
    let tx = store.snapshot(context.authority).await?;
    let draft = read::one(
        &tx,
        context.authority.session.user_id,
        context.version.draft_id,
    )
    .await?;
    if draft.version != context.version || draft.change_id.is_some() {
        return Err(conflict(
            "the draft has changed or has already been published",
        ));
    }
    draft.target.validate(draft.channel_id, draft.device_id)?;
    if draft.engineering != project.as_ref().map(|p| p.stored.reference) {
        return Err(conflict(
            "review requires the complete recompiled IEC proposal",
        ));
    }
    let mut credit = ByteLease::new(budget.clone());
    let (_, target_bytes) = bounded_json(&draft.target, 262144)?;
    if !credit.grow(65536 + target_bytes * 32) {
        return Err(EngineeringError::Capacity("review target storage").into());
    }
    let watermarks = Watermarks::read(&tx).await?;
    let mut next = watermarks;
    let (topology, before, existing_work) = if let Some(id) = draft.channel_id {
        let mut current = ChannelTopology::stage_snapshot(&tx, id, &budget, maximum, check).await?;
        if !credit.merge(&mut current.storage) {
            return Err(EngineeringError::Capacity("installed topology overlap").into());
        }
        (current.topology, Some(current.fingerprint), current.work)
    } else {
        let new = draft
            .target
            .channel
            .as_ref()
            .ok_or_else(|| invalid("select or complete a channel first"))?;
        let mut channel = ActiveModel::try_from(new.clone()).map_err(StorageError::database)?;
        channel.id = Set(next.next(Table::Channel)?);
        let channel = channel.try_into_model().map_err(StorageError::database)?;
        (
            ChannelTopology {
                channel,
                devices: Vec::new(),
            },
            None,
            0,
        )
    };
    let dependencies = Dependencies::read(
        &tx,
        &context,
        &draft,
        topology.channel.driver_id,
        maximum,
        Some(&mut credit),
    )
    .await?;
    // Even the smallest pending object needs two full rows and writer bookkeeping.
    // Refuse an unsplittable selection before expanding any JSON declarations.
    let selected = draft
        .selected
        .saturating_add(draft.engineering.map_or(0, |r| r.points));
    if selected
        .saturating_add(existing_work)
        .saturating_add(dependencies.work)
        > maximum
    {
        return Err(EngineeringError::Limit {
            resource: "publication_work",
            requested: selected
                .saturating_add(existing_work)
                .saturating_add(dependencies.work),
            maximum,
        }
        .into());
    }
    let original = match &dependencies.baseline {
        Some(identity) => Some((identity, identity.load(&tx, &budget, byte_limit).await?)),
        None => None,
    };
    let mut catalog = Catalogue::open(
        &tx,
        &draft,
        &topology,
        budget.clone(),
        byte_limit,
        context.authority.deadline,
    )
    .await?;
    let rows = Rows::read(
        &tx,
        &draft,
        context.authority.deadline,
        byte_limit,
        Some(&mut credit),
    )
    .await?;
    tx.commit().await.map_err(StorageError::database)?;
    check()?;
    let mut historical = None;
    if let Some((id, body)) = original {
        let base = body.decode(id, &topology, &draft, context.authority.deadline)?;
        if draft.target.restoration.is_some() {
            historical = Some(base.into_topology(&mut credit)?);
        } else {
            catalog.baseline = Some(base);
        }
        check()?;
    }
    let row_proof = rows.proof;
    let selected_work = rows.work;
    let previous_channel =
        (historical.is_some() || project.is_some()).then(|| topology.channel.clone());
    let mut projection = Projection::new(&draft, topology, next, &dependencies, catalog)?;
    let restoration = match (draft.target.restoration, historical) {
        (Some(selected), Some(history)) => {
            Some(projection.restore(selected, history, Arc::clone(&store.limits), &mut credit)?)
        }
        (None, None) => None,
        _ => return Err(conflict("missing reviewed archive or restore intent")),
    };
    if let Some(plan) = project.as_ref() {
        if bounded_json(
            &(&plan.mapping.page, plan.request.acquisition.contract()),
            byte_limit,
        )?
        .0 != plan.stored.reference.binding
            || bounded_json(&plan.request, byte_limit)?.0 != plan.stored.reference.intent
        {
            return Err(conflict(
                "the recompiled IEC project does not match the sealed request",
            ));
        }
        projection.engineering(&draft, plan, dependencies.engineering_changed)?;
    }
    rows.decode(&mut credit, |item| {
        check()?;
        projection.project(item).map(|_| ())
    })?;
    projection.finish(context.in_session && restoration.is_none())?;
    dependencies.effects.review(
        &projection.topology,
        &projection.delta,
        &mut projection.catalog,
        &mut projection.impact,
    )?;
    let Projection {
        topology,
        delta,
        mut impact,
        catalog,
        next,
        ..
    } = projection;
    let report = Arc::new(catalog.finish(&topology, &delta.members.devices, &mut impact)?);
    let (after, after_size, after_rows) = topology.fingerprint(maximum.saturating_mul(1024))?;
    let history = Revision {
        topology: &topology,
        origins: &delta.origins,
        grants: &delta.grants,
    };
    let archive = history.encode(
        draft.protocol,
        &mut credit,
        byte_limit,
        context.authority.deadline,
    )?;
    let size = archive.bytes();
    let mut charge = HistoryCharge::begin();
    charge.channel(
        archive.stored_bytes(),
        &dependencies.effects.applications()?,
    )?;
    let keys = delta
        .origins
        .iter()
        .try_fold(0usize, |bytes, member| {
            bytes.checked_add(member.business_key.len())
        })
        .ok_or(EngineeringError::Capacity("bound membership keys"))?;
    charge.members(delta.origins.len(), keys, Activity::Onboarding)?;
    let (delta_proof, delta_bytes) = bounded_json(&delta, byte_limit).map_err(|_| {
        EngineeringError::Capacity("one publication delta exceeds the writer byte limit")
    })?;
    let engineering_bytes = project.as_ref().map_or(0, |plan| plan.stored.request.len());
    let work = existing_work
        .saturating_add(restoration.as_ref().map_or(0, |r| r.work))
        .saturating_add(engineering_bytes.div_ceil(1024))
        .saturating_add(after_rows.max(after_size.div_ceil(1024)))
        .saturating_add(selected_work)
        .saturating_add(dependencies.work)
        .saturating_add(report.bytes().div_ceil(1024))
        .saturating_add(selected)
        .saturating_add(delta.origins.len())
        .saturating_add(
            delta
                .grants
                .iter()
                .map(|g| 1 + g.applications.len() + g.feedback.len())
                .sum::<usize>(),
        )
        .saturating_add(size.div_ceil(1024))
        .saturating_add(32);
    let bytes = size
        .saturating_add(restoration.as_ref().map_or(0, |r| r.bytes))
        .saturating_add(delta_bytes.saturating_mul(2))
        .saturating_add(4096)
        .saturating_add(engineering_bytes.saturating_mul(3))
        .saturating_add(selected.saturating_mul(512))
        .saturating_add(target_bytes.saturating_mul(2));
    for (resource, requested, maximum) in [
        ("publication_bytes", bytes, byte_limit),
        ("publication_work", work, maximum),
    ] {
        if requested > maximum {
            return Err(EngineeringError::Limit {
                resource,
                requested,
                maximum,
            }
            .into());
        }
    }
    let digest = ReviewDigest(
        bounded_json(
            &(
                "commissioning-preview",
                draft.version,
                dependencies.digest,
                before,
                row_proof,
                delta_proof,
                after,
                &impact,
            ),
            byte_limit,
        )?
        .0,
    );
    let impact_identity = bounded_json(&impact, byte_limit)?.0;
    let preview = Preview {
        document: Some(report),
        id: Uuid::new_v4().try_into()?,
        version: draft.version,
        scope_digest: dependencies.digest,
        digest,
        expires_ms: draft
            .expires_ms
            .min(commissioning::now_ms() + i64::from(store.limits.preview_ttl_secs) * 1000),
        impact,
    };
    // The admitted projection already includes the writer's delta, archive
    // and the full native conversion. Keep a common owner across cancellation.
    // Queue admission still charges the independent transactional footprint.
    if !credit.grow(bytes.saturating_sub(credit.bytes())) {
        return Err(EngineeringError::Capacity("retained publication bytes").into());
    }
    let rules = delta.grants.iter().flat_map(|grant| &grant.feedback);
    let mut feedback = Buffer::try_with_capacity(&budget, rules.clone().count())?;
    for rule in rules {
        feedback.try_push_with(|| Requirement {
            point_id: rule.point_id,
            basis: rule.rule.basis,
        })?;
    }
    feedback.sort_unstable_by_key(|item| item.point_id);
    feedback.dedup();
    if feedback
        .windows(2)
        .any(|pair| pair[0].point_id == pair[1].point_id)
    {
        return Err(invalid(
            "conflicting feedback quality requirements for one source",
        ));
    }
    let Delta {
        members,
        origins,
        grants,
    } = delta;
    let grants = GrantPlan::prepare(grants, &dependencies.effects, &mut credit)?;
    let credit = Shared::try_new(&budget, || credit)
        .map_err(|_| EngineeringError::Capacity("publication lease owner"))?;
    let writer = Box::new(Plan {
        max_source_bytes: store.limits.max_source_bytes,
        impact: impact_identity,
        projection_credit: credit.clone(),
        owner: Arc::clone(&store.writer),
        context,
        channel: topology
            .channel
            .clone()
            .edit(previous_channel.as_ref().unwrap_or(&topology.channel)),
        watermarks,
        next,
        dependency_proof: dependencies.digest,
        row_proof,
        before,
        after,
        archive,
        restoration,
        members,
        origins,
        grants,
        digest,
        work,
        bytes,
        project,
    });
    Ok(Candidate {
        history_bytes: charge.bytes(),
        feedback,
        preview,
        material: channel_input(topology.channel.clone()),
        topology: topology.into(),
        writer,
        credit,
    })
}
