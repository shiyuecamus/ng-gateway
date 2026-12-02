//! OPC UA Server runtime capability inspector.
//!
//! # Role
//! The inspector is the connector-owned implementation of the `inspector:boot`
//! capability defined in `ng_gateway_sdk::northward::opcua_server`. It stitches
//! together three orthogonal sources to produce a self-contained, host-readable
//! snapshot:
//!
//! - `OpcuaServerPluginConfig` — static identity (URIs, bind/advertised hosts)
//! - `RuntimeSubscriber` — live runtime metadata published by the active
//!   session (namespace index, validated advertised endpoints, certificate
//!   summary)
//! - `NodeCache` + `NorthwardRuntimeApi` — per-point bindings + gateway
//!   metadata (`PointMeta`)
//!
//! All OPC UA-specific derivations (NodeId, BrowsePath, type/access labels)
//! flow through `crate::protocol`, keeping this module purely an aggregator.
//!
//! # Latency
//! Snapshot construction takes an admitted shared-identity snapshot under the cache read lock.
//! No runtime or AddressSpace owner escapes into the inspector response. Offline and retired
//! incarnations expose no materialized bindings. DTO/response encoding has its own owner boundary.

use crate::{
    config::OpcuaServerPluginConfig,
    node_cache::NodeCache,
    pki::CertSummary,
    protocol::{
        access_mode_label, data_type_label, opcua_access_level_label, opcua_data_type_name,
        point_type_label,
    },
    publication::RuntimeSubscriber,
};
use ng_gateway_plugin_runtime::budget::native_budget;
use ng_gateway_sdk::{
    capability::{Context, Reply},
    error::{NorthwardError, NorthwardResult},
    northward::{
        opcua_server::{MaterializedNode, OpcuaServerCertSummary, OpcuaServerRuntimeSnapshot},
        runtime_api::NorthwardRuntimeApi,
    },
};
use opcua_types::admission::{DecodeScope, Decoded};
use std::sync::Arc;
use tracing::warn;

/// Connector-owned inspector for the `inspector:boot` capability.
///
/// Holds only `Arc` clones; safe to share across tasks.
pub struct OpcuaServerInspector {
    config: Arc<OpcuaServerPluginConfig>,
    runtime_api: Arc<dyn NorthwardRuntimeApi>,
    node_cache: Arc<NodeCache>,
    runtime_rx: RuntimeSubscriber,
}

impl OpcuaServerInspector {
    /// Create an inspector wired to the connector's shared dependencies.
    pub fn new(
        config: Arc<OpcuaServerPluginConfig>,
        runtime_api: Arc<dyn NorthwardRuntimeApi>,
        node_cache: Arc<NodeCache>,
        runtime_rx: RuntimeSubscriber,
    ) -> Self {
        Self {
            config,
            runtime_api,
            node_cache,
            runtime_rx,
        }
    }

    /// Construct only inside the original host work domain and retain it through reply encoding.
    pub async fn handle(&self, request: bytes::Bytes, context: Context) -> NorthwardResult<Reply> {
        context.check()?;
        if serde_json::from_slice::<()>(&request).is_err() {
            return Err(NorthwardError::ValidationFailed {
                reason: "OPC UA Server inspector requires a null request".into(),
            });
        }
        let original = native_budget(context.allocation_budget())
            .map_err(|error| NorthwardError::MemoryAdmission { kind: error.kind() })?;
        let snapshot = self.snapshot(DecodeScope::new(&original))?;
        context.respond(snapshot.as_ref()).map_err(Into::into)
    }

