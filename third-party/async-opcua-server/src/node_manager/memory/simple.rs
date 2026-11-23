use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::admission::{shared::SharedDecoded, DecodeScope, Decoded};
use opcua_types::{EncodingResult, Error};
use std::{alloc::Layout, sync::Arc, time::Duration};

use async_trait::async_trait;
use opcua_core::{trace_read_lock, trace_write_lock};
use opcua_nodes::{import::NodeSetImport, HasNodeId};

use crate::{
    node_manager::{
        access::{read_node_value, write_node_value},
        utils::callback_registry::CallbackRegistry,
        DefaultTypeTree, MethodCall, MonitoredItemRef, MonitoredItemUpdateRef, NodeManagerBuilder,
        NodeManagersRef, ParsedReadValueId, RequestContext, ServerContext, SyncSampler, WriteNode,
    },
    CreateMonitoredItem,
};
use opcua_core::sync::RwLock;
use opcua_nodes::address_space::AddressSpace;
use opcua_types::numeric_range::NumericRange;
use opcua_types::{
    AttributeId, DataValue, MonitoringMode, NodeClass, NodeId, StatusCode, TimestampsToReturn,
    Variant,
};

use super::{
    InMemoryNodeManager, InMemoryNodeManagerBuilder, InMemoryNodeManagerImpl,
    InMemoryNodeManagerImplBuilder, NamespaceMetadata,
};

/// A simple in-memory node manager with utility methods for updating the address space,
/// and a mechanism for setting callbacks on `Read` and `Write` of values.
pub type SimpleNodeManager = InMemoryNodeManager<SimpleNodeManagerImpl>;

type WriteCB = dyn Fn(&DataValue, &NumericRange) -> StatusCode + Send + Sync + 'static;
type ReadCB = dyn Fn(&NumericRange, TimestampsToReturn, f64, &ByteBudget) -> EncodingResult<Decoded<DataValue>>
    + Send
    + Sync
    + 'static;
type MethodCB = dyn Fn(&[Variant], &ByteBudget) -> EncodingResult<Decoded<Vec<Variant>>>
    + Send
    + Sync
    + 'static;

/// Builder for the [SimpleNodeManager].
pub struct SimpleNodeManagerBuilder {
    namespaces: Vec<NamespaceMetadata>,
    imports: Vec<Box<dyn NodeSetImport>>,
    name: String,
}

impl SimpleNodeManagerBuilder {
    /// Create a new simple node manager builder with the given namespace
    /// and name.
    pub fn new(namespace: NamespaceMetadata, name: &str) -> Self {
        Self {
            namespaces: vec![namespace],
            imports: Vec::new(),
            name: name.to_owned(),
        }
    }

    /// Create a new simple node manager that imports from the given list
    /// of [NodeSetImport]s.
    pub fn new_imports(imports: Vec<Box<dyn NodeSetImport>>, name: &str) -> Self {
        Self {
            namespaces: Vec::new(),
            imports,
            name: name.to_owned(),
        }
    }
}

impl InMemoryNodeManagerImplBuilder for SimpleNodeManagerBuilder {
    type Impl = SimpleNodeManagerImpl;

    fn build(
        mut self,
        context: ServerContext,
        address_space: &mut AddressSpace,
    ) -> EncodingResult<Self::Impl> {
        let configured = context
            .info
            .config
            .limits
            .subscriptions
            .min_sampling_interval_ms;
        if !configured.is_finite() || configured < 0.0 {
            return Err(Error::new(
                StatusCode::BadOutOfRange,
                "Simple backend sampling minimum must be finite and nonnegative",
            ));
        }
        // This synchronous backend's actual supported cadence is at least100ms.
        let polling_interval = Duration::try_from_secs_f64(configured.max(100.0) / 1000.0)
            .map_err(|_| {
                Error::new(
                    StatusCode::BadOutOfRange,
                    "Simple backend sampling cadence exceeds the duration domain",
                )
            })?;
        {
            let mut type_tree = context.type_tree.write();
            for import in self.imports {
                address_space.import_node_set(&*import, type_tree.namespaces_mut())?;
                let nss = import.owned_namespaces();
                for ns in nss {
                    if !self.namespaces.iter().any(|n| n.namespace_uri == ns) {
                        self.namespaces.push(NamespaceMetadata {
                            namespace_uri: ns.to_owned(),
                            ..Default::default()
                        });
                    }
                }
            }
            let temporary =
                opcua_types::admission::DecodeScope::new(&context.info.allocation_budget);
            let mut declarations = temporary.vector::<&str>(self.namespaces.len())?;
            declarations.extend(
                self.namespaces
                    .iter()
                    .map(|namespace| namespace.namespace_uri.as_str()),
            );
            let indexes =
                address_space.register_namespaces(&declarations, type_tree.namespaces_mut())?;
            for (namespace, index) in self.namespaces.iter_mut().zip(indexes.iter()) {
                namespace.namespace_index = *index;
            }
        }
        SimpleNodeManagerImpl::new(
            self.namespaces,
            &self.name,
            context.node_managers.clone(),
            polling_interval,
            &context.info.allocation_budget,
        )
    }
}

