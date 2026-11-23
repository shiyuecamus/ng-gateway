use opcua_core_namespace::namespace::CoreNamespace;
use opcua_types::admission::{DecodeScope, Decoded};
use opcua_types::{
    admission::cloning::AdmittedClone, array::Array, EncodingResult, Error, LocalizedText, UAString,
};
use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use chrono::Offset;

use crate::{
    diagnostics::namespace::NamespaceMetadata,
    load_method_args,
    node_manager::{
        access::read_node_value, MethodCall, MonitoredItemRef, MonitoredItemUpdateRef,
        ParsedReadValueId, RequestContext, ServerContext, SyncSampler,
    },
    subscriptions::CreateMonitoredItem,
    ServerCapabilities, ServerStatusWrapper,
};
use opcua_core::{sync::RwLock, trace_lock};
use opcua_nodes::address_space::AddressSpace;
use opcua_types::extension_object::ExtensionObject;
use opcua_types::{
    DataValue, DateTime, IdType, Identifier, MethodId, MonitoringMode, NodeId, ObjectId,
    ReferenceTypeId, StatusCode, TimeZoneDataType, TimestampsToReturn, VariableId, Variant,
    VariantScalarTypeId, VariantTypeId,
};

use super::{InMemoryNodeManager, InMemoryNodeManagerImpl, InMemoryNodeManagerImplBuilder};

/// Node manager impl for the core namespace.
pub struct CoreNodeManagerImpl {
    sampler: SyncSampler,
    status: opcua_types::admission::shared::SharedDecoded<ServerStatusWrapper>,
}

/// Node manager for the core namespace.
pub type CoreNodeManager = InMemoryNodeManager<CoreNodeManagerImpl>;

/// Builder for the [CoreNodeManager].
pub struct CoreNodeManagerBuilder;

impl InMemoryNodeManagerImplBuilder for CoreNodeManagerBuilder {
    type Impl = CoreNodeManagerImpl;

    fn build(
        self,
        context: ServerContext,
        address_space: &mut AddressSpace,
    ) -> EncodingResult<Self::Impl> {
        {
            let mut type_tree = context.type_tree.write();
            address_space.import_node_set(&CoreNamespace, type_tree.namespaces_mut())?;
        }

        CoreNodeManagerImpl::new(context.status.clone())
    }
}

/*
The core node manager serves as an example for how you can create a simple
node manager based on the in-memory node manager.

In this case the data is largely static, so all we need to really
implement is Read, leaving the responsibility for notifying any subscriptions
of changes to these to the one doing the modifying.
*/

#[async_trait]
impl InMemoryNodeManagerImpl for CoreNodeManagerImpl {
    async fn shutdown(&self) -> opcua_types::EncodingResult<()> {
        self.sampler.shutdown().await
    }

    async fn init(
        &self,
        address_space: &mut AddressSpace,
        context: ServerContext,
    ) -> opcua_types::EncodingResult<()> {
        self.add_aggregates(address_space, &context.info.capabilities)?;
        let configured = context
            .info
            .config
            .limits
            .subscriptions
            .min_sampling_interval_ms;
        if !configured.is_finite() || configured < 0.0 {
            return Err(opcua_types::Error::new(
                StatusCode::BadOutOfRange,
                "Sampling minimum must be finite and nonnegative",
            ));
        }
        let period = if configured == 0.0 {
            Duration::from_millis(100)
        } else {
            Duration::try_from_secs_f64(configured / 1000.0).map_err(|_| {
                opcua_types::Error::new(
                    StatusCode::BadOutOfRange,
                    "Sampling cadence exceeds the duration domain",
                )
            })?
        };
        self.sampler
            .run(period, Arc::clone(&context.subscriptions))?;
        Ok(())
    }

    /// Publish the standard namespace through its actual admitted row and field owners.
    fn namespaces(
        &self,
        budget: &ng_gateway_runtime::admission::ByteBudget,
    ) -> opcua_types::EncodingResult<
        opcua_types::admission::buffer::StagedVec<
            opcua_types::admission::Decoded<NamespaceMetadata>,
        >,
    > {
        let mut values =
            opcua_types::admission::buffer::StagedVec::new(&DecodeScope::new(budget), 1)?;
        values.push_with(|| {
            let scope = DecodeScope::new(budget);
            let mut kinds = scope.vector::<IdType>(1)?;
            kinds.push(IdType::Numeric);
            let value = NamespaceMetadata {
                is_namespace_subset: Some(false),
                namespace_uri: String::from(UAString::copy_from(
                    "http://opcfoundation.org/UA/",
                    &scope,
                )?),
                static_node_id_types: Some(kinds),
                namespace_index: 0,
                ..Default::default()
            };
            Ok(scope.finish(value))
        })?;
        Ok(values)
    }

    fn name(&self) -> &str {
        "core"
    }

    async fn read_values(
        &self,
        context: &RequestContext,
        address_space: &RwLock<AddressSpace>,
        nodes: &[&ParsedReadValueId],
        max_age: f64,
        timestamps_to_return: TimestampsToReturn,
    ) -> EncodingResult<Decoded<Vec<Decoded<DataValue>>>> {
        let address_space = address_space.read();
        let scope = DecodeScope::new(&context.info.allocation_budget);
        let mut values = scope.vector::<Decoded<DataValue>>(nodes.len())?;
        for node in nodes {
            values.push(self.read_node_value(
                context,
                &address_space,
                node,
                max_age,
                timestamps_to_return,
            )?);
        }
        Ok(scope.finish(values))
    }

