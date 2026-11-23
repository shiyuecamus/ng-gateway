//! Model converter for the OPC UA driver.
//!
//! Converts DB models (`ChannelModel`, `DeviceModel`, `PointModel`, `ActionModel`) into typed
//! runtime objects used by the driver implementation.
//!
//! IMPORTANT:
//! - Conversions MUST be deterministic.
//! - Conversions MUST NOT perform any network or blocking I/O.

use super::types::{
    OpcUaAction, OpcUaChannel, OpcUaChannelConfig, OpcUaDevice, OpcUaParameter, OpcUaPoint,
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{
        model::{ActionModel, ChannelModel, DeviceModel, PointModel},
        RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimePoint,
    },
    supervision::converter::SouthwardModelConverter,
};
use std::sync::Arc;

/// Default model converter for the OPC UA driver.
#[derive(Debug, Clone, Default)]
pub struct OpcUaConverter;

impl SouthwardModelConverter for OpcUaConverter {
    fn convert_runtime_channel(
        &self,
        channel: ChannelModel,
    ) -> DriverResult<Arc<dyn RuntimeChannel>> {
        let config: OpcUaChannelConfig =
            serde_json::from_value(channel.driver_config).map_err(|error| {
                DriverError::ConfigurationError(format!(
                    "Failed to deserialize OpcUaChannelConfig: {error}",
                ))
            })?;
        config.validate()?;
        Ok(Arc::new(OpcUaChannel {
            id: channel.id,
            name: channel.name,
            status: channel.status,
            driver_id: channel.driver_id,
            collection_type: channel.collection_type,
            report_type: channel.report_type,
            period: channel.period,
            connection_policy: channel.connection_policy,
            config,
        }))
    }

    fn convert_runtime_device(&self, device: DeviceModel) -> DriverResult<Arc<dyn RuntimeDevice>> {
        Ok(Arc::new(OpcUaDevice {
            id: device.id,
            channel_id: device.channel_id,
            device_name: device.device_name,
            device_type: device.device_type,
            status: device.status,
        }))
    }

    fn convert_runtime_point(&self, point: PointModel) -> DriverResult<Arc<dyn RuntimePoint>> {
        let driver_config = point.driver_config;
        let node_id = driver_config
            .get("nodeId")
            .and_then(|v| v.as_str())
            .ok_or(DriverError::ConfigurationError(
                "nodeId is required for OPC UA point".to_string(),
            ))?
            .parse()?;

        Ok(Arc::new(OpcUaPoint {
            id: point.id,
            device_id: point.device_id,
            name: point.name,
            key: point.key,
            r#type: point.r#type,
            data_type: point.data_type,
            access_mode: point.access_mode,
            unit: point.unit,
            min_value: point.min_value,
            max_value: point.max_value,
            transform: point.transform,
            node_id,
        }))
    }

