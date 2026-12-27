//! Typed management projection. These values contain no runtime handles or grants.

use super::super::{channel::connection_settings, page_projection};
use crate::response::{error::WebError, WebResult};
use ng_gateway_contracts::management::{
    channel::{ChannelCreateRequest, Sha256Digest},
    commissioning::{
        Assessment, AttachSource, ChangeView, ChannelOutcome, CreateDraft, DraftDevice,
        DraftListItem, DraftVersionView, DraftView, EntryFilter, EntryView, EvidenceAccess,
        InterrogationView, PublicationSpaceView, SelectEntries, SelectionIntent, SourceLocation,
        SourceView, UpdateDraft,
    },
    connection::DecimalU64,
};
use ng_gateway_domain::{
    domain::{
        channel::NewChannel,
        commissioning::{
            candidate::{
                CandidateFilter, Declaration, Intent, Override, Range, Selection, SelectionChange,
            },
            comparison::{Resolve, SourceRow},
            history::Restore,
            inventory::Mark,
            limits::PublicationSpace,
            publication::{AuthorizedReceipt, EvidenceAccess as Access},
            Brief, Device, DraftVersion, NewDraft, Source, Target,
        },
        configuration::ConfigurationState,
    },
    enums::common::{AccessMode, CollectionType, ReportType, Status},
    ports::commissioning::{DraftDetail, Revision},
};
use ng_gateway_models::{
    change::{NullablePatch, Patch},
    commissioning::{Entry, SiteField},
};
use uuid::Uuid;

pub(super) fn storage(space: PublicationSpace) -> PublicationSpaceView {
    PublicationSpaceView {
        projected: DecimalU64(space.projected),
        ceiling: DecimalU64(space.ceiling),
        permanent_after: DecimalU64(space.permanent_after),
        permanent_growth: DecimalU64(space.permanent_growth),
        onboarding_reserve: DecimalU64(space.onboarding_reserve),
        editing_reserve: DecimalU64(space.editing_reserve),
        remaining: DecimalU64(space.remaining()),
        shortfall: DecimalU64(space.shortfall()),
        fits: space.fits(),
    }
}

pub(super) fn source_location(row: SourceRow) -> SourceLocation {
    SourceLocation {
        source_id: row.source_id,
        ordinal: row.ordinal,
    }
}

/// Reject invalid signed values instead of losing precision in a browser.
pub(super) fn decimal(n: i64) -> WebResult<DecimalU64> {
    u64::try_from(n)
        .map(DecimalU64)
        .map_err(|_| WebError::ServiceUnavailable)
}

/// All submitted revisions are canonical positive decimals in the SQLite domain.
pub(super) fn version(draft_id: Uuid, input: DecimalU64) -> WebResult<DraftVersion> {
    let revision = i64::try_from(input.0)
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| WebError::BadRequest("invalid positive draft revision".into()))?;
    Ok(DraftVersion { draft_id, revision })
}

pub(super) fn stamp(v: DraftVersion) -> WebResult<DraftVersionView> {
    Ok(DraftVersionView {
        draft_id: v.draft_id,
        draft_rev: decimal(v.revision)?,
    })
}

fn configuration(input: ChannelCreateRequest) -> WebResult<NewChannel> {
    let connection_policy = connection_settings(input.connection_policy);
    connection_policy
        .validate()
        .map_err(|e| WebError::UnprocessableEntity(e.to_string()))?;
    let invalid =
        || WebError::BadRequest("unknown channel collection, reporting or status value".into());
    Ok(NewChannel {
        status: match input.status {
            0 => Status::Enabled,
            1 => Status::Disabled,
            _ => return Err(invalid()),
        },
        name: input.name,
        driver_id: input.driver_id,
        collection_type: match input.collection_type {
            0 => CollectionType::Report,
            1 => CollectionType::Collection,
            _ => return Err(invalid()),
        },
        period: input.period,
        report_type: match input.report_type {
            0 => ReportType::Change,
            1 => ReportType::Always,
            _ => return Err(invalid()),
        },
        connection_policy,
        driver_config: input.driver_config,
    })
}