    async fn call(
        &self,
        context: &RequestContext,
        _address_space: &RwLock<AddressSpace>,
        methods_to_call: &mut [&mut &mut MethodCall<'_>],
    ) -> Result<(), StatusCode> {
        for method in methods_to_call {
            if let Err(e) = self.call_builtin_method(method, context) {
                method.set_status(e);
            }
        }
        Ok(())
    }

    async fn create_value_monitored_items(
        &self,
        context: &RequestContext,
        address_space: &RwLock<AddressSpace>,
        items: &mut [&mut &mut CreateMonitoredItem],
    ) {
        let address_space = address_space.read();
        for node in items {
            let source = match node.source_read() {
                Ok(source) => source,
                Err(error) => {
                    node.set_status(error.status());
                    continue;
                }
            };
            let value = self.read_node_value(
                context,
                &address_space,
                &source,
                0.0,
                node.timestamps_to_return(),
            );
            let value = match value {
                Ok(value) => value,
                Err(error) => {
                    node.set_status(error.status());
                    continue;
                }
            };
            if value.status() == StatusCode::BadUserAccessDenied {
                node.set_status(StatusCode::BadUserAccessDenied);
                continue;
            }
            if value.status() != StatusCode::BadAttributeIdInvalid {
                if let Err(error) = node.set_initial_source_value(value) {
                    node.set_status(error.status());
                    continue;
                }
            }
            node.set_status(StatusCode::Good);

            if let Some(var_id) = self.status.get_managed_id(&node.item_to_monitor().node_id) {
                let period = match node.sampling_period() {
                    Ok(period) => period,
                    Err(error) => {
                        node.set_status(error.status());
                        continue;
                    }
                };
                if let Err(error) = self.status.subscribe_to_component(
                    var_id,
                    node.monitoring_mode(),
                    node.handle(),
                    period,
                ) {
                    node.set_status(error.status());
                }
            } else if self.is_internal_sampled(&node.item_to_monitor().node_id, context) {
                if let Err(e) = self.add_internal_sampler(node, context) {
                    node.set_status(e);
                }
            }
        }
    }

    async fn set_monitoring_mode(
        &self,
        _context: &RequestContext,
        mode: MonitoringMode,
        items: &[&MonitoredItemRef],
    ) {
        for item in items {
            if self.status.get_managed_id(item.node_id()).is_some() {
                self.status.sampler().set_sampler_mode(
                    item.node_id(),
                    item.attribute(),
                    item.handle(),
                    mode,
                );
            } else {
                self.sampler.set_sampler_mode(
                    item.node_id(),
                    item.attribute(),
                    item.handle(),
                    mode,
                );
            }
        }
    }

    async fn modify_monitored_items(
        &self,
        _context: &RequestContext,
        items: &[&MonitoredItemUpdateRef],
    ) {
        for item in items {
            if self.status.get_managed_id(item.node_id()).is_some() {
                self.status.sampler().update_sampler(
                    item.node_id(),
                    item.attribute(),
                    item.handle(),
                    item.sampling_period,
                );
            } else {
                self.sampler.update_sampler(
                    item.node_id(),
                    item.attribute(),
                    item.handle(),
                    item.sampling_period,
                );
            }
        }
    }

    async fn delete_monitored_items(&self, _context: &RequestContext, items: &[&MonitoredItemRef]) {
        for item in items {
            if self.status.get_managed_id(item.node_id()).is_some() {
                self.status.sampler().remove_sampler(
                    item.node_id(),
                    item.attribute(),
                    item.handle(),
                );
            } else {
                self.sampler
                    .remove_sampler(item.node_id(), item.attribute(), item.handle());
            }
        }
    }
}

impl CoreNodeManagerImpl {
    pub(super) fn new(
        status: opcua_types::admission::shared::SharedDecoded<ServerStatusWrapper>,
    ) -> EncodingResult<Self> {
        Ok(Self {
            sampler: SyncSampler::new(status.allocation_budget())?,
            status,
        })
    }

    fn read_node_value(
        &self,
        context: &RequestContext,
        address_space: &AddressSpace,
        node_to_read: &ParsedReadValueId,
        max_age: f64,
        timestamps_to_return: TimestampsToReturn,
    ) -> EncodingResult<Decoded<DataValue>> {
        let node = match crate::node_manager::access::readable_node(
            address_space,
            context,
            node_to_read,
        ) {
            Ok(node) => node,
            Err(status) => {
                return Ok(
                    DecodeScope::new(&context.info.allocation_budget).finish(DataValue {
                        status: Some(status),
                        ..Default::default()
                    }),
                )
            }
        };
        let Some(value) = self.read_server_value(context, node_to_read)? else {
            return read_node_value(node, context, node_to_read, max_age, timestamps_to_return);
        };
        let value = if node_to_read.index_range.is_none() {
            value
        } else {
            value
                .as_ref()
                .select(
                    &node_to_read.index_range,
                    TimestampsToReturn::Both,
                    &context.info.allocation_budget,
                )
                .map_err(|status| {
                    Error::new(status, "Cannot select an admitted Core source range")
                })?
        };
        Ok(value.map(|mut value| {
            if !matches!(
                timestamps_to_return,
                TimestampsToReturn::Source | TimestampsToReturn::Both
            ) {
                value.source_timestamp = None;
                value.source_picoseconds = None;
            }
            if !matches!(
                timestamps_to_return,
                TimestampsToReturn::Server | TimestampsToReturn::Both
            ) {
                value.server_timestamp = None;
                value.server_picoseconds = None;
            }
            value
        }))
    }

    fn get_variable_id(&self, node: &NodeId) -> Option<VariableId> {
        if node.namespace != 0 {
            return None;
        }
        let Identifier::Numeric(identifier) = node.identifier else {
            return None;
        };
        VariableId::try_from(identifier).ok()
    }

    fn is_internal_sampled(&self, node: &NodeId, context: &RequestContext) -> bool {
        let Some(variable_id) = self.get_variable_id(node) else {
            return false;
        };

        context.info.diagnostics.is_mapped(variable_id)
    }

    fn add_internal_sampler(
        &self,
        monitored_item: &mut CreateMonitoredItem,
        context: &RequestContext,
    ) -> Result<(), StatusCode> {
        let Some(var_id) = self.get_variable_id(&monitored_item.item_to_monitor().node_id) else {
            return Err(StatusCode::BadNodeIdUnknown);
        };

        if context.info.diagnostics.is_mapped(var_id) {
            let info = context.info.clone();
            self.sampler
                .add_sampler(
                    &monitored_item.item_to_monitor().node_id,
                    monitored_item.item_to_monitor().attribute_id,
                    move || match info
                        .diagnostics
                        .summary
                        .get(var_id, &info.allocation_budget)
                    {
                        Ok(value) => value,
                        Err(error) => {
                            Some(DecodeScope::new(&info.allocation_budget).finish(DataValue {
                                status: Some(error.status()),
                                server_timestamp: Some(DateTime::now()),
                                ..Default::default()
                            }))
                        }
                    },
                    monitored_item.monitoring_mode(),
                    monitored_item.handle(),
                    monitored_item.sampling_period().map_err(StatusCode::from)?,
                )
                .map_err(StatusCode::from)?;
            Ok(())
        } else {
            Err(StatusCode::BadNodeIdUnknown)
        }
    }

