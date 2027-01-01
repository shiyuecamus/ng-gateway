//! Management projections from the installed topology store.

use super::channel_read::{ChannelRead, ChannelReadReceiver};
use crate::{
    domain::{common::SortParams, device::DevicePageQuery, point::PointPageQuery},
    enums::common::{AccessMode, DataPointType, Status},
    error::{storage::StorageError, NGResult, StorageResult},
    web::input::{InputRetention, RequestInput},
};
use async_trait::async_trait;
use ng_gateway_models::{
    query::PageWindowError,
    value::{data_type::DataType, range::NumericBound},
};
use ng_gateway_sdk::southward::{
    model::{ActionModel, ChannelModel, DeviceModel, PointModel},
    types::Status as RuntimeStatus,
};
use serde_json::{Error as JsonError, Value};

/// One device and its exact configured point and action ordinals.
pub type ChannelDeviceInput = (DeviceModel, Vec<PointModel>, Vec<ActionModel>);

/// The stored channel presented to the installed factory.
pub struct ChannelInput {
    /// Durable channel identity.
    pub channel_id: i32,
    /// Installed driver that owns validation.
    pub driver_id: i32,
    /// Administrative status of the staged configuration.
    pub status: RuntimeStatus,
    /// Keep the original decode failure until the factory and scope checks succeed.
    pub model: NGResult<ChannelModel>,
}

/// The staged channel with all configured device bindings.
pub struct ChannelTopologyInput {
    /// Driver selection and configured channel input.
    pub channel: ChannelInput,
    /// Exact staged device bindings in store order.
    pub devices: Vec<ChannelDeviceInput>,
}

/// Select a complete management device projection.
pub enum DeviceRead {
    /// Count and select the original filtered page.
    Page(DevicePageQuery),
    /// Select the device when present.
    Detail(i32),
    /// Select all devices bound to the channel in the requested order.
    ByChannel(i32, SortParams),
}

/// Select a complete management point projection.
pub enum PointRead {
    /// Count and select the original filtered page.
    Page(PointPageQuery),
    /// Select all points in identifier order.
    List,
    /// Select the point when present.
    Detail(i32),
}

/// Storage and receiving failures keep their original classifications.
#[derive(Debug, thiserror::Error)]
pub enum TopologyReadError {
    /// Original query, acquisition or field error.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// The original receiving owner could not admit the projection.
    #[error("topology receiving capacity exhausted")]
    Capacity,
    /// The observed count cannot be represented by page metadata.
    #[error(transparent)]
    PageCount(#[from] PageWindowError),
}

/// The receiver's admitted JSON decoder reports capacity and parse failures independently.
#[derive(Debug, thiserror::Error)]
pub enum TopologyJsonError {
    /// The original receiver refused allocation growth.
    #[error("topology JSON receiving capacity exhausted")]
    Capacity,
    /// The original JSON diagnostic, before the store attaches the persisted field identity.
    #[error(transparent)]
    Decode(#[from] JsonError),
}

/// Decode stored JSON within the original receiving owner.
pub type TopologyJsonDecoder<'a> = dyn FnMut(&[u8]) -> Result<Value, TopologyJsonError> + 'a;

/// Original metadata after validating the count and window.
#[derive(Clone, Copy)]
pub struct TopologyPageBounds {
    /// Total matching records in the same database snapshot as the page rows.
    pub total: u64,
    /// Number of pages at the requested size.
    pub pages: u32,
    /// Positive one-based page.
    pub page: u32,
    /// Positive page size.
    pub page_size: u32,
}

/// Fields of the persisted device projection. Text borrows the selected rows.
pub struct DeviceFields<'a> {
    /// Persisted device identifier.
    pub id: i32,
    /// Owning channel identifier.
    pub channel_id: i32,
    /// Borrowed device name.
    pub device_name: &'a str,
    /// Borrowed device type.
    pub device_type: &'a str,
    /// Persisted status.
    pub status: Status,
    /// SQL NULL is absent. JSON null remains a value.
    pub driver_config: Option<Value>,
}

/// Fields of the persisted point projection. Text borrows the selected rows.
pub struct PointFields<'a> {
    /// Persisted point identifier.
    pub id: i32,
    /// Owning device identifier.
    pub device_id: i32,
    /// Borrowed point name.
    pub name: &'a str,
    /// Borrowed point key.
    pub key: &'a str,
    /// Configured point type.
    pub r#type: DataPointType,
    /// Configured value type.
    pub data_type: DataType,
    /// Configured access mode.
    pub access_mode: AccessMode,
    /// Optional borrowed engineering unit.
    pub unit: Option<&'a str>,
    /// Optional minimum.
    pub min_value: Option<NumericBound>,
    /// Optional maximum.
    pub max_value: Option<NumericBound>,
    /// Optional target value type.
    pub transform_data_type: Option<DataType>,
    /// Optional scaling coefficient.
    pub transform_scale: Option<f64>,
    /// Optional offset.
    pub transform_offset: Option<f64>,
    /// Configured negation.
    pub transform_negate: bool,
    /// Required JSON, which may contain a JSON null.
    pub driver_config: Value,
}

