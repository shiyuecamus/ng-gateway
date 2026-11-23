//! OPC UA Server model conversion implementation (low-frequency path).
//!
//! This module implements `NorthwardModelConverter` for OPC UA Server, converting JSON config into a
//! typed, downcastable `PluginConfig` object. This MUST be deterministic and MUST NOT perform
//! any network or blocking I/O.

use super::{
    config::OpcuaServerPluginConfig, pki::CertIntent, protocol::validate_advertised_endpoints,
    server::validate_trusted_client_certs,
};
use ng_gateway_sdk::{
    error::{NorthwardError, NorthwardResult},
    northward::PluginConfig,
    supervision::converter::NorthwardModelConverter,
};
use std::sync::Arc;

/// OPC UA Server default model converter.
#[derive(Debug, Clone, Default)]
pub struct OpcuaServerConverter;

impl NorthwardModelConverter for OpcuaServerConverter {
    fn convert_plugin_config(
        &self,
        config: serde_json::Value,
    ) -> NorthwardResult<Arc<dyn PluginConfig>> {
        let mut config: OpcuaServerPluginConfig =
            serde_json::from_value(config).map_err(|e| NorthwardError::SerializationError {
                reason: e.to_string(),
            })?;
        config.validate_resource_limits()?;
        validate_trusted_client_certs(&mut config.trusted_client_certs)?;
        Ok(Arc::new(config))
    }

    fn validate_config_transition(
        &self,
        previous: &dyn PluginConfig,
        candidate: &dyn PluginConfig,
    ) -> NorthwardResult<()> {
        let previous = previous
            .downcast_ref::<OpcuaServerPluginConfig>()
            .ok_or_else(|| NorthwardError::ConfigurationError {
                message: "previous OPC UA Server config has the wrong type".into(),
            })?;
        let candidate = candidate
            .downcast_ref::<OpcuaServerPluginConfig>()
            .ok_or_else(|| NorthwardError::ConfigurationError {
                message: "candidate OPC UA Server config has the wrong type".into(),
            })?;
        let previous_endpoints = validate_advertised_endpoints(&previous.advertised_endpoints)?;
        let candidate_endpoints = validate_advertised_endpoints(&candidate.advertised_endpoints)?;
        let old_identity = CertIntent::new(&previous.application_uri, &previous_endpoints);
        let new_identity = CertIntent::new(&candidate.application_uri, &candidate_endpoints);
        if old_identity.hash() != new_identity.hash() {
            return Err(NorthwardError::ConfigurationError {
                message: "OPC UA application identity changed; stage a new certificate and customer trust before activation".into(),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn certificate_identity_change_requires_staged_rotation_before_old_instance_stops(
    ) -> NorthwardResult<()> {
        let converter = OpcuaServerConverter;
        let previous = OpcuaServerPluginConfig {
            advertised_endpoints: vec!["opc.tcp://gateway.local:4840/".into()],
            ..Default::default()
        };
        let mut candidate = previous.clone();
        candidate.cert_expiry_warn_days = 10;
        converter.validate_config_transition(&previous, &candidate)?;

        candidate.application_uri = "urn:ng:opcua-server:new".into();
        assert!(converter
            .validate_config_transition(&previous, &candidate)
            .is_err());
        candidate.application_uri = previous.application_uri.clone();
        candidate.advertised_endpoints = vec!["opc.tcp://new-interface.local:4840/".into()];
        assert!(converter
            .validate_config_transition(&previous, &candidate)
            .is_err());
        let mut malformed = previous;
        malformed.trusted_client_certs = vec!["not-a-certificate".into()];
        let raw = serde_json::to_value(malformed).map_err(|error| {
            NorthwardError::SerializationError {
                reason: error.to_string(),
            }
        })?;
        assert!(converter.convert_plugin_config(raw).is_err());
        Ok(())
    }
}