fn device(row: DraftDevice) -> Device {
    Device {
        local_ref: row.local_ref,
        device_id: row.device_id,
        name: row.name,
        device_type: row.device_type,
        driver_config: row.driver_config,
    }
}

pub(super) fn create(input: CreateDraft) -> WebResult<NewDraft> {
    let restore = input
        .restore
        .map(|request| {
            let invalid = || WebError::BadRequest("invalid archived revision or digest".into());
            let mut digest = [0; 32];
            hex::decode_to_slice(&request.content_sha256, &mut digest).map_err(|_| invalid())?;
            if hex::encode(digest) != request.content_sha256 {
                return Err(invalid());
            }
            Ok(Restore {
                head: i64::try_from(request.expected_revision.0).map_err(|_| invalid())?,
                revision: i64::try_from(request.from_revision.0).map_err(|_| invalid())?,
                digest,
            })
        })
        .transpose()?;
    Ok(NewDraft {
        restore,
        request_id: input.request_id,
        protocol: input.protocol,
        channel_id: input.channel_id,
        device_id: input.device_id,
        target: Target {
            restoration: None,
            channel: input.channel.map(configuration).transpose()?,
            devices: input.devices.into_iter().map(device).collect(),
        },
    })
}

/// Resolve optional changes against the actual read baseline; the writer checks its revision again.
pub(super) fn patch(input: UpdateDraft, mut target: Target) -> WebResult<Revision> {
    match input.channel {
        NullablePatch::Keep => {}
        NullablePatch::Clear => target.channel = None,
        NullablePatch::Set(row) => target.channel = Some(configuration(row)?),
    }
    if let Patch::Set(devices) = input.devices {
        target.devices = devices.into_iter().map(device).collect();
    }
    Ok(Revision::Target(target))
}

fn access(code: Option<i16>) -> WebResult<Option<AccessMode>> {
    code.map(AccessMode::try_from)
        .transpose()
        .map_err(|_| WebError::BadRequest("invalid access mode".into()))
}

pub(super) fn source(input: AttachSource) -> WebResult<Revision> {
    let label = input.label;
    match (input.manual, input.project, input.asset_digest) {
        (Some(items), None, None) => {
            let entries = items
                .into_iter()
                .map(|item| {
                    Ok(Declaration {
                        name: item.name,
                        key: item.key,
                        data_type: item.data_type,
                        unit: item.unit,
                        driver_config: item.driver_config,
                        access_mode: access(item.access_mode)?,
                        device: item.device,
                    })
                })
                .collect::<WebResult<_>>()?;
            Ok(Revision::Manual { label, entries })
        }
        (None, Some(original), None) => Ok(Revision::Project { label, original }),
        (None, None, Some(digest)) => Ok(Revision::Asset {
            label,
            digest: digest
                .parse()
                .map_err(|_| WebError::BadRequest("invalid asset digest".into()))?,
        }),
        _ => Err(WebError::BadRequest("choose exactly one source".into())),
    }
}

fn change<T>(field: NullablePatch<T>) -> Option<Override<T>> {
    match field {
        NullablePatch::Keep => None,
        NullablePatch::Clear => Some(Override::Clear),
        NullablePatch::Set(value) => Some(Override::Set(value)),
    }
}

fn filter(input: EntryFilter) -> CandidateFilter {
    CandidateFilter {
        inventory_id: input.inventory_id,
        disposition: input.disposition,
        parent: input.parent,
        search: input.search,
        purpose: input.purpose,
        selected_only: input.selected_only,
    }
}

