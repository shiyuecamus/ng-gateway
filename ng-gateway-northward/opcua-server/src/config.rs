//! OPC UA Server northward plugin configuration.
//!
//! # Production-defaulted
//! - Security defaults to `SignAndEncrypt + Basic256Sha256`; an anonymous
//!   `None` endpoint requires an explicit operator setting.
//! - Update queue defaults favor real-time freshness (`discard_oldest`).
//! - The TCP bind address is decoupled from the advertised endpoint URLs:
//!   * `bind_addr` controls the local socket (typically `0.0.0.0:port` for
//!     multi-interface listening, both bare-metal and Docker host).
//!   * `advertised_endpoints` is the **client-facing** URL list embedded in
//!     `GetEndpointsResponse` / `CreateSessionResponse`. Strict OPC UA clients
//!     (KEPServerEX, UaExpert) reject any endpoint whose host is a wildcard
//!     such as `0.0.0.0` or `::`, so this field MUST contain at least one
//!     concrete hostname or IP that the client can reach.
//! - Certificate lifecycle is explicit and operator controlled (see `pki`).

use ng_gateway_sdk::{
    error::{NorthwardError, NorthwardResult},
    northward::PluginConfig,
};
use serde::{Deserialize, Serialize};

/// OPC UA Server northward plugin configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpcuaServerPluginConfig {
    /// TCP socket bind address in `host:port` form (e.g. `0.0.0.0:4840`).
    ///
    /// Wildcards `0.0.0.0` / `[::]` are allowed for the target Ubuntu
    /// appliance, which can listen on several physical interfaces.
    ///
    /// The advertised endpoint URL is independently configured via
    /// `advertised_endpoints` and never derived from this field.
    #[serde(default = "OpcuaServerPluginConfig::default_bind_addr")]
    pub bind_addr: String,

    /// Client-facing OPC UA endpoint URLs the server publishes in discovery.
    ///
    /// **Required, non-empty.** Each entry MUST be a valid `opc.tcp://host[:port][/path]`
    /// URL with a concrete host. Wildcards (`0.0.0.0`, `::`) are rejected at
    /// startup because GetEndpoints would otherwise advertise unreachable URLs
    /// that strict OPC UA clients refuse.
    ///
    /// This list is the **single source of truth** for both:
    /// - `discovery_urls` published via `GetEndpointsResponse`
    /// - the certificate's `subjectAltName` host list (each entry's host is
    ///   injected as a DNS / IP SAN automatically)
    ///
    /// The first entry seeds `ServerBuilder.host()` / `port()` (used internally
    /// by `async-opcua-server` to render its `EndpointDescription.endpointUrl`).
    /// To cover multi-homed reachability (LAN IP, DNS alias, 10GE and onboard
    /// interfaces), add every URL clients will use.
    ///
    /// # Typical filling
    /// - Ubuntu appliance: `["opc.tcp://192.168.1.10:4840/", "opc.tcp://gateway.local:4840/"]`
    pub advertised_endpoints: Vec<String>,

    /// OPC UA application URI (must be stable), e.g. `urn:ng:opcua-server`.
    pub application_uri: String,

    /// OPC UA product URI, e.g. `urn:ng:opcua-server`.
    pub product_uri: String,

    /// Namespace URI for NG-Gateway points; registered as `ns=<discovered>` at
    /// runtime. The effective index is reported via the inspector snapshot.
    pub namespace_uri: String,

    /// Trusted client application instance certificates.
    ///
    /// Each entry can be either:
    /// - PEM (with `-----BEGIN CERTIFICATE-----` markers), or
    /// - base64-encoded DER (no markers).
    ///
    /// Materialized into the plugin PKI trust store under `pki/.../trusted/`
    /// at startup so `async-opcua-server` validates secure channels using its
    /// native logic.
    #[serde(default)]
    pub trusted_client_certs: Vec<String>,

    /// Expose an OPC UA SecurityPolicy=None endpoint for explicitly approved
    /// no-certificate site networks. The secure endpoint remains available.
    #[serde(default)]
    pub allow_no_security_endpoint: bool,

    /// Aggregate admitted native storage bytes across PKI, model, requests and responses.
    /// The same connector-owned domain survives listener replacement. Defaults to 64 MiB.
    #[serde(default = "OpcuaServerPluginConfig::default_native_allocation_bytes")]
    pub native_allocation_bytes: usize,

    /// Update queue capacity (batches).
    #[serde(default = "OpcuaServerPluginConfig::default_update_queue_capacity")]
    pub update_queue_capacity: usize,

    /// Back-pressure drop policy when queue is full.
    #[serde(default)]
    pub drop_policy: DropPolicy,

    /// Overall timeout for a single OPC UA write request (ms).
    ///
    /// Bounds: enqueue (gateway per-channel serialization) + southward driver write.
    #[serde(default = "OpcuaServerPluginConfig::default_write_timeout_ms")]
    pub write_timeout_ms: u64,

    /// Outstanding host requests across all sessions, including abandoned client waiters.
    #[serde(default = "OpcuaServerPluginConfig::default_write_max_pending")]
    pub write_max_pending: usize,
    /// Total retained value bytes reserved until a host response releases each request.
    #[serde(default = "OpcuaServerPluginConfig::default_write_max_pending_value_bytes")]
    pub write_max_pending_value_bytes: usize,
    /// Maximum input value size before copying or converting an OPC UA value.
    #[serde(default = "OpcuaServerPluginConfig::default_write_max_value_bytes")]
    pub write_max_value_bytes: usize,

    /// Days-to-expiry threshold below which the certificate-expiry monitor
    /// emits a `Warning` log; below 3 days it escalates to `Critical`.
    #[serde(default = "OpcuaServerPluginConfig::default_cert_expiry_warn_days")]
    pub cert_expiry_warn_days: u32,
}