    fn read_server_value(
        &self,
        context: &RequestContext,
        node: &ParsedReadValueId,
    ) -> EncodingResult<Option<Decoded<DataValue>>> {
        let Some(var_id) = self.get_variable_id(&node.node_id) else {
            return Ok(None);
        };
        let scope = DecodeScope::new(&context.info.allocation_budget);

        let limits = &context.info.config.limits;
        let hist_cap = &context.info.capabilities.history;

        let v: Variant = match var_id {
            VariableId::ServerServerCapabilitiesMaxArrayLength => {
                u32::try_from(limits.max_array_length).map_err(|_| Error::new(StatusCode::BadOutOfRange, "Configured capability exceeds its advertised integer domain"))?.into()
            }
            VariableId::ServerServerCapabilitiesMaxBrowseContinuationPoints => {
                u16::try_from(limits.max_browse_continuation_points).map_err(|_| Error::new(StatusCode::BadOutOfRange, "Configured capability exceeds its advertised integer domain"))?.into()
            }
            VariableId::ServerServerCapabilitiesMaxByteStringLength => {
                u32::try_from(limits.max_byte_string_length).map_err(|_| Error::new(StatusCode::BadOutOfRange, "Configured capability exceeds its advertised integer domain"))?.into()
            }
            VariableId::ServerServerCapabilitiesMaxHistoryContinuationPoints => {
                u16::try_from(limits.max_history_continuation_points).map_err(|_| Error::new(StatusCode::BadOutOfRange, "Configured capability exceeds its advertised integer domain"))?.into()
            }
            VariableId::ServerServerCapabilitiesMaxQueryContinuationPoints => {
                u16::try_from(limits.max_query_continuation_points).map_err(|_| Error::new(StatusCode::BadOutOfRange, "Configured capability exceeds its advertised integer domain"))?.into()
            }
            VariableId::ServerServerCapabilitiesMaxStringLength => {
                u32::try_from(limits.max_string_length).map_err(|_| Error::new(StatusCode::BadOutOfRange, "Configured capability exceeds its advertised integer domain"))?.into()
            }
            VariableId::ServerServerCapabilitiesMinSupportedSampleRate => {
                let interval = limits.subscriptions.min_sampling_interval_ms;
                if !interval.is_finite() || interval < 0.0 {
                    return Err(Error::new(StatusCode::BadOutOfRange, "Invalid advertised minimum sample interval"));
                }
                Variant::Double(interval)
            }
            VariableId::ServerServerCapabilitiesOperationLimitsMaxMonitoredItemsPerCall => {
                u32::try_from(limits.operational.max_monitored_items_per_call).map_err(|_| Error::new(StatusCode::BadOutOfRange, "Configured capability exceeds its advertised integer domain"))?.into()
            }
            VariableId::ServerServerCapabilitiesOperationLimitsMaxNodesPerBrowse => {
                u32::try_from(limits.operational.max_nodes_per_browse).map_err(|_| Error::new(StatusCode::BadOutOfRange, "Configured capability exceeds its advertised integer domain"))?.into()
            }
            VariableId::ServerServerCapabilitiesOperationLimitsMaxNodesPerHistoryReadData => {
                u32::try_from(limits.operational.max_nodes_per_history_read_data).map_err(|_| Error::new(StatusCode::BadOutOfRange, "Configured capability exceeds its advertised integer domain"))?.into()
            }
            VariableId::ServerServerCapabilitiesOperationLimitsMaxNodesPerHistoryReadEvents => {
                u32::try_from(limits.operational.max_nodes_per_history_read_events).map_err(|_| Error::new(StatusCode::BadOutOfRange, "Configured capability exceeds its advertised integer domain"))?.into()
            }
            VariableId::ServerServerCapabilitiesOperationLimitsMaxNodesPerHistoryUpdateData => {
                u32::try_from(limits.operational.max_nodes_per_history_update).map_err(|_| Error::new(StatusCode::BadOutOfRange, "Configured capability exceeds its advertised integer domain"))?.into()
            }
            VariableId::ServerServerCapabilitiesOperationLimitsMaxNodesPerHistoryUpdateEvents => {
                u32::try_from(limits.operational.max_nodes_per_history_update).map_err(|_| Error::new(StatusCode::BadOutOfRange, "Configured capability exceeds its advertised integer domain"))?.into()
            }
            VariableId::ServerServerCapabilitiesOperationLimitsMaxNodesPerMethodCall => {
                u32::try_from(limits.operational.max_nodes_per_method_call).map_err(|_| Error::new(StatusCode::BadOutOfRange, "Configured capability exceeds its advertised integer domain"))?.into()
            }
            VariableId::ServerServerCapabilitiesOperationLimitsMaxNodesPerNodeManagement => {
                u32::try_from(limits.operational.max_nodes_per_node_management).map_err(|_| Error::new(StatusCode::BadOutOfRange, "Configured capability exceeds its advertised integer domain"))?.into()
            }
            VariableId::ServerServerCapabilitiesOperationLimitsMaxNodesPerRead => {
                u32::try_from(limits.operational.max_nodes_per_read).map_err(|_| Error::new(StatusCode::BadOutOfRange, "Configured capability exceeds its advertised integer domain"))?.into()
            }
            VariableId::ServerServerCapabilitiesOperationLimitsMaxNodesPerRegisterNodes => {
                u32::try_from(limits.operational.max_nodes_per_register_nodes).map_err(|_| Error::new(StatusCode::BadOutOfRange, "Configured capability exceeds its advertised integer domain"))?.into()
            }
            VariableId::ServerServerCapabilitiesOperationLimitsMaxNodesPerTranslateBrowsePathsToNodeIds => {
                u32::try_from(limits.operational.max_nodes_per_translate_browse_paths_to_node_ids).map_err(|_| Error::new(StatusCode::BadOutOfRange, "Configured capability exceeds its advertised integer domain"))?.into()
            }
            VariableId::ServerServerCapabilitiesOperationLimitsMaxNodesPerWrite => {
                u32::try_from(limits.operational.max_nodes_per_write).map_err(|_| Error::new(StatusCode::BadOutOfRange, "Configured capability exceeds its advertised integer domain"))?.into()
            }
            VariableId::ServerServerCapabilitiesServerProfileArray => {
                scope.reserve_array::<Array>(1)?;
                let mut profiles = scope.vector::<UAString>(context.info.capabilities.profiles.len())?;
                for profile in &context.info.capabilities.profiles {
                    profiles.push(UAString::copy_from(profile, &scope)?);
                }
                Variant::Array(Box::new(Array::from(profiles)))
            }

            // History capabilities
            VariableId::HistoryServerCapabilitiesAccessHistoryDataCapability => {
                hist_cap.access_history_data.into()
            }
            VariableId::HistoryServerCapabilitiesAccessHistoryEventsCapability => {
                hist_cap.access_history_events.into()
            }
            VariableId::HistoryServerCapabilitiesDeleteAtTimeCapability => {
                hist_cap.delete_at_time.into()
            }
            VariableId::HistoryServerCapabilitiesDeleteEventCapability => {
                hist_cap.delete_event.into()
            }
            VariableId::HistoryServerCapabilitiesDeleteRawCapability => {
                hist_cap.delete_raw.into()
            }
            VariableId::HistoryServerCapabilitiesInsertAnnotationCapability => {
                hist_cap.insert_annotation.into()
            }
            VariableId::HistoryServerCapabilitiesInsertDataCapability => {
                hist_cap.insert_data.into()
            }
            VariableId::HistoryServerCapabilitiesInsertEventCapability => {
                hist_cap.insert_event.into()
            }
            VariableId::HistoryServerCapabilitiesMaxReturnDataValues => {
                hist_cap.max_return_data_values.into()
            }
            VariableId::HistoryServerCapabilitiesMaxReturnEventValues => {
                hist_cap.max_return_event_values.into()
            }
            VariableId::HistoryServerCapabilitiesReplaceDataCapability => {
                hist_cap.replace_data.into()
            }
            VariableId::HistoryServerCapabilitiesReplaceEventCapability => {
                hist_cap.replace_event.into()
            }
            VariableId::HistoryServerCapabilitiesServerTimestampSupported => {
                hist_cap.server_timestamp_supported.into()
            }
            VariableId::HistoryServerCapabilitiesUpdateDataCapability => {
                hist_cap.update_data.into()
            }
            VariableId::HistoryServerCapabilitiesUpdateEventCapability => {
                hist_cap.update_event.into()
            }

            // Misc server status
            VariableId::ServerServiceLevel => {
                context.info.service_level.load(std::sync::atomic::Ordering::Relaxed).into()
            }
            VariableId::ServerLocalTime => {
                let offset = chrono::Local::now().offset().fix().local_minus_utc() / 60;
                ExtensionObject::build(DecodeScope::new(&context.info.allocation_budget), |_| Ok(TimeZoneDataType {
                    offset: i16::try_from(offset).map_err(|_| Error::new(StatusCode::BadOutOfRange, "Local time-zone offset exceeds Int16 minutes"))?,
                    // TODO: Figure out how to set this. Chrono does not provide a way to
                    // tell whether daylight savings is in effect for the local time zone.
                    daylight_saving_in_offset: false,
                }))?.into()
            }

            // ServerStatus
            VariableId::ServerServerStatus => {
                return self.status.source.sample(var_id);
            }
            VariableId::ServerServerStatusBuildInfo => {
                ExtensionObject::build(DecodeScope::new(&context.info.allocation_budget), |body_scope|
                    self.status.build_info(|info| info.try_clone(body_scope)))?.into()
            }
            VariableId::ServerServerStatusBuildInfoBuildDate => {
                scope.reserve_array::<DateTime>(1)?;
                Variant::DateTime(Box::new(self.status.build_info(|info| info.build_date)))
            }
            VariableId::ServerServerStatusBuildInfoBuildNumber => {
                self.status.build_info(|info| info.build_number.try_clone(&scope))?.into()
            }
            VariableId::ServerServerStatusBuildInfoManufacturerName => {
                self.status.build_info(|info| info.manufacturer_name.try_clone(&scope))?.into()
            }
            VariableId::ServerServerStatusBuildInfoProductName => {
                self.status.build_info(|info| info.product_name.try_clone(&scope))?.into()
            }
            VariableId::ServerServerStatusBuildInfoProductUri => {
                self.status.build_info(|info| info.product_uri.try_clone(&scope))?.into()
            }
            VariableId::ServerServerStatusBuildInfoSoftwareVersion => {
                self.status.build_info(|info| info.software_version.try_clone(&scope))?.into()
            }
            VariableId::ServerServerStatusCurrentTime => {
                return self.status.source.sample(var_id);
            }
            VariableId::ServerServerStatusSecondsTillShutdown => {
                match self.status.seconds_till_shutdown()? {
                    Some(x) => x.into(),
                    None => Variant::Empty
                }
            }
            VariableId::ServerServerStatusShutdownReason => {
                match self.status.shutdown_reason(&scope)? {
                    Some(reason) => { scope.reserve_array::<LocalizedText>(1)?; Variant::LocalizedText(Box::new(reason)) }
                    None => Variant::Empty,
                }
            }
            VariableId::ServerServerStatusStartTime => {
                scope.reserve_array::<DateTime>(1)?;
                Variant::DateTime(Box::new(self.status.start_time()))
            }
            VariableId::ServerServerStatusState => {
                (self.status.state() as i32).into()
            }

            VariableId::ServerServerArray => {
                // Publish the configured identity through the original output allocation owner.
                let servers = &context.info.servers;
                if servers.len() > limits.max_array_length {
                    return Err(Error::new(StatusCode::BadEncodingLimitsExceeded,
                        "ServerArray exceeds configured array limit"));
                }
                scope.reserve_array::<Array>(1)?;
                let mut values = scope.vector::<UAString>(servers.len())?;
                for uri in servers {
                    if uri.len() > limits.max_string_length {
                        return Err(Error::new(StatusCode::BadEncodingLimitsExceeded,
                            "ServerArray URI exceeds configured string limit"));
                    }
                    values.push(UAString::copy_from(uri, &scope)?);
                }
                Variant::Array(Box::new(Array::from(values)))
            }

            VariableId::ServerNamespaceArray => {
                if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(context.namespaces.allocation_budget(), &context.info.allocation_budget) {
                    return Err(Error::new(StatusCode::BadInvalidArgument, "Request namespace snapshot belongs to another byte domain"));
                }
                let count = context.namespaces.iter().map(|(_, index)| usize::from(index)).max().unwrap_or(0) + 1;
                scope.reserve_array::<Array>(1)?;
                let mut values = scope.vector::<UAString>(count)?;
                values.resize_with(count, || UAString::from(""));
                for (uri, index) in context.namespaces.iter() {
                    values[usize::from(index)] = UAString::copy_from(uri, &scope)?;
                }
                Variant::Array(Box::new(Array::from(values)))
            }

            r if context.info.diagnostics.is_mapped(r) => {
                let perms = context.info.authenticator.core_permissions(&context.token);
                if !perms.read_diagnostics {
                    return Ok(Some(scope.finish(DataValue { status: Some(StatusCode::BadUserAccessDenied),
                        server_timestamp: Some(DateTime::now()), ..Default::default() })));
                } else {
                    return context.info.diagnostics.summary.get(r, &context.info.allocation_budget);
                }
            }

            _ => return Ok(None),

        };

        // Configuration facts without a recorded source-change event have no source timestamp.
        // Accuracy is established at this read, independently of source provenance and server boot.
        Ok(Some(scope.finish(DataValue {
            value: Some(v),
            status: Some(StatusCode::Good),
            source_timestamp: None,
            server_timestamp: Some(DateTime::now()),
            ..Default::default()
        })))
    }