pub(super) fn selection(input: SelectEntries) -> WebResult<Revision> {
    let range = match (input.ordinals, input.filter) {
        (Some(ordinals), None) if input.except.is_empty() => Range::Rows { ordinals },
        (None, Some(value)) => Range::Matching {
            filter: filter(value),
            except: input.except,
        },
        _ => {
            return Err(WebError::BadRequest(
                "choose either rows or a filter with exclusions".into(),
            ))
        }
    };
    if let Some(decision) = input.resolution {
        let Range::Rows { ordinals } = range else {
            return Err(WebError::BadRequest("resolve one reviewed item".into()));
        };
        if input.intent != SelectionIntent::Resolve
            || input.choice.is_some()
            || ordinals.len() != 1
            || decision.installed.len() + decision.proposed.len() > 5
        {
            return Err(WebError::BadRequest(
                "expected the reviewed fields for a single point".into(),
            ));
        }
        let fields = |items: Vec<String>| {
            items
                .into_iter()
                .map(|name| {
                    name.parse::<SiteField>()
                        .map_err(|_| WebError::BadRequest("unknown reconciliation field".into()))
                })
                .collect::<WebResult<Vec<_>>>()
        };
        return Ok(Revision::Resolve(Resolve {
            preview_id: decision.preview_id.try_into()?,
            start: decision.start,
            point_id: decision.point_id,
            source: SourceRow {
                source_id: input.source_id,
                ordinal: ordinals[0],
            },
            installed: fields(decision.installed)?,
            proposed: fields(decision.proposed)?,
        }));
    }
    let selection = match (input.intent, input.choice) {
        (SelectionIntent::Clear, None) => None,
        (intent, Some(row)) => {
            let intent = match (intent, row.existing_id) {
                (SelectionIntent::Add, None) => Intent::Add,
                (SelectionIntent::Associate, Some(point_id)) => Intent::Associate { point_id },
                (SelectionIntent::Remove, Some(existing_id)) => Intent::Remove { existing_id },
                _ => {
                    return Err(WebError::BadRequest(
                        "intent and installed target do not agree".into(),
                    ))
                }
            };
            Some(Selection {
                reconciled: None,
                device_ref: row.device_ref,
                intent,
                name: row.name,
                key: row.key,
                data_type: row.data_type,
                access: access(row.access_mode)?,
                unit: change(row.unit),
                scale: change(row.scale),
                offset: change(row.offset),
                negate: row.negate,
                write_binding: row.write_binding,
                feedback: row
                    .feedback
                    .into_iter()
                    .map(serde_json::from_value)
                    .collect::<Result<_, _>>()
                    .map_err(|_| WebError::BadRequest("invalid feedback definition".into()))?,
                applications: row.applications,
            })
        }
        _ => {
            return Err(WebError::BadRequest(
                "operation requires a selection".into(),
            ))
        }
    };
    Ok(Revision::Select(SelectionChange {
        source_id: input.source_id,
        range,
        selection,
    }))
}

pub(super) fn summary(draft: Brief) -> WebResult<DraftListItem> {
    Ok(DraftListItem {
        draft_id: draft.version.draft_id,
        draft_rev: decimal(draft.version.revision)?,
        change_id: draft.change,
        restored_from: draft.restored_from.map(decimal).transpose()?,
        protocol: draft.protocol,
        channel_id: draft.channel,
        device_id: draft.device,
        name: draft.name,
        selected: draft.selected,
        expires_ms: decimal(draft.expires_ms)?,
    })
}

fn source_view(s: Source) -> WebResult<SourceView> {
    Ok(SourceView {
        source_id: s.id,
        kind: s.kind,
        label: s.label,
        digest: Sha256Digest(s.digest).to_string(),
        asset_digest: s.asset.map(|id| id.to_string()),
        endpoint: s.coverage.endpoint.map(|a| a.to_string()),
        created_ms: decimal(s.created_ms)?,
        entries: u32::try_from(s.entries).map_err(|_| WebError::ServiceUnavailable)?,
        retired: u32::try_from(s.retired).map_err(|_| WebError::ServiceUnavailable)?,
        complete: s.coverage.complete,
        gaps: s.coverage.gaps,
        reason: s.coverage.reason,
        generation: s.coverage.generation,
        first: s.coverage.first,
        last: s.coverage.last,
        interrogation: s.coverage.interrogation.map(|r| {
            let reply = |(cot, sent, received): (u8, u16, u16)| [u16::from(cot), sent, received];
            InterrogationView {
                ca: r.ca,
                counter: r.counter,
                qualifier: r.qualifier,
                acceptance: r.acceptance.map(reply),
                termination: reply(r.termination),
                completed: r.completed,
            }
        }),
    })
}