impl OpcuaServerPluginConfig {
    /// Validate control and native admission before any listener or PKI background work.
    pub fn validate_resource_limits(&self) -> NorthwardResult<()> {
        if self.native_allocation_bytes == 0
            || self.write_timeout_ms == 0
            || self.write_timeout_ms > 600_000
            || self.write_max_pending == 0
            || self.write_max_pending > 4096
            || self.write_max_value_bytes < 16
            || self.write_max_value_bytes > 1024 * 1024
            || self.write_max_pending_value_bytes < self.write_max_value_bytes
            || self.write_max_pending_value_bytes > 256 * 1024 * 1024
        {
            return Err(NorthwardError::ConfigurationError {
                message:
                    "Invalid OPC UA native allocation, write count, value-byte or deadline budget"
                        .into(),
            });
        }
        Ok(())
    }

    fn default_native_allocation_bytes() -> usize {
        opcua_types::ContextOwned::DEFAULT_ALLOCATION_BYTES
    }

    fn default_write_max_pending() -> usize {
        64
    }
    fn default_write_max_pending_value_bytes() -> usize {
        4 * 1024 * 1024
    }
    fn default_write_max_value_bytes() -> usize {
        64 * 1024
    }
    fn default_bind_addr() -> String {
        "0.0.0.0:4840".to_string()
    }

    fn default_update_queue_capacity() -> usize {
        10_000
    }
    fn default_write_timeout_ms() -> u64 {
        5_000
    }
    fn default_cert_expiry_warn_days() -> u32 {
        30
    }
}

impl Default for OpcuaServerPluginConfig {
    fn default() -> Self {
        Self {
            bind_addr: Self::default_bind_addr(),
            // Intentionally empty: an empty list is rejected at startup with a
            // clear error guiding the operator to fill in concrete endpoints.
            advertised_endpoints: Vec::new(),
            // IMPORTANT:
            // Keep `application_uri` distinct from `namespace_uri`.
            // `async-opcua-server` diagnostics node manager uses `application_uri`
            // as its namespace, and if it matches our data namespace it can
            // intercept requests depending on node manager ordering.
            application_uri: "urn:ng:opcua-server".to_string(),
            product_uri: "urn:ng:opcua-server".to_string(),
            namespace_uri: "urn:ng:ng-gateway".to_string(),
            trusted_client_certs: Vec::new(),
            allow_no_security_endpoint: false,
            native_allocation_bytes: Self::default_native_allocation_bytes(),
            update_queue_capacity: Self::default_update_queue_capacity(),
            drop_policy: DropPolicy::DiscardOldest,
            write_timeout_ms: Self::default_write_timeout_ms(),
            write_max_pending: Self::default_write_max_pending(),
            write_max_pending_value_bytes: Self::default_write_max_pending_value_bytes(),
            write_max_value_bytes: Self::default_write_max_value_bytes(),
            cert_expiry_warn_days: Self::default_cert_expiry_warn_days(),
        }
    }
}

impl PluginConfig for OpcuaServerPluginConfig {}

#[derive(Default, Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropPolicy {
    #[default]
    DiscardOldest,
    DiscardNewest,
    BlockWithTimeout,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_accepts_canonical_array() {
        let json = serde_json::json!({
            "bind_addr": "0.0.0.0:4840",
            "advertised_endpoints": ["opc.tcp://192.168.1.10:4840/"],
            "application_uri": "urn:test",
            "product_uri": "urn:test",
            "namespace_uri": "urn:test:ns",
        });
        let cfg: OpcuaServerPluginConfig = serde_json::from_value(json).unwrap();
        assert_eq!(
            cfg.advertised_endpoints,
            vec!["opc.tcp://192.168.1.10:4840/".to_string()]
        );
    }

    #[test]
    fn config_rejects_noncanonical_certificate_configuration() {
        let base = serde_json::json!({
            "bind_addr": "0.0.0.0:4840",
            "advertised_endpoints": ["opc.tcp://gateway.local:4840/"],
            "application_uri": "urn:test",
            "product_uri": "urn:test",
            "namespace_uri": "urn:test:ns",
        });
        for (field, value) in [
            (
                "advertised_endpoints",
                serde_json::json!("[\"opc.tcp://gateway.local:4840/\"]"),
            ),
            ("advertised_endpoints", serde_json::Value::Null),
            (
                "trusted_client_certs",
                serde_json::json!("[\"certificate\"]"),
            ),
            ("trusted_client_certs", serde_json::Value::Null),
            (
                "legacy_certificate_list",
                serde_json::json!(["certificate"]),
            ),
        ] {
            let mut invalid = base.clone();
            invalid[field] = value;
            assert!(serde_json::from_value::<OpcuaServerPluginConfig>(invalid).is_err());
        }
    }

    #[test]
    fn config_rejects_non_string_elements_in_array() {
        let json = serde_json::json!({
            "bind_addr": "0.0.0.0:4840",
            "advertised_endpoints": [42],
            "application_uri": "urn:test",
            "product_uri": "urn:test",
            "namespace_uri": "urn:test:ns",
        });
        assert!(serde_json::from_value::<OpcuaServerPluginConfig>(json).is_err());
    }

    #[test]
    fn config_rejects_arbitrary_string_instead_of_endpoints() {
        let json = serde_json::json!({
            "bind_addr": "0.0.0.0:4840",
            "advertised_endpoints": "not json",
            "application_uri": "urn:test",
            "product_uri": "urn:test",
            "namespace_uri": "urn:test:ns",
        });
        let err = serde_json::from_value::<OpcuaServerPluginConfig>(json).unwrap_err();
        assert!(err.to_string().contains("expected a sequence"));
    }
}