    fn add_aggregates(
        &self,
        address_space: &mut AddressSpace,
        capabilities: &ServerCapabilities,
    ) -> EncodingResult<()> {
        for aggregate in &capabilities.history.aggregates {
            address_space.insert_reference(
                &ObjectId::HistoryServerCapabilitiesAggregateFunctions.into(),
                aggregate,
                &NodeId::from(ReferenceTypeId::Organizes),
            )?;
        }
        Ok(())
    }

    fn call_builtin_method(
        &self,
        call: &mut MethodCall<'_>,
        context: &RequestContext,
    ) -> Result<(), StatusCode> {
        let Ok(id) = call.method_id().as_method_id() else {
            return Ok(());
        };

        match id {
            MethodId::ServerGetMonitoredItems => {
                let id = load_method_args!(call, UInt32)?;
                let subs = context
                    .subscriptions
                    .get_session_subscriptions(context.session_id)
                    .ok_or(StatusCode::BadSessionIdInvalid)?;
                let subs = trace_lock!(subs);
                let sub = subs.get(id).ok_or(StatusCode::BadSubscriptionIdInvalid)?;
                let count = sub.items().count();
                if count > context.info.config.limits.max_array_length {
                    return Err(StatusCode::BadEncodingLimitsExceeded);
                }
                let scope = DecodeScope::new(call.allocation_budget());
                let mut ids = scope.vector::<u32>(count).map_err(StatusCode::from)?;
                let mut handles = scope.vector::<u32>(count).map_err(StatusCode::from)?;
                for item in sub.items() {
                    ids.push(item.id());
                    handles.push(item.client_handle());
                }
                scope.reserve_array::<Array>(2).map_err(StatusCode::from)?;
                let mut outputs = scope.vector::<Variant>(2).map_err(StatusCode::from)?;
                outputs.push(Variant::Array(Box::new(Array::from(ids))));
                outputs.push(Variant::Array(Box::new(Array::from(handles))));
                call.set_outputs(scope.finish(outputs))
                    .map_err(StatusCode::from)?;
                call.set_status(StatusCode::Good);
            }
            MethodId::ServerResendData => {
                let id = load_method_args!(call, UInt32)?;
                let subs = context
                    .subscriptions
                    .get_session_subscriptions(context.session_id)
                    .ok_or(StatusCode::BadSessionIdInvalid)?;
                let mut subs = trace_lock!(subs);
                let sub = subs
                    .get_mut(id)
                    .ok_or(StatusCode::BadSubscriptionIdInvalid)?;
                sub.set_resend_data();
                call.set_status(StatusCode::Good);
            }
            _ => return Err(StatusCode::BadNotSupported),
        }
        Ok(())
    }
}

#[cfg(test)]
mod server_array_contract_tests {
    use super::*;
    use crate::{
        authenticator::UserToken, identity_token::IdentityToken, session::instance::Session,
        ServerBuilder,
    };
    use opcua_types::{AttributeId, ByteString, MessageSecurityMode};
    use std::time::{SystemTime, UNIX_EPOCH};

