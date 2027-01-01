//! Channel read receiving stages shared by page, list, detail and metadata validation.
use super::super::{page_projection, topology};
use crate::{
    ingress::{
        decode::{Failure, Scope},
        input_error,
    },
    response::{error::WebError, WebResponse, WebResult},
};
use async_trait::async_trait;
use ng_gateway_contracts::management::{
    channel::{
        ChannelConfigurationView, ChannelConnectionPolicyView, ChannelDetailView, ChannelListView,
        ChannelPageView, ChannelPublicationView, Sha256Digest,
    },
    connection::DecimalU64,
};
use ng_gateway_domain::{
    domain::{
        channel::ChannelInfo,
        configuration::{ConfigurationState, ConfigurationView},
        engineering_publication::EngineeringPublicationRecord,
    },
    enums::common::EntityType,
    error::storage::StorageError,
    ports::{
        channel_read::{ChannelRead, ChannelReadReceiver, ChannelRows, ConfigurationFields},
        topology::{TopologyPageBounds, TopologyReadError, TopologyReader},
    },
    web::input::{InputParts, InputRetention, RequestInput},
    SouthwardManager,
};
use ng_gateway_runtime::{admission::ByteBudget, allocation::Buffer};
use std::{fmt::Write as _, io::ErrorKind as StdErrorKind, ops::ControlFlow, slice};

/// Initial store errors can keep their original retained response path.
pub(in crate::api::boot) enum ReadFailure {
    Selection(TopologyReadError),
    Receiving(WebError),
    Missing,
}

impl From<ReadFailure> for WebError {
    fn from(error: ReadFailure) -> Self {
        match error {
            ReadFailure::Selection(error) => topology::failure(error),
            ReadFailure::Receiving(error) => error,
            ReadFailure::Missing => WebError::NotFound(EntityType::Channel.to_string()),
        }
    }
}

pub(in crate::api::boot) struct StoredChannels {
    page: Option<TopologyPageBounds>,
    records: RequestInput<Vec<ChannelInfo>>,
}

struct StoreReceiver<'a> {
    retention: &'a InputRetention,
    result: Option<WebResult<StoredChannels>>,
}

#[async_trait(?Send)]
impl ChannelReadReceiver for StoreReceiver<'_> {
    async fn receive(&mut self, rows: &mut dyn ChannelRows) {
        let page = rows.pagination();
        self.result = Some(
            records(rows, self.retention.clone().wrap(()))
                .await
                .map(|records| StoredChannels { page, records }),
        );
    }
}

/// Consume every persisted stage before the original native snapshot returns to its owner.
pub(in crate::api::boot) async fn load(
    reader: &dyn TopologyReader,
    selection: ChannelRead,
    retention: &InputRetention,
) -> Result<StoredChannels, ReadFailure> {
    let mut receiver = StoreReceiver {
        retention,
        result: None,
    };
    let present = reader
        .read_channels(selection, retention, &mut receiver)
        .await
        .map_err(ReadFailure::Selection)?;
    if !present {
        return Err(ReadFailure::Missing);
    }
    receiver
        .result
        .unwrap_or_else(|| Err(StorageError::StorageUnavailable.into()))
        .map_err(ReadFailure::Receiving)
}

fn capacity(_: Failure) -> WebError {
    WebError::TooManyRequests
}

fn text(scope: &mut Scope, value: &str) -> WebResult<String> {
    scope.string::<Failure>(value).map_err(capacity)
}