    /// Borrow live publication fields and admit every owned DTO field before constructing it.
    fn snapshot(&self, scope: DecodeScope) -> NorthwardResult<Decoded<OpcuaServerRuntimeSnapshot>> {
        let publication = self.runtime_rx.borrow();
        let (incarnation, namespace_index, bind_addr, endpoints, certificate) =
            match publication.as_ref() {
                Some(value) => (
                    Some(value.incarnation),
                    value.namespace_index,
                    value.bind_addr.as_str(),
                    value.advertised_endpoints.as_slice(),
                    value.cert_summary.as_ref(),
                ),
                None => (
                    None,
                    1,
                    self.config.bind_addr.as_str(),
                    self.config.advertised_endpoints.as_slice(),
                    None,
                ),
            };
        let materialized = match incarnation {
            Some(value) => self.materialized_view(value, &scope)?,
            None => Vec::new(),
        };
        let mut advertised_endpoints = scope
            .vector::<String>(endpoints.len())
            .map_err(allocation_error)?;
        for endpoint in endpoints {
            advertised_endpoints.push(
                scope
                    .format(format_args!("{endpoint}"))
                    .map_err(allocation_error)?,
            );
        }
        let cert_summary = certificate
            .map(|value| value.public_summary(&scope, self.config.cert_expiry_warn_days))
            .transpose()
            .map_err(allocation_error)?;
        let value = OpcuaServerRuntimeSnapshot {
            namespace_index,
            namespace_uri: scope
                .format(format_args!("{}", self.config.namespace_uri))
                .map_err(allocation_error)?,
            application_uri: scope
                .format(format_args!("{}", self.config.application_uri))
                .map_err(allocation_error)?,
            product_uri: scope
                .format(format_args!("{}", self.config.product_uri))
                .map_err(allocation_error)?,
            bind_addr: scope
                .format(format_args!("{bind_addr}"))
                .map_err(allocation_error)?,
            advertised_endpoints,
            cert_summary,
            materialized,
        };
        Ok(scope.finish(value))
    }

    /// Walk the NodeCache snapshot and assemble self-contained materialized rows.
    ///
    /// Stale `point_id` entries (e.g. point removed concurrently) are skipped
    /// with a warning so the export stays consistent without surfacing
    /// transient races to the caller.
    fn materialized_view(
        &self,
        incarnation: uuid::Uuid,
        scope: &DecodeScope,
    ) -> NorthwardResult<Vec<MaterializedNode>> {
        let bindings = self
            .node_cache
            .snapshot(incarnation, scope.child().map_err(allocation_error)?)
            .map_err(|_| NorthwardError::ResourceExhausted {
                resource: "OPC UA materialized identity snapshot".into(),
            })?;
        let mut out = scope
            .vector::<MaterializedNode>(bindings.len())
            .map_err(allocation_error)?;

        for binding in bindings.iter() {
            let point_id = binding.point_id;
            let node_id = binding.node_id.as_ref();
            let Some(_) = self.runtime_api.get_point_meta(point_id)? else {
                warn!(
                    point_id,
                    "skipping materialized OPC UA NodeId; PointMeta no longer present in runtime index"
                );
                continue;
            };
            let meta = &binding.meta;

            let logical_data_type = meta.logical_data_type();
            let wire_data_type = meta.wire_data_type();

            out.push(MaterializedNode {
                point_id,
                channel_name: scope
                    .format(format_args!("{}", meta.channel_name))
                    .map_err(allocation_error)?,
                device_name: scope
                    .format(format_args!("{}", meta.device_name))
                    .map_err(allocation_error)?,
                point_key: scope
                    .format(format_args!("{}", meta.point_key))
                    .map_err(allocation_error)?,
                point_name: scope
                    .format(format_args!("{}", meta.point_name))
                    .map_err(allocation_error)?,
                description: meta
                    .description
                    .as_ref()
                    .map(|value| scope.format(format_args!("{value}")))
                    .transpose()
                    .map_err(allocation_error)?,
                point_type: scope
                    .format(format_args!("{}", point_type_label(meta.point_type)))
                    .map_err(allocation_error)?,
                access_mode: scope
                    .format(format_args!("{}", access_mode_label(meta.access_mode)))
                    .map_err(allocation_error)?,
                wire_data_type: scope
                    .format(format_args!("{}", data_type_label(wire_data_type)))
                    .map_err(allocation_error)?,
                logical_data_type: scope
                    .format(format_args!("{}", data_type_label(logical_data_type)))
                    .map_err(allocation_error)?,
                node_id: scope
                    .format(format_args!("{node_id}"))
                    .map_err(allocation_error)?,
                browse_path: scope
                    .format(format_args!(
                        "{}",
                        crate::protocol::BrowsePath {
                            channel: meta.channel_name.as_ref(),
                            device: meta.device_name.as_ref(),
                            point_key: meta.point_key.as_ref(),
                        }
                    ))
                    .map_err(allocation_error)?,
                opcua_data_type: scope
                    .format(format_args!("{}", opcua_data_type_name(logical_data_type)))
                    .map_err(allocation_error)?,
                opcua_access_level: scope
                    .format(format_args!(
                        "{}",
                        opcua_access_level_label(meta.access_mode)
                    ))
                    .map_err(allocation_error)?,
                unit: meta
                    .unit
                    .as_ref()
                    .map(|value| scope.format(format_args!("{value}")))
                    .transpose()
                    .map_err(allocation_error)?,
                min_value: meta.min_value,
                max_value: meta.max_value,
                transform_scale: meta.transform.transform_scale,
                transform_offset: meta.transform.transform_offset,
                transform_negate: meta.transform.transform_negate,
            });
        }

        // Stable presentation order for export determinism: by gateway path.
        out.sort_unstable_by(|a, b| {
            a.channel_name
                .cmp(&b.channel_name)
                .then_with(|| a.device_name.cmp(&b.device_name))
                .then_with(|| a.point_key.cmp(&b.point_key))
                .then_with(|| a.point_id.cmp(&b.point_id))
        });
        Ok(out)
    }
}