    /// The actual core read route must publish the configured application URI in its original domain.
    #[tokio::test]
    async fn server_array_core_read_is_typed_admitted_and_recovers_after_refusal(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let directory =
            std::env::temp_dir().join(format!("ng-server-array-{}-{stamp}", std::process::id()));
        let (server, handle) = ServerBuilder::new_anonymous(
            "ServerArray current read",
            ng_gateway_runtime::admission::ByteBudget::try_new(
                ng_gateway_runtime::admission::ByteBudget::control_bytes()
                    .expect("test root layout")
                    .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("server fixture root admission"),
        )
        .application_uri("urn:ng:server-array:current")
        .pki_dir(&directory)
        .create_sample_keypair(false)
        .build()
        .map_err(std::io::Error::other)?;
        let info = Arc::clone(handle.info());
        let budget = info.allocation_budget.clone();
        let namespaces = info.type_tree.read().namespaces().clone();
        let session = Arc::new(RwLock::new(
            Session::create(
                &info,
                opcua_types::session::SessionAuthenticationToken::new(
                    &NodeId::new(0, 127u32),
                    &info.allocation_budget,
                )
                .expect("fixture credential uses the original domain"),
                7,
                60_000,
                65_536,
                65_536,
                &info.base_endpoint().into(),
                opcua_crypto::SecurityPolicy::None,
                IdentityToken::ImplicitAnonymous,
                None,
                &ByteString::null(),
                &"ServerArray read".into(),
                &Default::default(),
                MessageSecurityMode::None,
            )
            .expect("fixture original domain admits retained Session description"),
        ));
        let operation_received_at = std::time::Instant::now();
        let context = RequestContext {
            current_node_manager_index: 0,
            namespaces,
            operation_received_at: Some(operation_received_at),
            operation_deadline: Some(operation_received_at + Duration::from_secs(1)),
            session,
            session_id: 7,
            authenticator: Arc::clone(&info.authenticator),
            token: UserToken::new("anonymous", &info.allocation_budget)?,
            type_tree: Arc::clone(&info.type_tree),
            type_tree_getter: Arc::clone(&info.type_tree_getter),
            subscriptions: Arc::clone(handle.subscriptions()),
            info: Arc::clone(&info),
        };
        let manager = CoreNodeManagerImpl::new(handle.status.clone())?;
        let descriptor = ParsedReadValueId {
            node_id: VariableId::ServerServerArray.into(),
            attribute_id: AttributeId::Value,
            ..Default::default()
        };
        let baseline = budget.used_bytes();
        let value = manager
            .read_server_value(&context, &descriptor)?
            .ok_or("ServerArray is missing from the actual dynamic core read route")?;
        assert_eq!(value.status, Some(StatusCode::Good));
        assert_eq!(
            value.value.as_ref(),
            Some(&Variant::from(vec![UAString::from(
                "urn:ng:server-array:current"
            )]))
        );
        assert_eq!(value.source_timestamp, None);
        assert!(value.server_timestamp.is_some());
        assert!(ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            value.allocation_budget(),
            &budget
        ));
        assert!(budget.used_bytes() > baseline);
        drop(value);
        assert_eq!(budget.used_bytes(), baseline);
        let blocker = budget
            .reserve(budget.limit() - baseline)
            .ok_or("cannot fill original test domain")?;
        let error = manager
            .read_server_value(&context, &descriptor)
            .expect_err("full domain must refuse the actual returned array before allocation");
        assert_eq!(error.status(), StatusCode::BadEncodingLimitsExceeded);
        drop(blocker);
        assert_eq!(budget.used_bytes(), baseline);
        let value = manager
            .read_server_value(&context, &descriptor)?
            .ok_or("ServerArray did not recover after original-domain refusal")?;
        assert!(value.value.is_some());
        drop(value);
        assert_eq!(budget.used_bytes(), baseline);
        drop(manager);
        drop(context);
        drop(info);
        drop(handle);
        drop(server);
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        std::fs::remove_dir_all(directory)?;
        Ok(())
    }
    /// Even an empty real subscription needs admitted method output arrays and result storage.
    #[tokio::test]
    async fn builtin_get_monitored_items_refuses_full_original_domain_and_recovers(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "ng-method-output-budget-{}-{stamp}",
            std::process::id()
        ));
        let (server, handle) = ServerBuilder::new_anonymous(
            "method output original domain",
            ng_gateway_runtime::admission::ByteBudget::try_new(
                ng_gateway_runtime::admission::ByteBudget::control_bytes()
                    .expect("test root layout")
                    .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("server fixture root admission"),
        )
        .application_uri("urn:ng:method-output-budget")
        .pki_dir(&directory)
        .create_sample_keypair(false)
        .build()
        .map_err(std::io::Error::other)?;
        let info = Arc::clone(handle.info());
        let budget = info.allocation_budget.clone();
        let session = Arc::new(RwLock::new(
            Session::create(
                &info,
                opcua_types::session::SessionAuthenticationToken::new(
                    &NodeId::new(0, 127u32),
                    &info.allocation_budget,
                )
                .expect("fixture credential uses the original domain"),
                7,
                60_000,
                65_536,
                65_536,
                &info.base_endpoint().into(),
                opcua_crypto::SecurityPolicy::None,
                IdentityToken::ImplicitAnonymous,
                None,
                &ByteString::null(),
                &"method output test".into(),
                &Default::default(),
                MessageSecurityMode::None,
            )
            .expect("fixture original domain admits retained Session description"),
        ));
        let namespaces = info.type_tree.read().namespaces().clone();
        session.write().activate(
            opcua_types::admission::Decoded::cloned(
                &None,
                opcua_types::admission::DecodeScope::new(namespaces.allocation_budget()),
            )?,
            opcua_types::admission::Decoded::cloned(
                &ByteString::null(),
                opcua_types::admission::DecodeScope::new(namespaces.allocation_budget()),
            )?,
            namespaces,
            7,
            IdentityToken::ImplicitAnonymous,
            UserToken::new(crate::ANONYMOUS_USER_TOKEN_ID, &budget)?,
        )?;
        let operation_received_at = std::time::Instant::now();
        let context = RequestContext {
            current_node_manager_index: 0,
            namespaces: info.type_tree.read().namespaces().clone(),
            operation_received_at: Some(operation_received_at),
            operation_deadline: Some(operation_received_at + Duration::from_secs(30)),
            session,
            session_id: 7,
            authenticator: Arc::clone(&info.authenticator),
            token: UserToken::new(crate::ANONYMOUS_USER_TOKEN_ID, &budget)?,
            type_tree: Arc::clone(&info.type_tree),
            type_tree_getter: Arc::clone(&info.type_tree_getter),
            subscriptions: Arc::clone(handle.subscriptions()),
            info: Arc::clone(&info),
        };
        let subscription = context
            .subscriptions
            .create_subscription(
                7,
                &opcua_types::CreateSubscriptionRequest {
                    requested_publishing_interval: 100.0,
                    requested_lifetime_count: 100,
                    requested_max_keep_alive_count: 10,
                    publishing_enabled: true,
                    ..Default::default()
                },
                &context,
            )
            .map_err(|status| Error::new(status, "Cannot prepare actual method subscription"))?;
        let manager = CoreNodeManagerImpl::new(handle.status.clone())?;
        let request = opcua_types::CallMethodRequest {
            object_id: ObjectId::Server.into(),
            method_id: MethodId::ServerGetMonitoredItems.into(),
            input_arguments: Some(vec![Variant::UInt32(subscription.subscription_id)]),
        };
        let mut call = MethodCall::new(&request, opcua_types::DiagnosticBits::empty(), &budget);
        let before = budget.used_bytes();
        let blocker = budget
            .reserve(budget.limit() - before)
            .ok_or("cannot fill original builtin method domain")?;
        let refusal = manager.call_builtin_method(&mut call, &context).err();
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(blocker);
        manager
            .call_builtin_method(&mut call, &context)
            .map_err(|status| {
                Error::new(status, "Actual method did not recover after quota release")
            })?;
        let charged = budget.used_bytes() > before;
        let status = call.status();
        drop(call);
        assert_eq!(budget.used_bytes(), before);
        drop(manager);
        drop(context);
        drop(info);
        drop(handle);
        drop(server);
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        std::fs::remove_dir_all(directory)?;
        assert_eq!(
            refusal,
            Some(StatusCode::BadEncodingLimitsExceeded),
            "actual builtin method retained unadmitted output while its original domain was full"
        );
        assert!(
            charged,
            "actual builtin method output bypassed original-domain allocation ownership"
        );
        assert_eq!(status, StatusCode::Good);
        Ok(())
    }
    /// Build a real session whose active/closed transitions exercise subscription identity admission.
    struct SubscriptionAuthorityFixture {
        server: crate::Server,
        handle: crate::ServerHandle,
        context: RequestContext,
        directory: std::path::PathBuf,
    }