    fn convert_runtime_action(&self, action: ActionModel) -> DriverResult<Arc<dyn RuntimeAction>> {
        let inputs = action
            .inputs
            .into_iter()
            .map(|input| {
                let driver_config = input.driver_config;
                let node_id = driver_config
                    .get("nodeId")
                    .and_then(|v| v.as_str())
                    .ok_or(DriverError::ConfigurationError(
                        "nodeId is required for OPC UA input".to_string(),
                    ))?
                    .parse()?;
                Ok(OpcUaParameter {
                    name: input.name,
                    key: input.key,
                    data_type: input.data_type,
                    required: input.required,
                    default_value: input.default_value,
                    max_value: input.max_value,
                    min_value: input.min_value,
                    transform: input.transform,
                    node_id,
                })
            })
            .collect::<DriverResult<Vec<OpcUaParameter>>>()?;

        Ok(Arc::new(OpcUaAction {
            id: action.id,
            device_id: action.device_id,
            name: action.name,
            command: action.command,
            input_parameters: inputs
                .into_iter()
                .map(|parameter| {
                    Arc::new(parameter) as Arc<dyn ng_gateway_sdk::southward::RuntimeParameter>
                })
                .collect(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::{ChannelModel, OpcUaChannel, OpcUaConverter, SouthwardModelConverter};
    use crate::metadata::build_metadata;
    use ng_gateway_runtime::admission::ByteBudget;
    use ng_gateway_sdk::{
        error::DriverError,
        southward::types::{CollectionType, ReportType, Status},
        ui_schema::Node,
    };
    use opcua_client::IdentityToken;
    use opcua_crypto::{
        create_signature_data, rsa_key::PrivateKey, verify_signature_data, SecurityPolicy,
        X509Data, X509,
    };
    use opcua_types::admission::DecodeScope;
    use pem_rfc7468::{encode_string, LineEnding};
    use serde_json::json;
    use std::sync::Arc;
    use zeroize::Zeroizing;

    /// Use the same stored channel model and declared form fields that feed the connector.
    fn certificate_channel(
        certificate: &str,
        private_key: &str,
    ) -> anyhow::Result<Arc<OpcUaChannel>> {
        let channel = OpcUaConverter.convert_runtime_channel(ChannelModel {
            id: 1,
            driver_id: 1,
            name: "Inline X.509 fixture".into(),
            collection_type: CollectionType::Collection,
            period: Some(1000),
            report_type: ReportType::Change,
            status: Status::Enabled,
            connection_policy: Default::default(),
            driver_config: json!({
                "applicationName": "Inline X.509 fixture",
                "applicationUri": "urn:ng:inline-x509",
                "url": "opc.tcp://localhost:4840/",
                "auth": {"kind": "certificate", "certificate": certificate, "private_key": private_key},
                "securityPolicy": 5,
                "securityMode": 3,
            }),
        })?;
        channel
            .downcast_arc::<OpcUaChannel>()
            .map_err(|_| anyhow::anyhow!("OPC UA fixture did not produce a typed channel"))
    }

    #[test]
    fn inline_x509_channel_checks_pair_before_native_signing() -> anyhow::Result<()> {
        let metadata = build_metadata();
        let certificate_case = metadata
            .channel
            .iter()
            .find_map(|node| match node {
                Node::Union(union) if union.discriminator == "auth.kind" => union
                    .mapping
                    .iter()
                    .find(|case| case.case_value.as_str() == Some("certificate")),
                _ => None,
            })
            .ok_or_else(|| anyhow::anyhow!("certificate authentication schema missing"))?;
        assert!(certificate_case
            .children
            .iter()
            .any(|node| matches!(node, Node::Field(field) if field.path == "auth.private_key")));

        let fixtures = ByteBudget::try_new(4 * 1024 * 1024)?;
        let fixture_scope = DecodeScope::new(&fixtures);
        let (cert, key) = X509::cert_and_pkey(
            &X509Data {
                key_size: 2048,
                common_name: "Inline X.509 fixture".into(),
                organization: "NG Gateway".into(),
                organizational_unit: "Test".into(),
                country: "US".into(),
                state: "Test".into(),
                alt_host_names: vec!["urn:ng:inline-x509".into(), "localhost".into()].into(),
                certificate_duration_days: 1,
            },
            fixture_scope.child()?,
        )?;
        let certificate_pem = encode_string("CERTIFICATE", LineEnding::LF, cert.as_der())?;
        let key_der = key.pkcs8_der(&fixture_scope)?;
        let key_pem = Zeroizing::new(encode_string("PRIVATE KEY", LineEnding::LF, &key_der)?);
        let other_key = PrivateKey::generate(2048, fixture_scope.child()?)?;
        assert!(!cert.matches_private_key(&other_key));
        let other_der = other_key.pkcs8_der(&fixture_scope)?;
        let other_pem = Zeroizing::new(encode_string("PRIVATE KEY", LineEnding::LF, &other_der)?);

        let original = ByteBudget::try_new(4 * 1024 * 1024)?;
        let baseline = original.used_bytes();
        let channel = certificate_channel(&certificate_pem, &key_pem)?;
        assert!(!format!("{:?}", channel.config.auth).contains("BEGIN PRIVATE KEY"));
        let serialized = serde_json::to_value(&channel.config.auth)?;
        assert!(serialized["private_key"].as_str() == Some(key_pem.as_str()));
        let identity = channel
            .config
            .auth
            .identity_token(DecodeScope::new(&original))?;
        let IdentityToken::X509(certificate, private_key) = identity else {
            anyhow::bail!("the channel did not build a certificate identity");
        };
        assert_eq!(certificate.as_der(), cert.as_der());
        let policy = SecurityPolicy::Aes256Sha256RsaPss;
        let nonce = [0x8b; 32];
        let signature = create_signature_data(
            &private_key,
            DecodeScope::new(&original),
            policy,
            cert.as_der(),
            &nonce,
        )?;
        verify_signature_data(
            &signature,
            DecodeScope::new(&original),
            policy,
            &certificate,
            &cert,
            &nonce,
        )?;
        drop((signature, certificate, private_key));
        assert_eq!(original.used_bytes(), baseline);

        let channel = certificate_channel(&certificate_pem, &other_pem)?;
        assert!(matches!(
            channel.config.auth.identity_token(DecodeScope::new(&original)),
            Err(DriverError::ConfigurationError(reason))
                if reason == "OPC UA user certificate and private key do not match"
        ));
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }
}