/// Create a node manager builder for the simple node manager with the given
/// namespace and name.
pub fn simple_node_manager(namespace: NamespaceMetadata, name: &str) -> impl NodeManagerBuilder {
    InMemoryNodeManagerBuilder::new(SimpleNodeManagerBuilder::new(namespace, name))
}

/// Create a new simple node manager that imports from the given list
/// of [NodeSetImport]s.
pub fn simple_node_manager_imports(
    imports: Vec<Box<dyn NodeSetImport>>,
    name: &str,
) -> impl NodeManagerBuilder {
    InMemoryNodeManagerBuilder::new(SimpleNodeManagerBuilder::new_imports(imports, name))
}

/// Node manager designed to deal with simple, entirely in-memory, synchronous OPC-UA servers.
///
/// Use this if
///
///  - Your node hierarchy is known and small enough to fit in memory.
///  - No read, write, or method call operations are async or particularly time consuming.
///  - and you don't need to be able to write attributes other than `Value`.
pub struct SimpleNodeManagerImpl {
    write_cbs: CallbackRegistry<WriteCB>,
    read_cbs: CallbackRegistry<ReadCB>,
    method_cbs: CallbackRegistry<MethodCB>,
    namespaces: Vec<NamespaceMetadata>,
    #[allow(unused)]
    node_managers: NodeManagersRef,
    name: String,
    samplers: SyncSampler,
    /// Real supported source cadence shared by the worker and revised item parameters.
    polling_interval: Duration,
}

#[async_trait]
impl InMemoryNodeManagerImpl for SimpleNodeManagerImpl {
    async fn shutdown(&self) -> opcua_types::EncodingResult<()> {
        let outcome = self.samplers.shutdown().await;
        self.read_cbs.close();
        self.write_cbs.close();
        self.method_cbs.close();
        outcome
    }

    async fn init(
        &self,
        _address_space: &mut AddressSpace,
        context: ServerContext,
    ) -> opcua_types::EncodingResult<()> {
        self.samplers
            .run(self.polling_interval, Arc::clone(&context.subscriptions))?;
        Ok(())
    }

    /// Admit complete row backing and every variable field before copying provider facts.
    fn namespaces(
        &self,
        budget: &ng_gateway_runtime::admission::ByteBudget,
    ) -> opcua_types::EncodingResult<
        opcua_types::admission::buffer::StagedVec<
            opcua_types::admission::Decoded<NamespaceMetadata>,
        >,
    > {
        let scope = opcua_types::admission::DecodeScope::new(budget);
        let mut values =
            opcua_types::admission::buffer::StagedVec::new(&scope, self.namespaces.len())?;
        values.reserve(self.namespaces.len())?;
        for value in &self.namespaces {
            values.push_with(|| {
                opcua_types::admission::Decoded::cloned(
                    value,
                    opcua_types::admission::DecodeScope::new(budget),
                )
            })?;
        }
        Ok(values)
    }

    fn name(&self) -> &str {
        &self.name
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
        self.read_cbs.ensure_open()?;
        let callbacks = &self.read_cbs;
        let scope = DecodeScope::new(&context.info.allocation_budget);
        let mut values = scope.vector::<Decoded<DataValue>>(nodes.len())?;
        for node in nodes {
            values.push(self.read_node_value(
                callbacks,
                context,
                &address_space,
                node,
                max_age,
                timestamps_to_return,
            )?);
        }
        Ok(scope.finish(values))
    }