/// Preserve original resource refusal instead of reporting a generic snapshot failure.
fn allocation_error(error: opcua_types::Error) -> NorthwardError {
    match error.status() {
        opcua_types::StatusCode::BadEncodingLimitsExceeded
        | opcua_types::StatusCode::BadOutOfMemory => NorthwardError::ResourceExhausted {
            resource: "original OPC UA observation work".into(),
        },
        _ => NorthwardError::RuntimeError {
            reason: error.to_string(),
        },
    }
}

impl From<CertSummary> for OpcuaServerCertSummary {
    fn from(s: CertSummary) -> Self {
        Self {
            thumbprint_hex: s.thumbprint_hex,
            common_name: s.common_name,
            san_uri: s.san_uri,
            san_hostnames: s.san_hostnames,
            san_ips: s.san_ips,
            not_before: s.not_before,
            not_after: s.not_after,
            days_to_expiry: s.days_to_expiry,
            health: s.health.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::publication::{channel, RuntimePublication, RuntimePublicationGuard};
    use async_trait::async_trait;
    use ng_gateway_models::value::data_type::DataType;
    use ng_gateway_sdk::{
        northward::{
            model::{PointMeta, PointSnapshot},
            opcua_server::CAPABILITY_INSPECTOR_BOOT,
            runtime_api::{PointChanges, PointList, ScopeChanges},
        },
        southward::types::{AccessMode, DataPointType},
        transform::Transform,
    };
    use opcua_types::NodeId;
    use serde_json::json;

    /// Use the actual admitted byte interface while keeping existing semantic assertions.
    async fn inspect(
        inspector: &OpcuaServerInspector,
        request: serde_json::Value,
    ) -> NorthwardResult<serde_json::Value> {
        struct Reservation(ng_gateway_sdk::admission::ByteBudget);
        impl ng_gateway_sdk::capability::ResponseReservation for Reservation {
            fn response_limit(&self) -> usize {
                4 * 1024 * 1024
            }
            fn allocation_budget(&self) -> &ng_gateway_sdk::admission::ByteBudget {
                &self.0
            }
            fn reserve_response(
                &self,
                bytes: usize,
            ) -> Result<
                ng_gateway_sdk::admission::ByteLease,
                ng_gateway_error::capability::CapabilityError,
            > {
                self.0.reserve(bytes).ok_or(
                    ng_gateway_error::capability::CapabilityError::ResourceExhausted {
                        resource: "fixture inspector reply",
                    },
                )
            }
        }
        let budget = {
            let root =
                ng_gateway_sdk::admission::ByteBudget::control_bytes().expect("test root layout");
            ng_gateway_sdk::admission::ByteBudget::try_new(
                root.checked_add(16 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let authority =
            ng_gateway_sdk::cancellation::Authority::new(budget.clone()).map_err(|_| {
                ng_gateway_error::capability::CapabilityError::ResourceExhausted {
                    resource: "capability cancellation storage",
                }
            })?;
        let context = Context::new(
            std::time::Instant::now() + std::time::Duration::from_secs(5),
            authority,
            Arc::new(Reservation(budget)),
        )?;
        let request = bytes::Bytes::from(serde_json::to_vec(&request)?);
        let reply = inspector.handle(request, context).await?;
        serde_json::from_slice(reply.as_ref()).map_err(Into::into)
    }

    /// Minimal NorthwardRuntimeApi double for inspector tests.
    struct FakeRuntime {
        points: dashmap::DashMap<i32, Arc<PointMeta>>,
    }

    impl FakeRuntime {
        fn new() -> Self {
            Self {
                points: dashmap::DashMap::new(),
            }
        }

        fn with(self, meta: PointMeta) -> Self {
            self.points.insert(meta.point_id, Arc::new(meta));
            self
        }

        fn into_runtime(self) -> Arc<dyn NorthwardRuntimeApi> {
            Arc::new(self)
        }
    }

    #[async_trait]
    impl NorthwardRuntimeApi for FakeRuntime {
        fn get_point_meta(&self, point_id: i32) -> NorthwardResult<Option<PointSnapshot>> {
            Ok(self
                .points
                .get(&point_id)
                .map(|e| PointSnapshot::Local(Arc::clone(e.value()))))
        }

        fn get_point_meta_by_path(
            &self,
            _channel_name: &str,
            _device_name: &str,
            _point_key: &str,
        ) -> NorthwardResult<Option<PointSnapshot>> {
            Ok(None)
        }

        fn subscribe_point_changes(&self) -> NorthwardResult<PointChanges> {
            Err(NorthwardError::NotConnected)
        }

        fn list_point_meta(&self) -> NorthwardResult<PointList> {
            Ok(PointList::Local(
                self.points
                    .iter()
                    .map(|e| PointSnapshot::Local(Arc::clone(e.value())))
                    .collect(),
            ))
        }

        fn subscribe_scope_changes(&self) -> NorthwardResult<ScopeChanges> {
            Err(NorthwardError::NotConnected)
        }
    }

    fn config() -> Arc<OpcuaServerPluginConfig> {
        Arc::new(OpcuaServerPluginConfig {
            bind_addr: "0.0.0.0:14840".to_string(),
            advertised_endpoints: vec!["opc.tcp://gateway.local:14840/".to_string()],
            application_uri: "urn:test:app".to_string(),
            product_uri: "urn:test:product".to_string(),
            namespace_uri: "urn:test:namespace".to_string(),
            ..OpcuaServerPluginConfig::default()
        })
    }

    fn meta(id: i32, ch: &str, dev: &str, key: &str, name: &str) -> PointMeta {
        PointMeta {
            point_id: id,
            channel_id: 1,
            channel_name: ch.into(),
            device_id: 1,
            device_name: dev.into(),
            point_name: name.into(),
            point_key: key.into(),
            data_type: DataType::Float32,
            point_type: DataPointType::Telemetry,
            access_mode: AccessMode::ReadWrite,
            unit: Some("℃".into()),
            min_value: Some(-40.0),
            max_value: Some(120.0),
            transform: Transform {
                transform_scale: Some(2.0),
                transform_offset: Some(0.5),
                transform_negate: true,
                ..Transform::default()
            },
            description: Some("desc".into()),
        }
    }

    fn cache_fixture() -> (Arc<NodeCache>, uuid::Uuid) {
        let budget = {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(1024 * 1024).expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let cache = Arc::new(NodeCache::new(&budget));
        let incarnation = uuid::Uuid::new_v4();
        cache.begin_attempt(incarnation);
        (cache, incarnation)
    }

    fn install(cache: &NodeCache, incarnation: uuid::Uuid, meta: &PointMeta, node: NodeId) {
        let admitted = opcua_types::admission::Decoded::cloned(
            &node,
            opcua_types::admission::DecodeScope::new(cache.allocation_budget()),
        )
        .expect("admitted fixture identity");
        cache
            .materialize(incarnation, meta, admitted, |_, _| Ok(()))
            .expect("materialized fixture identity");
    }

    fn live(
        incarnation: uuid::Uuid,
    ) -> (
        RuntimePublicationGuard,
        crate::publication::RuntimeSubscriber,
    ) {
        let (publisher, receiver) = channel();
        let guard = RuntimePublicationGuard::publish(
            publisher,
            RuntimePublication {
                incarnation,
                namespace_index: 1,
                bind_addr: "0.0.0.0:14840".into(),
                advertised_endpoints: vec!["opc.tcp://gateway.local:14840/".into()],
                cert_summary: None,
            },
        );
        (guard, receiver)
    }

    #[tokio::test]
    async fn snapshot_materializes_live_binding_with_complete_metadata() {
        let cfg = config();
        let runtime = FakeRuntime::new()
            .with(meta(1, "ch", "dev", "k1", "p1"))
            .into_runtime();
        let (cache, incarnation) = cache_fixture();
        install(
            &cache,
            incarnation,
            runtime
                .get_point_meta(1)
                .expect("fixture metadata lookup")
                .expect("committed fixture metadata")
                .as_ref(),
            NodeId::new(1, "ch/dev/k1".to_string()),
        );
        let (_guard, rx) = live(incarnation);

        let inspector =
            OpcuaServerInspector::new(Arc::clone(&cfg), runtime, Arc::clone(&cache), rx);

        let resp = inspect(&inspector, serde_json::Value::Null)
            .await
            .expect("snapshot");
        let snap: OpcuaServerRuntimeSnapshot = serde_json::from_value(resp).unwrap();
        assert_eq!(snap.namespace_index, 1);
        assert_eq!(snap.bind_addr, "0.0.0.0:14840");
        assert_eq!(
            snap.advertised_endpoints,
            vec!["opc.tcp://gateway.local:14840/".to_string()]
        );
        assert!(snap.cert_summary.is_none());
        assert_eq!(snap.materialized.len(), 1);
        let row = &snap.materialized[0];
        assert_eq!(row.node_id, "ns=1;s=ch/dev/k1");
        assert_eq!(row.browse_path, "/Objects/NG-Gateway/ch/dev/k1");
        assert_eq!(row.opcua_data_type, "Float");
        assert_eq!(row.opcua_access_level, "CurrentRead | CurrentWrite");
        assert_eq!(row.point_type, "telemetry");
        assert_eq!(row.access_mode, "read_write");
        assert_eq!(row.wire_data_type, "float32");
        assert_eq!(row.unit.as_deref(), Some("℃"));
        assert!(row.transform_negate);
    }

    #[tokio::test]
    async fn snapshot_uses_config_fallback_without_exposing_retired_binding() {
        let cfg = config();
        let runtime = FakeRuntime::new()
            .with(meta(1, "ch", "dev", "k1", "p1"))
            .into_runtime();
        let (cache, incarnation) = cache_fixture();
        install(
            &cache,
            incarnation,
            runtime
                .get_point_meta(1)
                .expect("fixture metadata lookup")
                .expect("committed fixture metadata")
                .as_ref(),
            NodeId::new(1, "ch/dev/k1"),
        );
        let (_publisher, rx) = channel();
        let inspector = OpcuaServerInspector::new(cfg, runtime, cache, rx);
        let snap: OpcuaServerRuntimeSnapshot = serde_json::from_value(
            inspect(&inspector, serde_json::Value::Null)
                .await
                .expect("fallback"),
        )
        .expect("snapshot");
        assert_eq!(snap.namespace_index, 1);
        assert_eq!(snap.bind_addr, "0.0.0.0:14840");
        assert!(snap.cert_summary.is_none());
        assert!(snap.materialized.is_empty());
    }

    #[tokio::test]
    async fn refused_reconfiguration_keeps_committed_inspector_metadata() {
        let cfg = config();
        let runtime = Arc::new(FakeRuntime::new().with(meta(
            1,
            "old-channel",
            "old-device",
            "old-key",
            "old-name",
        )));
        let (cache, incarnation) = cache_fixture();
        install(
            &cache,
            incarnation,
            runtime
                .get_point_meta(1)
                .expect("fixture metadata lookup")
                .expect("committed fixture metadata")
                .as_ref(),
            NodeId::new(1, "old-channel/old-device/old-key"),
        );
        let mut replacement = meta(1, "new-channel", "new-device", "new-key", "new-name");
        replacement.data_type = DataType::String;
        let node_id = crate::protocol::make_node_id(
            1,
            &replacement,
            opcua_types::admission::DecodeScope::new(cache.allocation_budget()),
        )
        .expect("new identity");
        runtime.points.insert(1, Arc::new(replacement));
        let refused = cache.materialize(
            incarnation,
            runtime
                .get_point_meta(1)
                .expect("fixture metadata lookup")
                .expect("replacement metadata")
                .as_ref(),
            node_id,
            |_, _| {
                Err(opcua_types::Error::new(
                    opcua_types::StatusCode::BadEncodingLimitsExceeded,
                    "model quota refusal",
                ))
            },
        );
        assert!(
            matches!(refused,Err(error) if error.status()==opcua_types::StatusCode::BadEncodingLimitsExceeded)
        );
        let (_guard, rx) = live(incarnation);
        let runtime_api: Arc<dyn NorthwardRuntimeApi> =
            Arc::clone(&runtime) as Arc<dyn NorthwardRuntimeApi>;
        let inspector = OpcuaServerInspector::new(cfg, runtime_api, cache, rx);
        let snapshot: OpcuaServerRuntimeSnapshot = serde_json::from_value(
            inspect(&inspector, serde_json::Value::Null)
                .await
                .expect("snapshot"),
        )
        .expect("typed snapshot");
        assert_eq!(
            snapshot.materialized[0].node_id,
            "ns=1;s=old-channel/old-device/old-key"
        );
        assert_eq!(snapshot.materialized[0].channel_name, "old-channel");
        assert_eq!(snapshot.materialized[0].point_name, "old-name");
        assert_eq!(snapshot.materialized[0].logical_data_type, "float32");
    }

    #[tokio::test]
    async fn inspector_opcua_type_matches_the_logical_value_domain() {
        let cfg = config();
        let mut point = meta(1, "channel", "device", "key", "point");
        point.transform.transform_data_type = Some(DataType::Float64);
        let runtime = FakeRuntime::new().with(point).into_runtime();
        let (cache, incarnation) = cache_fixture();
        install(
            &cache,
            incarnation,
            runtime
                .get_point_meta(1)
                .expect("fixture metadata lookup")
                .expect("committed fixture metadata")
                .as_ref(),
            NodeId::new(1, "channel/device/key"),
        );
        let (_guard, rx) = live(incarnation);
        let inspector = OpcuaServerInspector::new(cfg, runtime, cache, rx);
        let snapshot: OpcuaServerRuntimeSnapshot = serde_json::from_value(
            inspect(&inspector, serde_json::Value::Null)
                .await
                .expect("snapshot"),
        )
        .expect("typed snapshot");
        assert_eq!(snapshot.materialized[0].wire_data_type, "float32");
        assert_eq!(snapshot.materialized[0].logical_data_type, "float64");
        assert_eq!(snapshot.materialized[0].opcua_data_type, "Double");
    }

    #[tokio::test]
    async fn snapshot_uses_published_publication_when_present() {
        let cfg = config();
        let runtime = FakeRuntime::new().into_runtime();
        let (cache, incarnation) = cache_fixture();
        let (publisher, rx) = channel();
        let _guard = RuntimePublicationGuard::publish(
            publisher,
            RuntimePublication {
                incarnation,
                namespace_index: 7,
                bind_addr: "0.0.0.0:14840".into(),
                advertised_endpoints: vec!["opc.tcp://gw:4840/".into()],
                cert_summary: None,
            },
        );

        let inspector = OpcuaServerInspector::new(Arc::clone(&cfg), runtime, cache, rx);
        let resp = inspect(&inspector, serde_json::Value::Null).await.unwrap();
        let snap: OpcuaServerRuntimeSnapshot = serde_json::from_value(resp).unwrap();
        assert_eq!(snap.namespace_index, 7);
        assert_eq!(
            snap.advertised_endpoints,
            vec!["opc.tcp://gw:4840/".to_string()]
        );
        assert!(snap.materialized.is_empty());
    }

    #[tokio::test]
    async fn omit_orphan_point_ids() {
        let cfg = config();
        let runtime = FakeRuntime::new().into_runtime();
        let (cache, incarnation) = cache_fixture();
        install(
            &cache,
            incarnation,
            &meta(99, "ghost", "device", "key", "orphan"),
            NodeId::new(1, "ghost".to_string()),
        );
        let (_guard, rx) = live(incarnation);

        let inspector = OpcuaServerInspector::new(Arc::clone(&cfg), runtime, cache, rx);
        let resp = inspect(&inspector, serde_json::Value::Null).await.unwrap();
        let snap: OpcuaServerRuntimeSnapshot = serde_json::from_value(resp).unwrap();
        assert!(snap.materialized.is_empty());
    }

    #[tokio::test]
    async fn snapshot_orders_rows_by_path_for_determinism() {
        let cfg = config();
        let runtime = FakeRuntime::new()
            .with(meta(1, "b-channel", "dev", "k", "p"))
            .with(meta(2, "a-channel", "dev", "k", "p"))
            .with(meta(3, "a-channel", "dev", "z", "p"))
            .into_runtime();
        let (cache, incarnation) = cache_fixture();
        install(
            &cache,
            incarnation,
            runtime
                .get_point_meta(1)
                .expect("fixture metadata lookup")
                .expect("committed fixture metadata")
                .as_ref(),
            NodeId::new(1, "b-channel/dev/k".to_string()),
        );
        install(
            &cache,
            incarnation,
            runtime
                .get_point_meta(3)
                .expect("fixture metadata lookup")
                .expect("committed fixture metadata")
                .as_ref(),
            NodeId::new(1, "a-channel/dev/z".to_string()),
        );
        install(
            &cache,
            incarnation,
            runtime
                .get_point_meta(2)
                .expect("fixture metadata lookup")
                .expect("committed fixture metadata")
                .as_ref(),
            NodeId::new(1, "a-channel/dev/k".to_string()),
        );
        let (_guard, rx) = live(incarnation);

        let inspector = OpcuaServerInspector::new(cfg, runtime, cache, rx);
        let resp = inspect(&inspector, serde_json::Value::Null).await.unwrap();
        let snap: OpcuaServerRuntimeSnapshot = serde_json::from_value(resp).unwrap();
        let rows: Vec<(String, String)> = snap
            .materialized
            .iter()
            .map(|r| (r.channel_name.clone(), r.point_key.clone()))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("a-channel".to_string(), "k".to_string()),
                ("a-channel".to_string(), "z".to_string()),
                ("b-channel".to_string(), "k".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn snapshot_preserves_chinese_segments_in_node_id_and_browse_path() {
        let cfg = config();
        let runtime = FakeRuntime::new()
            .with(meta(1, "通道一", "1号温湿度计", "湿度", "湿度点"))
            .into_runtime();
        let (cache, incarnation) = cache_fixture();
        install(
            &cache,
            incarnation,
            runtime
                .get_point_meta(1)
                .expect("fixture metadata lookup")
                .expect("committed fixture metadata")
                .as_ref(),
            NodeId::new(1, "通道一/1号温湿度计/湿度".to_string()),
        );
        let (_guard, rx) = live(incarnation);

        let inspector = OpcuaServerInspector::new(cfg, runtime, cache, rx);
        let resp = inspect(&inspector, serde_json::Value::Null).await.unwrap();
        let snap: OpcuaServerRuntimeSnapshot = serde_json::from_value(resp).unwrap();
        let row = &snap.materialized[0];
        assert_eq!(row.node_id, "ns=1;s=通道一/1号温湿度计/湿度");
        assert_eq!(
            row.browse_path,
            "/Objects/NG-Gateway/通道一/1号温湿度计/湿度"
        );
    }

    #[tokio::test]
    async fn unknown_operation_validation_error() {
        let cfg = config();
        let runtime = FakeRuntime::new().into_runtime();
        let (cache, incarnation) = cache_fixture();
        let (_guard, rx) = live(incarnation);
        let inspector = OpcuaServerInspector::new(cfg, runtime, cache, rx);

        let err = inspect(&inspector, json!({"op": "unknown_op"}))
            .await
            .expect_err("unknown op must fail");
        match err {
            NorthwardError::ValidationFailed { .. } => {}
            other => panic!("unexpected error variant: {other:?}"),
        }
    }

    #[test]
    fn capability_id_uses_boot_contract() {
        assert!(CAPABILITY_INSPECTOR_BOOT.starts_with("ng:northward:opcua-server:inspector:"));
        assert!(CAPABILITY_INSPECTOR_BOOT.ends_with(":boot"));
    }
}