    impl SubscriptionAuthorityFixture {
        fn new() -> Result<Self, Box<dyn std::error::Error>> {
            let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
            let directory = std::env::temp_dir().join(format!(
                "ng-subscription-authority-{}-{stamp}",
                std::process::id()
            ));
            let (server, handle) = ServerBuilder::new_anonymous(
                "subscription authority",
                ng_gateway_runtime::admission::ByteBudget::try_new(
                    ng_gateway_runtime::admission::ByteBudget::control_bytes()
                        .expect("test root layout")
                        .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                        .expect("test quota total"),
                )
                .expect("server fixture root admission"),
            )
            .application_uri("urn:ng:subscription-authority")
            .pki_dir(&directory)
            .create_sample_keypair(false)
            .build()
            .map_err(std::io::Error::other)?;
            let info = Arc::clone(handle.info());
            let session = Arc::new(RwLock::new(
                Session::create(
                    &info,
                    opcua_types::session::SessionAuthenticationToken::new(
                        &NodeId::new(0, 127u32),
                        &info.allocation_budget,
                    )
                    .expect("fixture credential uses the original domain"),
                    7,
                    60_000,
                    65_536,
                    65_536,
                    &info.base_endpoint().into(),
                    opcua_crypto::SecurityPolicy::None,
                    IdentityToken::ImplicitAnonymous,
                    None,
                    &ByteString::null(),
                    &"subscription authority".into(),
                    &Default::default(),
                    MessageSecurityMode::None,
                )
                .expect("fixture original domain admits retained Session description"),
            ));
            let namespaces = info.type_tree.read().namespaces().clone();
            let operation_received_at = std::time::Instant::now();
            let context = RequestContext {
                current_node_manager_index: 0,
                namespaces,
                operation_received_at: Some(operation_received_at),
                operation_deadline: Some(operation_received_at + Duration::from_secs(30)),
                session,
                session_id: 7,
                authenticator: Arc::clone(&info.authenticator),
                token: UserToken::new(crate::ANONYMOUS_USER_TOKEN_ID, &info.allocation_budget)?,
                type_tree: Arc::clone(&info.type_tree),
                type_tree_getter: Arc::clone(&info.type_tree_getter),
                subscriptions: Arc::clone(handle.subscriptions()),
                info,
            };
            Ok(Self {
                server,
                handle,
                context,
                directory,
            })
        }