    async fn create_value_monitored_items(
        &self,
        context: &RequestContext,
        address_space: &RwLock<AddressSpace>,
        items: &mut [&mut &mut CreateMonitoredItem],
    ) {
        let revision = items.iter_mut().try_for_each(|item| {
            item.revise_sampling_interval(self.polling_interval.as_secs_f64() * 1000.0)
        });
        if let Err(error) = revision {
            for item in items {
                item.set_status(error.status());
            }
            return;
        }
        let source_scope = DecodeScope::new(&context.info.allocation_budget);
        let mut source_reads = match source_scope.vector::<Decoded<ParsedReadValueId>>(items.len())
        {
            Ok(values) => values,
            Err(error) => {
                for item in items {
                    item.set_status(error.status());
                }
                return;
            }
        };
        for item in items.iter_mut() {
            match item.source_read() {
                Ok(source) => source_reads.push(source),
                Err(error) => {
                    for item in items {
                        item.set_status(error.status());
                    }
                    return;
                }
            }
        }
        let mut to_read = match source_scope.vector::<&ParsedReadValueId>(source_reads.len()) {
            Ok(values) => values,
            Err(error) => {
                for item in items {
                    item.set_status(error.status());
                }
                return;
            }
        };
        to_read.extend(source_reads.iter().map(AsRef::as_ref));
        let values = self
            .read_values(
                context,
                address_space,
                &to_read,
                0.0,
                TimestampsToReturn::Both,
            )
            .await;
        let values = match values {
            Ok(values) if values.len() == items.len() => values,
            Ok(_) => {
                for item in items {
                    item.set_status(StatusCode::BadInternalError);
                }
                return;
            }
            Err(error) => {
                for item in items {
                    item.set_status(error.status());
                }
                return;
            }
        };

        let cbs = &self.read_cbs;

        values.map(|values| {
            for (value, node) in values.into_iter().zip(items.iter_mut()) {
                if value.status() != StatusCode::BadAttributeIdInvalid {
                    if let Err(error) = node.set_initial_source_value(value) {
                        node.set_status(error.status());
                        continue;
                    }
                }
                node.set_status(StatusCode::Good);
                let rf = &node.item_to_monitor().node_id;

                if let Some(cb) = cbs.get(rf) {
                    let tss = node.timestamps_to_return();
                    let index_range = NumericRange::default();
                    let budget = context.info.allocation_budget.clone();
                    if let Err(error) = self.samplers.add_sampler(
                        &node.item_to_monitor().node_id,
                        AttributeId::Value,
                        move || {
                            Some(match cb(&index_range, tss, 0.0, &budget) {
                                Err(error) => DecodeScope::new(&budget).finish(DataValue {
                                    status: Some(error.status()),
                                    ..Default::default()
                                }),
                                Ok(v) => v,
                            })
                        },
                        node.monitoring_mode(),
                        node.handle(),
                        match node.sampling_period() {
                            Ok(period) => period,
                            Err(error) => {
                                node.set_status(error.status());
                                continue;
                            }
                        },
                    ) {
                        node.set_status(error.status());
                    }
                }
            }
        });
    }

    async fn modify_monitored_items(
        &self,
        _context: &RequestContext,
        items: &[&MonitoredItemUpdateRef],
    ) {
        for it in items {
            self.samplers.update_sampler(
                it.node_id(),
                it.attribute(),
                it.handle(),
                it.sampling_period,
            );
        }
    }

    async fn set_monitoring_mode(
        &self,
        _context: &RequestContext,
        mode: MonitoringMode,
        items: &[&MonitoredItemRef],
    ) {
        for it in items {
            self.samplers
                .set_sampler_mode(it.node_id(), it.attribute(), it.handle(), mode);
        }
    }

    async fn delete_monitored_items(&self, _context: &RequestContext, items: &[&MonitoredItemRef]) {
        for it in items {
            self.samplers
                .remove_sampler(it.node_id(), it.attribute(), it.handle());
        }
    }

    async fn write(
        &self,
        context: &RequestContext,
        address_space: &RwLock<AddressSpace>,
        nodes_to_write: &mut [&mut WriteNode],
    ) -> Result<(), StatusCode> {
        self.write_cbs.ensure_open().map_err(StatusCode::from)?;
        let mut address_space = trace_write_lock!(address_space);
        let type_tree = trace_read_lock!(context.type_tree);
        let cbs = &self.write_cbs;

        for write in nodes_to_write {
            self.write_node_value(cbs, context, &mut address_space, &type_tree, write);
        }

        Ok(())
    }

    async fn call(
        &self,
        _context: &RequestContext,
        _address_space: &RwLock<AddressSpace>,
        methods_to_call: &mut [&mut &mut MethodCall<'_>],
    ) -> Result<(), StatusCode> {
        self.method_cbs.ensure_open().map_err(StatusCode::from)?;
        let cbs = &self.method_cbs;
        for method in methods_to_call {
            if let Some(cb) = cbs.get(method.method_id()) {
                match cb(method.arguments(), method.allocation_budget()) {
                    Ok(outputs) => match method.set_outputs(outputs) {
                        Ok(()) => method.set_status(StatusCode::Good),
                        Err(error) => method.set_status(error.status()),
                    },
                    Err(error) => method.set_status(error.status()),
                }
            }
        }

        Ok(())
    }
}

impl SimpleNodeManagerImpl {
    fn new(
        namespaces: Vec<NamespaceMetadata>,
        name: &str,
        node_managers: NodeManagersRef,
        polling_interval: Duration,
        budget: &ng_gateway_runtime::admission::ByteBudget,
    ) -> EncodingResult<Self> {
        Ok(Self {
            write_cbs: CallbackRegistry::new(budget),
            read_cbs: CallbackRegistry::new(budget),
            method_cbs: CallbackRegistry::new(budget),
            namespaces,
            name: name.to_owned(),
            node_managers,
            samplers: SyncSampler::new(budget)?,
            polling_interval,
        })
    }

    fn read_node_value(
        &self,
        cbs: &CallbackRegistry<ReadCB>,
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
        if let Some(callback) = cbs.get(&node_to_read.node_id) {
            let value = callback(
                &node_to_read.index_range,
                timestamps_to_return,
                max_age,
                &context.info.allocation_budget,
            )?;
            if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                value.allocation_budget(),
                &context.info.allocation_budget,
            ) {
                return Err(Error::new(
                    StatusCode::BadInvalidArgument,
                    "Read callback returned a foreign allocation domain",
                ));
            }
            Ok(value)
        } else {
            read_node_value(node, context, node_to_read, max_age, timestamps_to_return)
        }
    }