fn channels(
    snapshot: &dyn ChannelRows,
    receiving: &RequestInput<()>,
) -> WebResult<RequestInput<Vec<ChannelInfo>>> {
    let original = receiving.origin().allocation_budget();
    let mut domain_error = None;
    let result = receiving.derive(|| {
        let mut scope = Scope::new(original);
        let decoded = (|| -> WebResult<Vec<ChannelInfo>> {
            let mut records = Vec::new();
            let mut error = None;
            snapshot.visit_channels(&mut |row| {
                let received = (|| -> WebResult<()> {
                    // Keep the temporary JSON owner through typed policy validation.
                    let policy = {
                        let mut temporary = Scope::new(original);
                        row.connection_policy(&mut |bytes| {
                            topology::driver_config(bytes, original, &mut temporary)
                        })
                        .map_err(topology::failure)?
                    };
                    let fields = row.fields().map_err(topology::failure)?;
                    let name = text(&mut scope, fields.name)?;
                    let driver_type = text(&mut scope, fields.driver_type)?;
                    let driver_config = row
                        .driver_config(&mut |bytes| {
                            topology::driver_config(bytes, original, &mut scope)
                        })
                        .map_err(topology::failure)?;
                    let channel = ChannelInfo {
                        can_activate: false,
                        configuration: None,
                        engineering_publication: None,
                        id: fields.id,
                        name,
                        driver_id: fields.driver_id,
                        driver_type,
                        collection_type: fields.collection_type,
                        period: fields.period,
                        report_type: fields.report_type,
                        status: fields.status,
                        connection_policy: policy,
                        driver_config,
                        connection_state: None,
                        runtime_driver_type: None,
                    };
                    scope.push(&mut records, channel).map_err(capacity)?;
                    Ok(())
                })();
                match received {
                    Ok(()) => ControlFlow::Continue(()),
                    Err(cause) => {
                        error = Some(cause);
                        ControlFlow::Break(())
                    }
                }
            });
            if let Some(error) = error {
                return Err(error);
            }
            Ok(records)
        })();
        match decoded {
            Ok(value) => Ok((value, scope.into_credit())),
            Err(error) => {
                domain_error = Some(error);
                Err(StdErrorKind::InvalidData.into())
            }
        }
    });
    result.map_err(|error| domain_error.unwrap_or_else(|| input_error(error)))
}

/// The runtime owns this borrowed value until the synchronous visitor returns.
fn runtime_driver_type(
    manager: &dyn SouthwardManager,
    id: i32,
    retention: &InputRetention,
) -> WebResult<Option<String>> {
    let mut scope = Scope::new(retention.origin().allocation_budget());
    let mut value = None;
    manager
        .visit_channel_runtime_driver_type(id, &mut |borrowed| {
            value = Some(
                scope
                    .string::<Failure>(borrowed)
                    .map_err(|_| StdErrorKind::OutOfMemory)?,
            );
            Ok(())
        })
        .map_err(input_error)?;
    let mut credit = scope.into_credit();
    if let Err(error) = retention.storage_credit().merge(&mut credit) {
        drop(value);
        return Err(input_error(error));
    }
    Ok(value)
}

/// Format exact decimal revisions only after their concrete String capacity is admitted.
fn revision(scope: &mut Scope, value: i64) -> WebResult<String> {
    let magnitude = value.unsigned_abs();
    let digits = if magnitude == 0 {
        1
    } else {
        magnitude.ilog10() as usize + 1
    };
    let capacity_bytes = digits + usize::from(value < 0);
    scope.reserve::<Failure>(capacity_bytes).map_err(capacity)?;
    let mut result = String::new();
    result
        .try_reserve_exact(capacity_bytes)
        .map_err(|_| WebError::TooManyRequests)?;
    if result.capacity() != capacity_bytes {
        return Err(WebError::TooManyRequests);
    }
    write!(&mut result, "{value}")
        .map_err(|_| WebError::InternalError("configuration revision formatting failed".into()))?;
    Ok(result)
}

fn push<T>(values: &mut Buffer<T>, original: &ByteBudget, value: T) -> WebResult<()> {
    if values.len() == values.capacity() {
        let next = values
            .capacity()
            .checked_mul(2)
            .ok_or(WebError::TooManyRequests)?
            .max(4);
        values
            .try_grow_capacity(original, next)
            .map_err(input_error)?;
    }
    values.try_push_with(|| value).map_err(input_error)
}

