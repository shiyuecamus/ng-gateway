//! Management channel reads preserve the lifetime and ordering of enrichment batches.

use super::topology::{TopologyJsonDecoder, TopologyPageBounds, TopologyReadError};
use crate::{
    domain::{
        channel::ChannelPageQuery, commissioning::publication::ReviewDigest, common::SortParams,
        configuration::ConfigurationState,
    },
    enums::common::{CollectionType, ReportType, Status},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ng_gateway_sdk::{engineering::AssetDigest, southward::model::ConnectionPolicy};
use serde_json::Value;
use std::ops::ControlFlow;

/// Select the channel rows to receive before reading their configuration and provenance.
pub enum ChannelRead {
    /// Count and select the original filtered page.
    Page(ChannelPageQuery),
    /// Select all channels in the requested order.
    List(SortParams),
    /// Select the channel when present.
    Detail(i32),
}

/// Fixed persisted fields. Text stays borrowed from the selected row.
pub struct ChannelFields<'a> {
    /// Persisted channel identity.
    pub id: i32,
    /// Borrowed channel name.
    pub name: &'a str,
    /// Associated driver identity.
    pub driver_id: i32,
    /// Required driver type and version.
    pub driver_type: &'a str,
    /// Configured collection mode.
    pub collection_type: CollectionType,
    /// Configured polling period when present.
    pub period: Option<u32>,
    /// Configured reporting mode.
    pub report_type: ReportType,
    /// Persisted administrative status.
    pub status: Status,
}

/// Persisted configuration facts before validating their combined state.
pub struct ConfigurationFields<Text> {
    /// Owning channel.
    pub channel_id: i32,
    /// Signed desired revision in its persisted representation.
    pub desired_revision: i64,
    /// Last applied revision, if one exists.
    pub applied_revision: Option<i64>,
    /// Current application state.
    pub state: ConfigurationState,
    /// Diagnostic present on a failed configuration.
    pub last_error: Option<Text>,
    /// Persisted state update time.
    pub updated_at: DateTime<Utc>,
}

/// Provenance for the selected channel and desired revision.
pub struct PublicationFields<'a> {
    /// Owning channel.
    pub channel_id: i32,
    /// Desired revision bound to the publication.
    pub desired_revision: i64,
    /// Optional original base revision.
    pub base_revision: Option<i64>,
    /// Verified source digest.
    pub source_digest: AssetDigest,
    /// Verified preview digest.
    pub preview_digest: ReviewDigest,
    /// Borrowed publishing principal.
    pub published_by: &'a str,
    /// Persisted publication time.
    pub created_at: DateTime<Utc>,
}

/// Decode fields in the established receiver order while their owner is live.
pub trait ChannelRowView {
    /// Decode the connection policy using the receiver's original allocation domain.
    fn connection_policy(
        &self,
        decode: &mut TopologyJsonDecoder<'_>,
    ) -> Result<ConnectionPolicy, TopologyReadError>;

    /// Decode fixed fields after validating the policy.
    fn fields(&self) -> Result<ChannelFields<'_>, TopologyReadError>;

    /// Decode the opaque driver configuration after receiving the fixed fields.
    fn driver_config(
        &self,
        decode: &mut TopologyJsonDecoder<'_>,
    ) -> Result<Value, TopologyReadError>;
}

/// Read channel projections, configuration, and publication in distinct stages.
#[async_trait(?Send)]
pub trait ChannelRows {
    /// Return page metadata when a page was selected.
    fn pagination(&self) -> Option<TopologyPageBounds>;

    /// Visit every row in order while its native storage is live.
    fn visit_channels(&self, inspect: &mut dyn FnMut(&dyn ChannelRowView) -> ControlFlow<()>);

    /// Retire channel rows after reception and keep the IDs needed by the next stages.
    fn finish_channels(&mut self) -> Result<(), TopologyReadError>;

    /// Advance to the next configuration batch. False retires the previous batch.
    async fn next_configurations(&mut self) -> Result<bool, TopologyReadError>;

    /// Borrow one decoded configuration from the current batch.
    fn configuration_at(
        &self,
        index: usize,
    ) -> Option<Result<ConfigurationFields<&str>, TopologyReadError>>;

    /// Validate combined configuration fields after every batch has decoded.
    fn validate_configuration(
        &self,
        configuration: &ConfigurationFields<String>,
    ) -> Result<(), TopologyReadError>;

    /// Advance to the next publication batch. False retires the previous batch.
    async fn next_publications(&mut self) -> Result<bool, TopologyReadError>;

    /// Borrow one decoded publication from the current batch.
    fn publication_at(
        &self,
        index: usize,
    ) -> Option<Result<PublicationFields<'_>, TopologyReadError>>;
}

/// The receiver completes all persisted-data phases before the snapshot retires.
#[async_trait(?Send)]
pub trait ChannelReadReceiver {
    /// Receive an existing channel selection in the original storage domain.
    async fn receive(&mut self, rows: &mut dyn ChannelRows);
}
