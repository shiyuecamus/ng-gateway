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
use crate::{handle::method, node_ref::OpcUaNodeRef};
use ng_gateway_models::control::method::ActionTarget;
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{
        model::{ActionModel, ChannelModel, DeviceModel, PointModel},
        RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    supervision::converter::SouthwardModelConverter,
};
use serde_json::Value as JsonValue;
use std::sync::Arc;

/// Default model converter for the OPC UA driver.
#[derive(Debug, Clone, Default)]
pub struct OpcUaConverter;

/// One strict destination grammar for point and action configuration.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Destination {
    node_id: String,
}

impl Destination {
    fn bind(value: JsonValue) -> DriverResult<OpcUaNodeRef> {
        let config: Self = serde_json::from_value(value)
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
        config
            .node_id
            .parse::<OpcUaNodeRef>()
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))
    }
}

impl SouthwardModelConverter for OpcUaConverter {
    fn convert_runtime_channel(
        &self,
        channel: ChannelModel,
    ) -> DriverResult<Arc<dyn RuntimeChannel>> {
        let config: OpcUaChannelConfig =
            serde_json::from_value(channel.driver_config).map_err(|_| {
                DriverError::ConfigurationError(
                    "Invalid OPC UA configuration or credential reference".into(),
                )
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
        let node_id = Destination::bind(point.driver_config)?;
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
        if let ActionTarget::OpcuaMethod(binding) = &action.target {
            if !action.inputs.is_empty() {
                return Err(DriverError::ValidationError(
                    "a Method cannot carry parameter write destinations".into(),
                ));
            }
            method::validate(binding)?;
        }
        let inputs = action
            .inputs
            .into_iter()
            .map(|input| {
                let node_id = Destination::bind(input.driver_config)?;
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
            target: action.target,
            input_parameters: inputs
                .into_iter()
                .map(|parameter| Arc::new(parameter) as Arc<dyn RuntimeParameter>)
                .collect(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::{ChannelModel, OpcUaChannel, OpcUaConverter, SouthwardModelConverter};
    use crate::{credential, metadata::build_metadata};
    use anyhow::Result as AnyhowResult;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use ng_gateway_runtime::admission::ByteBudget;
    use ng_gateway_sdk::{
        admission::ByteBudget as SdkBudget,
        error::DriverError,
        installation::InstallationRoot,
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
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    #[cfg(unix)]
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::{
        fs::{self, Permissions},
        path::Path,
        sync::Arc,
    };
    use zeroize::Zeroizing;

    fn write_profile(directory: &Path, certificate: &X509, user: Value) -> AnyhowResult<String> {
        let path = directory.join("credentials/opcua");
        fs::create_dir_all(&path)?;
        let content = Zeroizing::new(serde_json::to_vec(&json!({
            "nonce":"09".repeat(32),"serverUri":"urn:ng:server","applicationUri":"urn:ng:client",
            "url":"opc.tcp://localhost:4840/","securityPolicy":5,
            "serverCertificateSha256":hex::encode(Sha256::digest(certificate.as_der())),
            "identity":user
        }))?);
        let id = hex::encode(Sha256::digest(content.as_slice()));
        let file = path.join(format!("{id}.json"));
        fs::write(&file, content.as_slice())?;
        #[cfg(unix)]
        fs::set_permissions(&file, Permissions::from_mode(0o600))?;
        Ok(id)
    }

    /// Exercise the exact stored shape used by both final publication and isolation.
    fn credential_channel(server: &X509, auth: Value) -> AnyhowResult<Arc<OpcUaChannel>> {
        let channel = OpcUaConverter.convert_runtime_channel(ChannelModel {
            id: 1,
            driver_id: 1,
            name: "Local X.509 fixture".into(),
            collection_type: CollectionType::Collection,
            period: Some(1000),
            report_type: ReportType::Change,
            status: Status::Enabled,
            connection_policy: Default::default(),
            driver_config: json!({
                "applicationName": "Local X.509 fixture",
                "applicationUri": "urn:ng:client",
                "url": "opc.tcp://localhost:4840/",
                "auth":auth,
                "serverUri":"urn:ng:server",
                "trustedServerCerts":[STANDARD.encode(server.as_der())],
                "securityPolicy": 5,
                "securityMode": 3,
            }),
        })?;
        channel
            .downcast_arc::<OpcUaChannel>()
            .map_err(|_| anyhow::anyhow!("OPC UA fixture did not produce a typed channel"))
    }

    #[test]
    fn restricted_profile_checks_destination_and_key_pair_before_native_signing() -> AnyhowResult<()>
    {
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
            .any(|node| matches!(node, Node::Field(field) if field.path == "auth.credentialRef")));

        let fixtures = ByteBudget::try_new(4 * 1024 * 1024)?;
        let fixture_scope = DecodeScope::new(&fixtures);
        let (cert, key) = X509::cert_and_pkey(
            &X509Data {
                key_size: 2048,
                common_name: "Local X.509 fixture".into(),
                organization: "NG Gateway".into(),
                organizational_unit: "Test".into(),
                country: "US".into(),
                state: "Test".into(),
                alt_host_names: vec!["urn:ng:client".into(), "localhost".into()].into(),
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

        let (server, _server_key) = X509::cert_and_pkey(
            &X509Data {
                key_size: 2048,
                common_name: "Local UA server".into(),
                organization: "Test".into(),
                organizational_unit: "Server".into(),
                state: "Test".into(),
                country: "US".into(),
                alt_host_names: X509Data::alt_host_names(
                    "urn:ng:server",
                    Some(vec!["localhost".into()]),
                    false,
                    false,
                    false,
                ),
                certificate_duration_days: 1,
            },
            fixture_scope.child()?,
        )?;
        server.validate_application_uri("urn:ng:server")?;
        server.validate_hostname("localhost")?;
        let original = ByteBudget::try_new(8 * 1024 * 1024)?;
        let directory = tempfile::tempdir()?;
        let root = InstallationRoot::new(directory.path(), &SdkBudget::try_new(4096)?)?;
        let user = |key: &str| json!({"kind":"certificate","certificate":certificate_pem,"privateKey":key});
        let reference = write_profile(directory.path(), &server, user(&key_pem))?;
        let channel = credential_channel(
            &server,
            json!({"kind":"certificate","credentialRef":reference}),
        )?;
        assert!(!format!("{:?}", channel.config.auth).contains("BEGIN PRIVATE KEY"));
        let serialized = serde_json::to_value(channel.config.auth)?;
        assert_eq!(
            serialized,
            json!({"kind":"certificate","credentialRef":reference})
        );
        assert!(credential_channel(&server, user(&key_pem)).is_err());
        assert!(credential_channel(
            &server,
            json!({"kind":"userPassword","credentialRef":reference,
                    "password":"must-be-refused"})
        )
        .is_err());
        let baseline = original.used_bytes();
        let identity = credential::load(&root, &channel.config, &original)?;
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

        let mut moved = channel.config.clone();
        moved.url = "opc.tcp://localhost:4841/".into();
        assert!(credential::load(&root, &moved, &original).is_err());
        moved = channel.config.clone();
        moved.server_uri = Some("urn:ng:other".into());
        assert!(credential::load(&root, &moved, &original).is_err());
        moved = channel.config.clone();
        moved.trusted_server_certs = vec![STANDARD.encode(cert.as_der())];
        assert!(credential::load(&root, &moved, &original).is_err());
        let path = directory
            .path()
            .join(format!("credentials/opcua/{reference}.json"));
        let replacement = directory.path().join("outside");
        fs::rename(&path, &replacement)?;
        #[cfg(unix)]
        {
            symlink(&replacement, &path)?;
            assert!(credential::load(&root, &channel.config, &original).is_err());
            fs::remove_file(&path)?;
            fs::set_permissions(&replacement, Permissions::from_mode(0o644))?;
            fs::rename(&replacement, &path)?;
            assert!(credential::load(&root, &channel.config, &original).is_err());
            fs::set_permissions(&path, Permissions::from_mode(0o600))?;
        }
        fs::write(&path, b"{}")?;
        assert!(credential::load(&root, &channel.config, &original).is_err());
        let other = write_profile(directory.path(), &server, user(&other_pem))?;
        let channel =
            credential_channel(&server, json!({"kind":"certificate","credentialRef":other}))?;
        assert!(matches!(
            credential::load(&root,&channel.config,&original),
            Err(DriverError::ConfigurationError(reason))
                if reason == "OPC UA user certificate and private key do not match"
        ));
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }
}