/// Keep the original stage ordering: channels, all configurations, publications, final match.
pub(super) async fn records(
    snapshot: &mut dyn ChannelRows,
    receiving: RequestInput<()>,
) -> WebResult<RequestInput<Vec<ChannelInfo>>> {
    let input = channels(snapshot, &receiving)?;
    let mut parts = input.into_parts();
    let original = parts.retention.origin().allocation_budget().clone();
    snapshot.finish_channels().map_err(topology::failure)?;

    // Temporary arrays own independent exact backing leases; only payload moves to the DTO.
    let mut configuration_scope = Scope::new(&original);
    let mut models: Buffer<Option<ConfigurationFields<String>>> = Buffer::default();
    while snapshot
        .next_configurations()
        .await
        .map_err(topology::failure)?
    {
        let mut index = 0;
        while let Some(fields) = snapshot.configuration_at(index) {
            let fields = fields.map_err(topology::failure)?;
            index += 1;
            let last_error = fields
                .last_error
                .map(|value| text(&mut configuration_scope, value))
                .transpose()?;
            let model = ConfigurationFields {
                channel_id: fields.channel_id,
                desired_revision: fields.desired_revision,
                applied_revision: fields.applied_revision,
                state: fields.state,
                last_error,
                updated_at: fields.updated_at,
            };
            push(&mut models, &original, Some(model))?;
        }
    }
    // Do not validate an early batch before a later batch's SQL or field decoding.
    for model in models.iter().flatten() {
        snapshot
            .validate_configuration(model)
            .map_err(topology::failure)?;
    }
    let mut configurations: Buffer<(i32, Option<ConfigurationView>)> = Buffer::default();
    for model in models.iter_mut() {
        let model = model
            .take()
            .ok_or_else(|| WebError::InternalError("configuration snapshot lost a row".into()))?;
        let desired_revision = revision(&mut configuration_scope, model.desired_revision)?;
        let applied_revision = model
            .applied_revision
            .map(|value| revision(&mut configuration_scope, value))
            .transpose()?;
        push(
            &mut configurations,
            &original,
            (
                model.channel_id,
                Some(ConfigurationView {
                    channel_id: model.channel_id,
                    desired_revision,
                    applied_revision,
                    state: model.state,
                    last_error: model.last_error,
                    updated_at: model.updated_at,
                }),
            ),
        )?;
    }
    drop(models);

    let mut publication_scope = Scope::new(&original);
    let mut publications: Buffer<(i32, usize, Option<EngineeringPublicationRecord>)> =
        Buffer::default();
    while snapshot
        .next_publications()
        .await
        .map_err(topology::failure)?
    {
        let mut index = 0;
        while let Some(fields) = snapshot.publication_at(index) {
            let fields = fields.map_err(topology::failure)?;
            index += 1;
            let desired_revision = revision(&mut publication_scope, fields.desired_revision)?;
            let base_revision = fields
                .base_revision
                .map(|value| revision(&mut publication_scope, value))
                .transpose()?;
            let published_by = text(&mut publication_scope, fields.published_by)?;
            let ordinal = publications.len();
            push(
                &mut publications,
                &original,
                (
                    fields.channel_id,
                    ordinal,
                    Some(EngineeringPublicationRecord {
                        channel_id: fields.channel_id,
                        desired_revision,
                        base_revision,
                        source_digest: fields.source_digest,
                        preview_digest: fields.preview_digest,
                        published_by,
                        created_at: fields.created_at,
                    }),
                ),
            )?;
        }
    }
    publications.sort_unstable_by_key(|(id, ordinal, _)| (*id, *ordinal));
    // Missing configuration is checked only after every publication has been parsed.
    // Check before moving any payload so an error cannot drop its lease ahead of the DTO.
    for channel in &parts.value {
        if configurations
            .binary_search_by_key(&channel.id, |(id, _)| *id)
            .is_err()
        {
            return Err(StorageError::EntityNotFound(format!(
                "configuration state for channel {}",
                channel.id
            ))
            .into());
        }
    }
    for index in 0..publications.len() {
        let (id, _, publication) = &publications[index];
        let configuration = configurations
            .binary_search_by_key(id, |(id, _)| *id)
            .ok()
            .and_then(|index| configurations[index].1.as_ref());
        let last_for_channel = index + 1 == publications.len() || publications[index + 1].0 != *id;
        let keep = last_for_channel
            && publication.as_ref().is_some_and(|publication| {
                configuration.is_some_and(|configuration| {
                    configuration.desired_revision == publication.desired_revision
                })
            });
        if !keep {
            if let Some(publication) = publications[index].2.take() {
                let bytes = publication
                    .desired_revision
                    .capacity()
                    .checked_add(
                        publication
                            .base_revision
                            .as_ref()
                            .map_or(0, String::capacity),
                    )
                    .and_then(|bytes| bytes.checked_add(publication.published_by.capacity()))
                    .ok_or(WebError::TooManyRequests)?;
                drop(publication);
                publication_scope
                    .release::<Failure>(bytes)
                    .map_err(capacity)?;
            }
        }
    }
    // Install the original payload receipts before values cross into the final response owner.
    let mut configuration_credit = configuration_scope.into_credit();
    let mut publication_credit = publication_scope.into_credit();
    if let Err(error) = parts
        .retention
        .storage_credit()
        .merge(&mut configuration_credit)
        .and_then(|()| {
            parts
                .retention
                .storage_credit()
                .merge(&mut publication_credit)
        })
    {
        drop(configurations);
        drop(publications);
        drop(parts);
        return Err(input_error(error));
    }
    for channel in &mut parts.value {
        let index = configurations
            .binary_search_by_key(&channel.id, |(id, _)| *id)
            .map_err(|_| {
                WebError::InternalError("validated configuration snapshot changed".into())
            })?;
        channel.configuration = configurations[index].1.take();
        channel.engineering_publication = publications
            .partition_point(|(id, _, _)| *id <= channel.id)
            .checked_sub(1)
            .filter(|index| publications[*index].0 == channel.id)
            .and_then(|index| publications[index].2.take());
    }
    drop(configurations);
    drop(publications);
    drop(receiving);
    let InputParts { value, retention } = parts;
    Ok(retention.wrap(value))
}