    fn write_node_value(
        &self,
        cbs: &CallbackRegistry<WriteCB>,
        context: &RequestContext,
        address_space: &mut AddressSpace,
        type_tree: &DefaultTypeTree,
        write: &mut WriteNode,
    ) {
        let node = match crate::node_manager::access::writable_node(
            address_space,
            context,
            write.value(),
            type_tree,
        ) {
            Ok(v) => v,
            Err(e) => {
                write.set_status(e);
                return;
            }
        };

        if node.node_class() != NodeClass::Variable
            || write.value().attribute_id != AttributeId::Value
        {
            write.set_status(StatusCode::BadNotWritable);
            return;
        }

        if let Some(cb) = cbs.get(node.as_node().node_id()) {
            // If there is a callback registered, call that.
            write.set_status(cb(&write.value().value, &write.value().index_range));
        } else if write.value().value.value.is_some() {
            // If not, write the value to the node hierarchy.
            match write_node_value(node, write.value()) {
                Ok(_) => write.set_status(StatusCode::Good),
                Err(e) => write.set_status(e),
            }
        } else {
            // If no value is passed return an error.
            write.set_status(StatusCode::BadNothingToDo);
        }
        if write.status().is_good() {
            match node.as_mut_node().get_attribute(
                TimestampsToReturn::Both,
                write.value().attribute_id,
                &NumericRange::default(),
                &opcua_types::DataEncoding::Binary,
            ) {
                Ok(Some(value)) => {
                    if let Err(error) = context
                        .subscriptions
                        .notify_data_change(
                            [(value, node.node_id(), write.value().attribute_id)].into_iter(),
                        )
                        .and_then(crate::subscriptions::notify::NotificationOutcome::ensure_success)
                    {
                        write.set_status(error.status());
                    }
                }
                Ok(None) => (),
                Err(error) => write.set_status(error.status()),
            }
        }
    }

    /// Register `Write` behavior after admitting its real Box, header, key and table peak.
    /// Captures of variable backing must retain their original admitted allocation owners.
    pub fn add_write_callback<F>(&self, id: &NodeId, cb: F) -> EncodingResult<()>
    where
        F: Fn(&DataValue, &NumericRange) -> StatusCode + Send + Sync + 'static,
    {
        self.write_cbs.ensure_open()?;
        let callback: SharedDecoded<Box<WriteCB>> = SharedDecoded::build(
            DecodeScope::new(self.write_cbs.allocation_budget()),
            |scope| {
                scope.reserve_layout(Layout::new::<F>())?;
                Ok(Box::new(cb) as Box<WriteCB>)
            },
        )?;
        self.write_cbs.insert(id, callback)
    }

    /// Register `Read` behavior in the original domain; snapshots retain callback credit.
    /// Captures of variable backing must retain their original admitted allocation owners.
    pub fn add_read_callback<F>(&self, id: &NodeId, cb: F) -> EncodingResult<()>
    where
        F: Fn(
                &NumericRange,
                TimestampsToReturn,
                f64,
                &ByteBudget,
            ) -> EncodingResult<Decoded<DataValue>>
            + Send
            + Sync
            + 'static,
    {
        self.read_cbs.ensure_open()?;
        let callback: SharedDecoded<Box<ReadCB>> = SharedDecoded::build(
            DecodeScope::new(self.read_cbs.allocation_budget()),
            |scope| {
                scope.reserve_layout(Layout::new::<F>())?;
                Ok(Box::new(cb) as Box<ReadCB>)
            },
        )?;
        self.read_cbs.insert(id, callback)
    }

    /// Register method behavior with original-domain storage and fallible publication.
    /// Captures of variable backing must retain their original admitted allocation owners.
    pub fn add_method_callback<F>(&self, id: &NodeId, cb: F) -> EncodingResult<()>
    where
        F: Fn(&[Variant], &ByteBudget) -> EncodingResult<Decoded<Vec<Variant>>>
            + Send
            + Sync
            + 'static,
    {
        self.method_cbs.ensure_open()?;
        let callback: SharedDecoded<Box<MethodCB>> = SharedDecoded::build(
            DecodeScope::new(self.method_cbs.allocation_budget()),
            |scope| {
                scope.reserve_layout(Layout::new::<F>())?;
                Ok(Box::new(cb) as Box<MethodCB>)
            },
        )?;
        self.method_cbs.insert(id, callback)
    }
}

#[cfg(test)]
mod worker_cadence_contract_tests {
    use super::*;
    use crate::{MonitoredItemHandle, Server, ServerBuilder, ServerHandle};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Keep the real server and backend alive while observing worker lifecycle independently.
    struct WorkerFixture {
        /// Actual server owner; no listener is started by this fixture.
        server: Server,
        /// Actual cancellation authority from the server builder.
        handle: ServerHandle,
        /// Real simple backend and its registered worker.
        manager: SimpleNodeManagerImpl,
        /// Original-domain address space used by backend initialization.
        space: AddressSpace,
        /// Native initialization facts from the same server instance.
        context: ServerContext,
        /// Private temporary PKI directory, without generated key material.
        directory: tempfile::TempDir,
    }