        /// No listener is started; constructor and request owners must retire synchronously.
        fn dispose(self) -> Result<(), Box<dyn std::error::Error>> {
            let Self {
                server,
                handle,
                context,
                directory,
            } = self;
            let budget = context.info.allocation_budget.clone();
            drop(context);
            drop(handle);
            drop(server);
            assert_eq!(
                budget.used_bytes(),
                ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
            );
            std::fs::remove_dir_all(directory)?;
            Ok(())
        }
    }

    /// A real inactive session is refused before subscription identity or cache publication.
    #[tokio::test]
    async fn subscription_creation_refuses_inactive_session_without_identity_panic_or_publication(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let fixture = SubscriptionAuthorityFixture::new()?;
        let result = fixture.context.subscriptions.create_subscription(
            7,
            &opcua_types::CreateSubscriptionRequest {
                requested_publishing_interval: 100.0,
                requested_lifetime_count: 100,
                requested_max_keep_alive_count: 10,
                publishing_enabled: true,
                ..Default::default()
            },
            &fixture.context,
        );
        let status = result.err();
        let published = fixture
            .context
            .subscriptions
            .get_session_subscriptions(7)
            .is_some();
        fixture.dispose()?;
        assert_eq!(status, Some(StatusCode::BadSessionNotActivated));
        assert!(
            !published,
            "inactive session published subscription ownership"
        );
        Ok(())
    }

    /// A closed session cannot acquire a transfer target merely because its old user token remains.
    #[tokio::test]
    async fn subscription_transfer_refuses_closed_session_before_target_publication(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let fixture = SubscriptionAuthorityFixture::new()?;
        let namespaces = fixture.context.namespaces.clone();
        let retired = {
            let mut session = fixture.context.session.write();
            session.activate(
                opcua_types::admission::Decoded::cloned(
                    &None,
                    opcua_types::admission::DecodeScope::new(namespaces.allocation_budget()),
                )?,
                opcua_types::admission::Decoded::cloned(
                    &ByteString::null(),
                    opcua_types::admission::DecodeScope::new(namespaces.allocation_budget()),
                )?,
                namespaces,
                7,
                IdentityToken::ImplicitAnonymous,
                fixture.context.token.clone(),
            )?;
            session.close()
        };
        retired.retire();
        let result = fixture.context.subscriptions.transfer(
            &opcua_types::TransferSubscriptionsRequest {
                subscription_ids: Some(vec![99]),
                send_initial_values: false,
                ..Default::default()
            },
            &fixture.context,
        );
        let status = result.err().map(|error| error.status());
        let published = fixture
            .context
            .subscriptions
            .get_session_subscriptions(7)
            .is_some();
        fixture.dispose()?;
        assert_eq!(status, Some(StatusCode::BadSessionClosed));
        assert!(!published, "closed session published a transfer target");
        Ok(())
    }