fn enrich(
    channels: &mut [ChannelInfo],
    retention: &InputRetention,
    manager: &dyn SouthwardManager,
    can_activate: bool,
) -> WebResult<()> {
    for channel in channels {
        channel.can_activate = can_activate;
        if let Some(view) = channel.configuration.as_mut() {
            let desired = view
                .desired_revision
                .parse()
                .map_err(|_| WebError::InternalError("invalid channel revision".into()))?;
            let state = manager.activation_state(channel.id, desired, view.state);
            if state == ConfigurationState::Blocked && state != view.state {
                let mut scope = Scope::new(retention.origin().allocation_budget());
                let text = scope
                    .string::<Failure>(ConfigurationState::UNPUBLISHED)
                    .map_err(capacity)?;
                retention
                    .storage_credit()
                    .merge(&mut scope.into_credit())
                    .map_err(input_error)?;
                view.last_error = Some(text);
            }
            view.state = state;
        }
        channel.connection_state = manager
            .get_channel_connection_state(channel.id)
            .map(|state| state.as_ref().clone());
        channel.runtime_driver_type = runtime_driver_type(manager, channel.id, retention)?;
    }
    Ok(())
}

/// Move fully validated channel data to the numbered wire projection.
fn detail_view(channel: ChannelInfo) -> ChannelDetailView {
    ChannelDetailView {
        can_activate: channel.can_activate,
        configuration: channel.configuration.map(|value| ChannelConfigurationView {
            channel_id: value.channel_id,
            desired_revision: value.desired_revision,
            applied_revision: value.applied_revision,
            state: page_projection::configuration_state(value.state),
            last_error: value.last_error,
            updated_at: value.updated_at,
        }),
        engineering_publication: channel.engineering_publication.map(|value| {
            ChannelPublicationView {
                channel_id: value.channel_id,
                desired_revision: value.desired_revision,
                base_revision: value.base_revision,
                source_digest: Sha256Digest(value.source_digest.into()),
                preview_digest: Sha256Digest(value.preview_digest.0),
                published_by: value.published_by,
                created_at: value.created_at,
            }
        }),
        id: channel.id,
        name: channel.name,
        driver_id: channel.driver_id,
        driver_type: channel.driver_type,
        collection_type: channel.collection_type as i16,
        period: channel.period,
        report_type: channel.report_type as i16,
        status: channel.status as i16,
        connection_policy: ChannelConnectionPolicyView {
            connect_timeout_ms: DecimalU64(channel.connection_policy.connect_timeout_ms),
            read_timeout_ms: DecimalU64(channel.connection_policy.read_timeout_ms),
            write_timeout_ms: DecimalU64(channel.connection_policy.write_timeout_ms),
            backoff: page_projection::retry_policy(channel.connection_policy.backoff),
        },
        driver_config: channel.driver_config,
        connection_state: channel
            .connection_state
            .map(page_projection::connection_state),
        runtime_driver_type: channel.runtime_driver_type,
    }
}