    impl WorkerFixture {
        /// Build one real server/backend pair using the requested operator cadence.
        fn new(configured_millis: f64) -> Result<Self, Box<dyn std::error::Error>> {
            let directory = tempfile::Builder::new()
                .prefix("ng-simple-worker-")
                .tempdir()?;
            let mut builder = ServerBuilder::new_anonymous(
                "actual simple worker",
                ng_gateway_runtime::admission::ByteBudget::try_new(
                    ng_gateway_runtime::admission::ByteBudget::control_bytes()
                        .expect("test root layout")
                        .checked_add(opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES)
                        .expect("test quota total"),
                )
                .expect("server fixture root admission"),
            )
            .application_uri("urn:ng:simple-worker")
            .pki_dir(directory.path())
            .create_sample_keypair(false);
            builder.limits_mut().subscriptions.min_sampling_interval_ms = configured_millis;
            let (server, handle) = builder.build().map_err(std::io::Error::other)?;
            let info = Arc::clone(handle.info());
            let context = ServerContext {
                node_managers: handle.node_managers().as_weak(),
                subscriptions: Arc::clone(handle.subscriptions()),
                info: Arc::clone(&info),
                authenticator: Arc::clone(&info.authenticator),
                type_tree: Arc::clone(&info.type_tree),
                type_tree_getter: Arc::clone(&info.type_tree_getter),
                status: handle.status.clone(),
            };
            let mut space = AddressSpace::new(&info.allocation_budget);
            let manager = SimpleNodeManagerBuilder::new(
                NamespaceMetadata {
                    namespace_uri: "urn:ng:worker-source".into(),
                    ..Default::default()
                },
                "observed simple worker",
            )
            .build(context.clone(), &mut space)?;
            Ok(Self {
                server,
                handle,
                manager,
                space,
                context,
                directory,
            })
        }

        /// Install an actual callback without manufacturing any successful source data.
        fn observe(&self, calls: Arc<AtomicUsize>) -> EncodingResult<()> {
            self.manager.samplers.add_sampler(
                &NodeId::new(0, 41u32),
                AttributeId::Value,
                move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    None
                },
                MonitoringMode::Reporting,
                MonitoredItemHandle {
                    subscription_id: 11,
                    monitored_item_id: 2,
                },
                Duration::from_millis(1),
            )
        }

        /// Execute the backend's actual initialization entry point.
        async fn start(&mut self) -> EncodingResult<()> {
            self.manager
                .init(&mut self.space, self.context.clone())
                .await
        }