    /// An independently linked C client exercises the current native method service and response owner.
    #[tokio::test]
    #[ignore = "Requires the freshly built pinned independent C method client"]
    async fn independent_c_method_client_observes_real_arrays_rejection_and_session_recovery(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let executable = std::env::var_os("NG_OPCUA_METHOD_C_CLIENT")
            .ok_or("independent method client is not configured")?;
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "ng-independent-method-{}-{stamp}",
            std::process::id()
        ));
        let (server, handle) = ServerBuilder::new_anonymous(
            "independent method oracle",
            ng_gateway_runtime::admission::ByteBudget::try_new(
                ng_gateway_runtime::admission::ByteBudget::control_bytes()
                    .expect("test root layout")
                    .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("server fixture root admission"),
        )
        .application_uri("urn:ng:independent-method-oracle")
        .pki_dir(&directory)
        .create_sample_keypair(false)
        .build()
        .map_err(std::io::Error::other)?;
        let budget = handle.info().allocation_budget.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("opc.tcp://{}/", listener.local_addr()?);
        let running = tokio::spawn(server.run_with(listener));
        let output = tokio::time::timeout(
            Duration::from_secs(12),
            tokio::process::Command::new(executable)
                .arg(endpoint)
                .kill_on_drop(true)
                .output(),
        )
        .await;
        handle.cancel();
        let stopped = tokio::time::timeout(Duration::from_secs(3), running).await?;
        drop(handle);
        tokio::time::timeout(Duration::from_secs(2), async {
            while budget.used_bytes()
                != ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
            {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        std::fs::remove_dir_all(directory)?;
        stopped?.map_err(std::io::Error::other)?;
        let output = output??;
        let stdout = String::from_utf8(output.stdout)?;
        let stderr = String::from_utf8(output.stderr)?;
        assert!(
            output.status.success(),
            "independent method client failed: {stdout}\n{stderr}"
        );
        for marker in [
            "independent_method_empty_arrays=passed",
            "independent_method_actual_item_identity=passed",
            "independent_method_rejection_and_session_recovery=passed",
        ] {
            assert!(
                stdout.contains(marker),
                "independent method oracle omitted {marker}"
            );
            println!("{marker}");
        }
        Ok(())
    }
    /// A valid active session still needs original identity credit before cache publication.
    #[tokio::test]
    async fn active_subscription_identity_refusal_preserves_cache_and_retry_recovers(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let fixture = SubscriptionAuthorityFixture::new()?;
        let namespaces = fixture.context.namespaces.clone();
        fixture.context.session.write().activate(
            opcua_types::admission::Decoded::cloned(
                &None,
                opcua_types::admission::DecodeScope::new(namespaces.allocation_budget()),
            )?,
            opcua_types::admission::Decoded::cloned(
                &ByteString::null(),
                opcua_types::admission::DecodeScope::new(namespaces.allocation_budget()),
            )?,
            namespaces,
            7,
            IdentityToken::ImplicitAnonymous,
            fixture.context.token.clone(),
        )?;
        let budget = fixture.context.info.allocation_budget.clone();
        let before = budget.used_bytes();
        let blocker = budget
            .reserve(budget.limit() - before)
            .ok_or("cannot fill active identity domain")?;
        let request = opcua_types::CreateSubscriptionRequest {
            requested_publishing_interval: 100.0,
            requested_lifetime_count: 100,
            requested_max_keep_alive_count: 10,
            publishing_enabled: true,
            ..Default::default()
        };
        let refusal = fixture
            .context
            .subscriptions
            .create_subscription(7, &request, &fixture.context)
            .err();
        assert_eq!(refusal, Some(StatusCode::BadEncodingLimitsExceeded));
        assert!(fixture
            .context
            .subscriptions
            .get_session_subscriptions(7)
            .is_none());
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(blocker);
        let response = fixture
            .context
            .subscriptions
            .create_subscription(7, &request, &fixture.context)
            .map_err(|status| {
                Error::new(
                    status,
                    "Active identity did not recover after quota release",
                )
            })?;
        assert!(response.subscription_id > 0);
        assert!(fixture
            .context
            .subscriptions
            .get_session_subscriptions(7)
            .is_some());
        assert!(budget.used_bytes() > before);
        fixture.dispose()?;
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
    /// A foreign principal cannot publish activation even when its text is a valid identity.
    #[tokio::test]
    async fn session_activation_refuses_foreign_principal_without_publishing_authority(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let fixture = SubscriptionAuthorityFixture::new()?;
        let foreign = {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(4096).expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let token = UserToken::new(crate::ANONYMOUS_USER_TOKEN_ID, &foreign)?;
        let namespaces = fixture.context.namespaces.clone();
        let error = fixture
            .context
            .session
            .write()
            .activate(
                opcua_types::admission::Decoded::cloned(
                    &None,
                    opcua_types::admission::DecodeScope::new(namespaces.allocation_budget()),
                )?,
                opcua_types::admission::Decoded::cloned(
                    &ByteString::null(),
                    opcua_types::admission::DecodeScope::new(namespaces.allocation_budget()),
                )?,
                namespaces,
                7,
                IdentityToken::ImplicitAnonymous,
                token,
            )
            .err()
            .ok_or("foreign activation accepted")?;
        assert_eq!(error.status(), StatusCode::BadInvalidArgument);
        assert!(!fixture.context.session.read().is_activated());
        assert!(fixture.context.session.read().user_token().is_none());
        assert_eq!(
            foreign.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        fixture.dispose()
    }
}