/// Finish the page shape after every persisted field and enrichment phase has succeeded.
pub(super) fn receive_page(
    snapshot: StoredChannels,
    manager: &dyn SouthwardManager,
    can_activate: bool,
) -> WebResult<RequestInput<WebResult<WebResponse<ChannelPageView>>>> {
    let page = snapshot.page.ok_or_else(|| {
        WebError::InternalError("channel page snapshot omitted pagination".into())
    })?;
    let mut parts = snapshot.records.into_parts();
    enrich(&mut parts.value, &parts.retention, manager, can_activate)?;
    let InputParts { value, retention } = parts;
    let records = page_projection::rows(value, &retention, detail_view)?;
    Ok(retention.wrap(Ok(WebResponse::ok(ChannelPageView {
        records,
        total: page.total,
        pages: page.pages,
        page: page.page,
        page_size: page.page_size,
    }))))
}

/// Preserve the list wire array and its original ordering through final output ownership.
pub(super) fn receive_list(
    snapshot: StoredChannels,
    manager: &dyn SouthwardManager,
    can_activate: bool,
) -> WebResult<RequestInput<WebResult<WebResponse<ChannelListView>>>> {
    let mut parts = snapshot.records.into_parts();
    enrich(&mut parts.value, &parts.retention, manager, can_activate)?;
    let InputParts { value, retention } = parts;
    let records = page_projection::rows(value, &retention, detail_view)?;
    Ok(retention.wrap(Ok(WebResponse::ok(ChannelListView(records)))))
}

/// Preserve the original complete persisted-data preflight without adding runtime checks.
/// Metadata callers may discard the admitted DTO only after all original stages succeed.
pub(in crate::api::boot) fn receive_metadata(
    snapshot: StoredChannels,
) -> WebResult<RequestInput<ChannelInfo>> {
    let mut parts = snapshot.records.into_parts();
    if parts.value.len() != 1 {
        return Err(WebError::InternalError(
            "channel detail snapshot is not singular".into(),
        ));
    }
    let channel = parts
        .value
        .pop()
        .ok_or_else(|| WebError::InternalError("channel detail snapshot lost its row".into()))?;
    drop(parts.value);
    Ok(parts.retention.wrap(channel))
}

/// Enrich the admitted single-channel response only after persisted validation completes.
pub(super) fn receive_detail(
    snapshot: StoredChannels,
    manager: &dyn SouthwardManager,
    can_activate: bool,
) -> WebResult<RequestInput<WebResult<WebResponse<ChannelDetailView>>>> {
    let mut parts = receive_metadata(snapshot)?.into_parts();
    enrich(
        slice::from_mut(&mut parts.value),
        &parts.retention,
        manager,
        can_activate,
    )?;
    let InputParts { value, retention } = parts;
    Ok(retention.wrap(Ok(WebResponse::ok(detail_view(value)))))
}

#[cfg(test)]
mod persisted_json_tests {
    use super::{topology::driver_config, ByteBudget, Scope};
    use ng_gateway_domain::{
        json_bound::value_bound_from_slice, ports::topology::TopologyJsonError,
    };
    use serde_json::Value;
    use std::error::Error;