pub(super) fn detail(value: DraftDetail) -> WebResult<DraftView> {
    let d = value.draft;
    let channel = d.target.channel.map(page_projection::draft_channel);
    Ok(DraftView {
        restored_from: d
            .target
            .restoration
            .map(|v| decimal(v.target.revision))
            .transpose()?,
        task_id: value.task_id,
        observable: value.observable,
        isolated_endpoint: value.isolated_endpoint.map(|a| a.to_string()),
        engineering_source: d.engineering.map(|reference| reference.source_id),
        draft_id: d.version.draft_id,
        draft_rev: decimal(d.version.revision)?,
        protocol: d.protocol,
        channel_id: d.channel_id,
        device_id: d.device_id,
        base_revision: d.base_revision.map(decimal).transpose()?,
        channel,
        devices: d
            .target
            .devices
            .into_iter()
            .map(|row| DraftDevice {
                local_ref: row.local_ref,
                device_id: row.device_id,
                name: row.name,
                device_type: row.device_type,
                driver_config: row.driver_config,
            })
            .collect(),
        sources: value
            .sources
            .into_iter()
            .map(source_view)
            .collect::<WebResult<_>>()?,
        selected: u32::try_from(
            d.selected
                .saturating_add(d.engineering.map_or(0, |v| v.points)),
        )
        .map_err(|_| WebError::ServiceUnavailable)?,
        expires_ms: decimal(d.expires_ms)?,
        change_id: d.change_id,
    })
}

pub(super) fn entry(
    (ordinal, row, selection): (u32, Entry, Option<Selection>),
    mark: Option<Mark>,
) -> WebResult<EntryView> {
    Ok(EntryView {
        assessment: mark.map(|v| Assessment {
            category: v.category,
            existing_id: v.existing_id,
            reason: v.reason.to_string(),
        }),
        ordinal,
        native_id: row.native_id,
        parent: row.parent,
        label: row.label,
        purpose: row.purpose,
        key: row.key,
        data_type: row.data_type,
        unit: row.unit,
        readable: row.readable,
        writable: row.writable,
        configuration: row.configuration,
        sample: row.sample,
        unavailable: row.unavailable,
        selection: selection
            .map(serde_json::to_value)
            .transpose()
            .map_err(|_| WebError::ServiceUnavailable)?,
    })
}

pub(super) fn receipt(authorized: AuthorizedReceipt) -> WebResult<ChangeView> {
    let item = authorized.receipt;
    let evidence = match authorized.evidence {
        Access::Summary => EvidenceAccess::Summary,
        Access::Samples => EvidenceAccess::Samples,
        Access::Readback => EvidenceAccess::Readback,
    };
    let channels = item
        .channels
        .into_iter()
        .map(|c| {
            Ok(ChannelOutcome {
                channel_id: c.channel_id,
                target_revision: decimal(c.target_revision)?,
                desired: c.desired.map(decimal).transpose()?,
                applied: c.applied.map(decimal).transpose()?,
                state: c.state.map(|s| {
                    match s {
                        ConfigurationState::Pending => "pending",
                        ConfigurationState::Activating => "activating",
                        ConfigurationState::Active => "active",
                        ConfigurationState::Disabled => "disabled",
                        ConfigurationState::Failed => "failed",
                    }
                    .to_owned()
                }),
                diagnostic: c.diagnostic,
                verification: c
                    .verification
                    .map(super::verification::summary)
                    .transpose()?,
            })
        })
        .collect::<WebResult<_>>()?;
    Ok(ChangeView {
        evidence,
        change_id: item.change_id.into(),
        draft_id: item.version.draft_id,
        draft_rev: decimal(item.version.revision)?,
        committed_ms: decimal(item.committed_ms)?,
        channels,
    })
}