        /// Retire real owners and observe original-domain credit release before removing files.
        async fn dispose(self) -> Result<(), Box<dyn std::error::Error>> {
            let Self {
                server,
                handle,
                manager,
                space,
                context,
                directory,
            } = self;
            let budget = handle.info().allocation_budget.clone();
            handle.cancel();
            drop(manager);
            drop(space);
            drop(context);
            drop(handle);
            drop(server);
            tokio::time::timeout(Duration::from_secs(2), async {
                while budget.used_bytes() != ByteBudget::control_bytes().expect("root layout") {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
            directory.close()?;
            Ok(())
        }
    }

    /// A legal sub-millisecond configured rate cannot turn the backend into a zero-period task.
    #[tokio::test]
    async fn simple_worker_initialization_observes_callbacks_for_submillisecond_config(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut fixture = WorkerFixture::new(0.25)?;
        let calls = Arc::new(AtomicUsize::new(0));
        fixture.observe(Arc::clone(&calls))?;
        fixture.start().await?;
        tokio::time::timeout(Duration::from_secs(1), async {
            while calls.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .map_err(|_| "actual simple worker did not sample after initialization")?;
        fixture.dispose().await
    }

    /// Server cancellation must stop periodic callbacks even while the application retains its manager.
    #[tokio::test]
    async fn simple_worker_server_cancel_stops_callbacks_with_retained_manager(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut fixture = WorkerFixture::new(100.0)?;
        let calls = Arc::new(AtomicUsize::new(0));
        fixture.observe(Arc::clone(&calls))?;
        fixture.start().await?;
        tokio::time::timeout(Duration::from_secs(1), async {
            while calls.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        fixture.handle.cancel();
        tokio::time::sleep(Duration::from_millis(30)).await;
        let stopped = calls.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            stopped,
            "retaining a native manager must not keep sampling after server cancellation"
        );
        fixture.dispose().await
    }
    /// Registry/key/callback backing is part of the actual original server domain.
    #[tokio::test]
    async fn sampler_registration_charges_original_domain_until_real_removal(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let fixture = WorkerFixture::new(100.0)?;
        let budget = fixture.handle.info().allocation_budget.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let before = budget.used_bytes();
        fixture.observe(Arc::clone(&calls))?;
        let registered = budget.used_bytes();
        assert!(
            registered > before,
            "actual sampler registration bypassed its original allocation domain"
        );
        assert_eq!(Arc::strong_count(&calls), 2);
        fixture.manager.samplers.remove_sampler(
            &NodeId::new(0, 41u32),
            AttributeId::Value,
            MonitoredItemHandle {
                subscription_id: 11,
                monitored_item_id: 2,
            },
        );
        assert_eq!(
            Arc::strong_count(&calls),
            1,
            "removed callback storage remains alive"
        );
        assert!(
            budget.used_bytes() < registered,
            "retired callback/key backing credit did not retire"
        );
        fixture.dispose().await
    }

    /// A full original pool refuses retention and remains reusable for a valid later registration.
    #[tokio::test]
    async fn sampler_registration_refusal_drops_capture_and_recovers_original_domain(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let fixture = WorkerFixture::new(100.0)?;
        let budget = fixture.handle.info().allocation_budget.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let before = budget.used_bytes();
        let blocker = budget
            .reserve(budget.limit() - before)
            .ok_or("cannot fill original sampler test domain")?;
        let error = fixture
            .observe(Arc::clone(&calls))
            .err()
            .ok_or("exhausted original domain accepted a callback")?;
        assert_eq!(error.status(), StatusCode::BadEncodingLimitsExceeded);
        assert_eq!(
            Arc::strong_count(&calls),
            1,
            "exhausted original domain retained an unadmitted callback"
        );
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(blocker);
        assert_eq!(budget.used_bytes(), before);
        fixture.observe(Arc::clone(&calls))?;
        assert_eq!(Arc::strong_count(&calls), 2);
        assert!(budget.used_bytes() > before);
        fixture.dispose().await
    }
    /// Real callback code may retire its own source without acquiring the registry recursively.
    #[tokio::test]
    async fn sampler_callback_can_remove_its_own_registration(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let fixture = WorkerFixture::new(100.0)?;
        let budget = fixture.handle.info().allocation_budget.clone();
        let baseline = budget.used_bytes();
        let sampler = Arc::new(SyncSampler::new(&budget)?);
        let owner = Arc::downgrade(&sampler);
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let node = NodeId::new(0, "reentrant-source-with-an-owned-variable-key");
        let captured_node = Decoded::cloned(&node, DecodeScope::new(&budget))?;
        let handle = MonitoredItemHandle {
            subscription_id: 12,
            monitored_item_id: 3,
        };
        sampler.add_sampler(
            &node,
            AttributeId::Value,
            move || {
                if let Some(sampler) = owner.upgrade() {
                    sampler.remove_sampler(&captured_node, AttributeId::Value, handle);
                    observed.fetch_add(1, Ordering::SeqCst);
                }
                None
            },
            MonitoringMode::Reporting,
            handle,
            Duration::from_millis(1),
        )?;
        sampler.run(
            Duration::from_millis(1),
            Arc::clone(&fixture.context.subscriptions),
        )?;
        tokio::time::timeout(Duration::from_secs(1), async {
            while calls.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await?;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "retired source must not be sampled again"
        );
        drop(sampler);
        tokio::time::timeout(Duration::from_secs(1), async {
            while budget.used_bytes() != baseline {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        fixture.dispose().await
    }

    /// Capture destruction can reenter the real registry after the last source is removed.
    #[tokio::test]
    async fn sampler_capture_destructor_runs_after_registry_lock_release(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let fixture = WorkerFixture::new(100.0)?;
        let budget = fixture.handle.info().allocation_budget.clone();
        let baseline = budget.used_bytes();
        let sampler = Arc::new(SyncSampler::new(&budget)?);
        let drops = Arc::new(AtomicUsize::new(0));
        let capture = ReentrantCapture {
            sampler: Arc::downgrade(&sampler),
            drops: Arc::clone(&drops),
        };
        let node = NodeId::new(0, "reentrant-destructor-source");
        let handle = MonitoredItemHandle {
            subscription_id: 12,
            monitored_item_id: 4,
        };
        sampler.add_sampler(
            &node,
            AttributeId::Value,
            move || {
                let _retained = &capture;
                None
            },
            MonitoringMode::Reporting,
            handle,
            Duration::from_millis(1),
        )?;
        sampler.remove_sampler(&node, AttributeId::Value, handle);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        drop(sampler);
        assert_eq!(budget.used_bytes(), baseline);
        fixture.dispose().await
    }

    /// Test-only destructor exercises the application's legal reentry during capture retirement.
    struct ReentrantCapture {
        sampler: std::sync::Weak<SyncSampler>,
        drops: Arc<AtomicUsize>,
    }

    impl Drop for ReentrantCapture {
        fn drop(&mut self) {
            if let Some(sampler) = self.sampler.upgrade() {
                sampler.remove_sampler(
                    &NodeId::new(0, 99u32),
                    AttributeId::Value,
                    MonitoredItemHandle {
                        subscription_id: 99,
                        monitored_item_id: 99,
                    },
                );
            }
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }
    /// The real backend's worker can be started once, preventing duplicate producers and task growth.
    #[tokio::test]
    async fn sampler_duplicate_start_is_rejected_by_actual_lifecycle_owner(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut fixture = WorkerFixture::new(100.0)?;
        fixture.start().await?;
        let second = fixture
            .manager
            .samplers
            .run(
                Duration::from_millis(100),
                Arc::clone(&fixture.context.subscriptions),
            )
            .err()
            .map(|error| error.status());
        fixture.dispose().await?;
        assert_eq!(second, Some(StatusCode::BadInvalidState));
        Ok(())
    }

    /// A producer cannot attach an independently funded registry to another server's cache.
    #[tokio::test]
    async fn sampler_worker_refuses_foreign_subscription_domain(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let fixture = WorkerFixture::new(100.0)?;
        let foreign = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let sampler = SyncSampler::new(&foreign)?;
        let error = sampler
            .run(
                Duration::from_millis(1),
                Arc::clone(&fixture.context.subscriptions),
            )
            .err()
            .ok_or("foreign cache accepted")?;
        assert_eq!(error.status(), StatusCode::BadInvalidArgument);
        drop(sampler);
        assert_eq!(
            foreign.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        fixture.dispose().await
    }

    /// Cancelling a shutdown waiter must not detach in-flight work or release capture credit early.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sampler_cancelled_shutdown_waiter_remains_joinable_until_inflight_capture_retires(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let fixture = WorkerFixture::new(100.0)?;
        let budget = fixture.handle.info().allocation_budget.clone();
        let baseline = budget.used_bytes();
        let sampler = Arc::new(SyncSampler::new(&budget)?);
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let callback_gate = Arc::clone(&gate);
        let drops = Arc::new(AtomicUsize::new(0));
        let capture = JoinedCapture(Arc::clone(&drops));
        let (started, receive_started) = tokio::sync::oneshot::channel();
        let mut started = Some(started);
        sampler.add_sampler(
            &NodeId::new(0, 42u32),
            AttributeId::Value,
            move || {
                let _lifetime = &capture;
                if let Some(started) = started.take() {
                    assert!(
                        started.send(()).is_ok(),
                        "test observer closed before callback start"
                    );
                }
                let released = callback_gate
                    .0
                    .lock()
                    .expect("test callback gate must not be poisoned");
                let (_released, timeout) = callback_gate
                    .1
                    .wait_timeout_while(released, Duration::from_secs(2), |released| !*released)
                    .expect("test callback gate must remain valid");
                assert!(
                    !timeout.timed_out(),
                    "test did not release its controlled callback"
                );
                None
            },
            MonitoringMode::Reporting,
            MonitoredItemHandle {
                subscription_id: 13,
                monitored_item_id: 1,
            },
            Duration::from_millis(1),
        )?;
        sampler.run(
            Duration::from_millis(1),
            Arc::clone(&fixture.context.subscriptions),
        )?;
        tokio::time::timeout(Duration::from_secs(1), receive_started).await??;
        let mut cancelled_waiter = Box::pin(sampler.shutdown());
        // Poll directly: the controlled blocking callback must not make this assertion
        // depend on the timer driver whose worker the test deliberately occupies.
        let mut poll_context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(
            std::future::Future::poll(cancelled_waiter.as_mut(), &mut poll_context).is_pending(),
            "shutdown reported completion while the actual callback was still running"
        );
        drop(cancelled_waiter);
        assert_eq!(
            drops.load(Ordering::SeqCst),
            0,
            "callback capture retired while its actual worker was still in flight"
        );
        assert!(budget.used_bytes() > baseline);
        *gate.0.lock().map_err(|_| "test release gate poisoned")? = true;
        gate.1.notify_all();
        tokio::time::timeout(Duration::from_secs(1), sampler.shutdown()).await??;
        assert_eq!(
            drops.load(Ordering::SeqCst),
            1,
            "joined worker retained its retired registration capture"
        );
        drop(sampler);
        assert_eq!(budget.used_bytes(), baseline);
        fixture.dispose().await
    }

    /// The actual closure allocation owns this destructor until joined registry retirement.
    struct JoinedCapture(Arc<AtomicUsize>);

    impl Drop for JoinedCapture {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    /// The real variable-key/read callback registry must retain its backing in the original domain.
    #[tokio::test]
    async fn simple_callback_registration_charges_original_key_and_callback_backing(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let fixture = WorkerFixture::new(100.0)?;
        let budget = fixture.handle.info().allocation_budget.clone();
        let retained = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&retained);
        let before = budget.used_bytes();
        fixture.manager.add_read_callback(
            &NodeId::new(0, "variable-callback-key".repeat(32)),
            move |_, _, _, original| {
                observed.fetch_add(1, Ordering::SeqCst);
                Ok(DecodeScope::new(original).finish(DataValue::default()))
            },
        )?;
        let charged = budget.used_bytes() > before;
        let strong = Arc::strong_count(&retained);
        fixture.dispose().await?;
        assert!(
            charged,
            "actual read registry bypassed original-domain callback/key admission"
        );
        assert_eq!(
            strong, 2,
            "real callback capture was not retained by its live registry"
        );
        assert_eq!(Arc::strong_count(&retained), 1);
        Ok(())
    }

    /// An exhausted original domain must reject read callback retention before publishing its entry.
    #[tokio::test]
    async fn simple_callback_registration_refuses_full_original_domain(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let fixture = WorkerFixture::new(100.0)?;
        let budget = fixture.handle.info().allocation_budget.clone();
        let retained = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&retained);
        let before = budget.used_bytes();
        let blocker = budget
            .reserve(budget.limit() - before)
            .ok_or("cannot fill callback test domain")?;
        let refusal =
            fixture
                .manager
                .add_read_callback(&NodeId::new(0, 55u32), move |_, _, _, original| {
                    observed.fetch_add(1, Ordering::SeqCst);
                    Ok(DecodeScope::new(original).finish(DataValue::default()))
                });
        let error = refusal
            .err()
            .ok_or("full original domain accepted a callback")?;
        assert_eq!(error.status(), StatusCode::BadEncodingLimitsExceeded);
        let strong = Arc::strong_count(&retained);
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(blocker);
        fixture.dispose().await?;
        assert_eq!(
            strong, 1,
            "full original domain retained an unadmitted read callback"
        );
        Ok(())
    }
    /// A closed registry releases its key/table while a real shared callback observer retains credit.
    #[tokio::test]
    async fn callback_observer_retains_credit_until_last_owner_after_registry_shutdown(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let fixture = WorkerFixture::new(100.0)?;
        let budget = fixture.handle.info().allocation_budget.clone();
        let baseline = budget.used_bytes();
        let marker = Arc::new(AtomicUsize::new(0));
        let retained = Arc::clone(&marker);
        let key = NodeId::new(0, "retained-callback-source".repeat(32));
        fixture
            .manager
            .add_read_callback(&key, move |_, _, _, original| {
                retained.fetch_add(1, Ordering::SeqCst);
                Ok(DecodeScope::new(original).finish(DataValue::default()))
            })?;
        let snapshot = fixture
            .manager
            .read_cbs
            .get(&key)
            .ok_or("callback snapshot missing")?;
        fixture.manager.shutdown().await?;
        assert!(fixture.manager.read_cbs.get(&key).is_none());
        assert_eq!(Arc::strong_count(&marker), 2);
        assert!(
            budget.used_bytes() > baseline,
            "actual callback observer lost its original backing credit"
        );
        let stopped = fixture
            .manager
            .add_read_callback(&key, |_, _, _, original| {
                Ok(DecodeScope::new(original).finish(DataValue::default()))
            })
            .err()
            .ok_or("stopped callback registry reopened")?;
        assert_eq!(stopped.status(), StatusCode::BadInvalidState);
        drop(snapshot);
        assert_eq!(Arc::strong_count(&marker), 1);
        assert_eq!(budget.used_bytes(), baseline);
        fixture.dispose().await
    }

    /// Replacing an actual callback may run user destruction that registers another callback.
    #[tokio::test]
    async fn callback_replacement_destroys_capture_after_registry_lock_release(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let fixture = WorkerFixture::new(100.0)?;
        let budget = fixture.handle.info().allocation_budget.clone();
        let baseline = budget.used_bytes();
        let manager = Arc::new(SimpleNodeManagerImpl::new(
            Vec::new(),
            "reentrant callback registry",
            fixture.context.node_managers.clone(),
            Duration::from_millis(100),
            &budget,
        )?);
        let observed = Arc::new(AtomicUsize::new(0));
        let capture = RegistryReentry {
            manager: Arc::downgrade(&manager),
            observed: Arc::clone(&observed),
        };
        let key = NodeId::new(0, 71u32);
        manager.add_read_callback(&key, move |_, _, _, original| {
            let _lifetime = &capture;
            Ok(DecodeScope::new(original).finish(DataValue::default()))
        })?;
        manager.add_read_callback(&key, |_, _, _, original| {
            Ok(DecodeScope::new(original).finish(DataValue::default()))
        })?;
        assert_eq!(observed.load(Ordering::SeqCst), 1);
        manager.shutdown().await?;
        drop(manager);
        assert_eq!(budget.used_bytes(), baseline);
        fixture.dispose().await
    }

    /// Test-only destructor reenters the public registration boundary while its manager is live.
    struct RegistryReentry {
        manager: std::sync::Weak<SimpleNodeManagerImpl>,
        observed: Arc<AtomicUsize>,
    }

    impl Drop for RegistryReentry {
        fn drop(&mut self) {
            if let Some(manager) = self.manager.upgrade() {
                let result = manager
                    .add_read_callback(&NodeId::new(0, 72u32), |_, _, _, original| {
                        Ok(DecodeScope::new(original).finish(DataValue::default()))
                    });
                assert!(
                    result.is_ok(),
                    "capture destruction could not reenter open registry"
                );
                self.observed.fetch_add(1, Ordering::SeqCst);
            }
        }
    }
}