    /// Measurement must retain the original parser's category, full-slice position and text.
    #[test]
    fn malformed_persisted_json_keeps_native_serde_diagnostics() -> Result<(), Box<dyn Error>> {
        let cases: &[&[u8]] = &[
            br#""\uD800""#,
            b" \n\t{\"bad\":\"\\uD800\"}",
            b"\n {\"\\uD800\": 0}",
            b"\n [1,]",
            b"  \n{\"a\": 1} trailing",
            b"\n{\"bad\":\"\xff\"}",
        ];
        for bytes in cases {
            let expected = serde_json::from_slice::<Value>(bytes)
                .err()
                .ok_or("malformed fixture unexpectedly decoded")?;
            let measured = value_bound_from_slice(bytes, 0)
                .err()
                .ok_or("measurement accepted malformed fixture")?;
            assert_eq!(measured.classify(), expected.classify());
            assert_eq!(
                (measured.line(), measured.column()),
                (expected.line(), expected.column())
            );
            assert_eq!(measured.to_string(), expected.to_string());
            let budget = ByteBudget::try_new(1024 * 1024)?;
            let baseline = budget.used_bytes();
            let mut scope = Scope::new(&budget);
            let observed = driver_config(bytes, &budget, &mut scope)
                .err()
                .ok_or("receiving parser accepted malformed fixture")?;
            let TopologyJsonError::Decode(observed) = observed else {
                return Err("receiving parser returned capacity for malformed JSON".into());
            };
            assert_eq!(observed.classify(), expected.classify());
            assert_eq!(
                (observed.line(), observed.column()),
                (expected.line(), expected.column())
            );
            assert_eq!(observed.to_string(), expected.to_string());
            drop(scope);
            assert_eq!(budget.used_bytes(), baseline);
        }
        Ok(())
    }

    /// The existing Serde depth limit applies at exactly the same array boundary.
    #[test]
    fn measured_depth_boundary_matches_native_value() -> Result<(), Box<dyn Error>> {
        for depth in [125, 126, 127, 128, 129] {
            let input = format!(" \n{}0{}", "[".repeat(depth), "]".repeat(depth));
            let expected = serde_json::from_slice::<Value>(input.as_bytes());
            let measured = value_bound_from_slice(input.as_bytes(), 0);
            match (expected, measured) {
                (Ok(value), Ok(bound)) => {
                    assert!(bound.peak >= bound.retained);
                    drop(value);
                }
                (Err(expected), Err(measured)) => {
                    assert_eq!(measured.classify(), expected.classify());
                    assert_eq!(
                        (measured.line(), measured.column()),
                        (expected.line(), expected.column())
                    );
                    assert_eq!(measured.to_string(), expected.to_string());
                }
                _ => {
                    return Err(
                        format!("measurement and native Value disagree at depth {depth}").into(),
                    )
                }
            }
        }
        Ok(())
    }

    /// Refusal occurs before native DOM construction; a released original domain recovers.
    #[test]
    fn persisted_value_peak_refuses_before_construction_and_recovers() -> Result<(), Box<dyn Error>>
    {
        let bytes = br#"[0,1,2,3,4,5,6,7]"#;
        let bound = value_bound_from_slice(bytes, 0)?;
        let working = bytes.len() * 10 + 4096;
        let root = ByteBudget::control_bytes()?;
        let budget = ByteBudget::try_new(root + working + bound.peak)?;
        let blocker = budget
            .reserve(1)
            .ok_or("fixture needs one byte of pressure")?;
        let mut refused_scope = Scope::new(&budget);
        assert!(matches!(
            driver_config(bytes, &budget, &mut refused_scope),
            Err(TopologyJsonError::Capacity)
        ));
        drop(refused_scope);
        drop(blocker);
        assert_eq!(budget.used_bytes(), root);
        let mut scope = Scope::new(&budget);
        let value = driver_config(bytes, &budget, &mut scope)?;
        assert_eq!(value, serde_json::from_slice::<Value>(bytes)?);
        assert_eq!(budget.used_bytes(), root + bound.retained);
        drop(value);
        drop(scope);
        assert_eq!(budget.used_bytes(), root);
        Ok(())
    }
}