/// Borrow selected device rows until the receiving callback completes.
pub trait DeviceRows {
    /// Return metadata for a paged selection.
    fn pagination(&self) -> Option<TopologyPageBounds>;

    /// Decode a row in storage order with the caller's admitted JSON decoder.
    fn fields_at(
        &self,
        index: usize,
        decode: &mut TopologyJsonDecoder<'_>,
    ) -> Option<Result<DeviceFields<'_>, TopologyReadError>>;
}

/// Borrow selected point rows until the receiving callback completes.
pub trait PointRows {
    /// Return metadata for a paged selection.
    fn pagination(&self) -> Option<TopologyPageBounds>;

    /// Decode a row in storage order with the caller's admitted JSON decoder.
    fn fields_at(
        &self,
        index: usize,
        decode: &mut TopologyJsonDecoder<'_>,
    ) -> Option<Result<PointFields<'_>, TopologyReadError>>;
}

/// Observe managed topology through this installation's physical store.
#[async_trait(?Send)]
pub trait TopologyReader: Send + Sync {
    /// Receive the staged channel selection. Only an absent detail returns false.
    async fn read_channels(
        &self,
        selection: ChannelRead,
        receiving: &InputRetention,
        consumer: &mut dyn ChannelReadReceiver,
    ) -> Result<bool, TopologyReadError>;

    /// Decode the persisted channel before a status change, preserving invalid-row failures.
    async fn channel_exists(&self, id: i32) -> StorageResult<bool>;

    /// Deliver a complete selection. Only an absent detail returns false without a callback.
    async fn read_devices(
        &self,
        selection: DeviceRead,
        receiving: &InputRetention,
        consume: &mut dyn for<'rows> FnMut(&'rows dyn DeviceRows),
    ) -> Result<bool, TopologyReadError>;

    /// Deliver a complete selection. Only an absent detail returns false without a callback.
    async fn read_points(
        &self,
        selection: PointRead,
        receiving: &InputRetention,
        consume: &mut dyn for<'rows> FnMut(&'rows dyn PointRows),
    ) -> Result<bool, TopologyReadError>;

    /// Decode the persisted device before a status change, preserving invalid-row failures.
    async fn device_exists(&self, id: i32) -> StorageResult<bool>;

    /// Select exactly the device IDs affected by clearing a channel.
    async fn device_ids(
        &self,
        channel: i32,
        receiving: &InputRetention,
    ) -> Result<RequestInput<Vec<i32>>, TopologyReadError>;

    /// Select exactly the point IDs affected by clearing a device.
    async fn point_ids(
        &self,
        device: i32,
        receiving: &InputRetention,
    ) -> Result<RequestInput<Vec<i32>>, TopologyReadError>;
}
