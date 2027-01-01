//! Exact server-certificate pins for one OPC UA channel.

use crate::types::{OpcUaChannelConfig, SecurityMode};
use cap_fs_ext::DirExt;
use cap_std::{ambient_authority, fs::Dir};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    installation::InstallationRoot,
};
use opcua_crypto::{CertificatePinLimits, CertificatePins};
use opcua_types::admission::DecodeScope;
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    fs::{self, Permissions},
    io::ErrorKind as StdErrorKind,
    path::{Path, PathBuf},
};

const MAX_CERTIFICATES: usize = 16;
const MAX_TOTAL_CERT_BYTES: usize = 1024 * 1024;

fn invalid(reason: impl Into<String>) -> DriverError {
    DriverError::ConfigurationError(reason.into())
}

pub(crate) fn parse_pins(
    config: &OpcUaChannelConfig,
    scope: DecodeScope,
) -> DriverResult<CertificatePins> {
    config.validate_security()?;
    let secure = config.security_mode != SecurityMode::None;
    if secure && config.trusted_server_certs.is_empty() {
        return Err(invalid(
            "secure OPC UA channels require explicit trustedServerCerts pins",
        ));
    }
    if !secure && !config.trusted_server_certs.is_empty() {
        return Err(invalid(
            "SecurityMode=None cannot carry unused trustedServerCerts pins",
        ));
    }
    if config.trusted_server_certs.len() > MAX_CERTIFICATES {
        return Err(invalid("too many trustedServerCerts pins"));
    }

    CertificatePins::parse(
        &config.trusted_server_certs,
        CertificatePinLimits {
            certificates: MAX_CERTIFICATES,
            total_bytes: MAX_TOTAL_CERT_BYTES,
        },
        scope,
    )
    .map_err(|error| invalid(format!("trustedServerCerts: {error}")))
}

/// Application identities are installation-scoped. Lab and production trust lists
/// stay separate even when they deliberately use the same application certificate.
pub(super) fn application(
    installation: &InstallationRoot,
    config: &OpcUaChannelConfig,
) -> DriverResult<PathBuf> {
    let digest = Sha256::digest(config.application_uri.as_bytes());
    let key = format!("application-{}", hex::encode(digest));
    let mut path = installation.path().to_path_buf();
    let mut dir = Dir::open_ambient_dir(&path, ambient_authority())
        .map_err(|_| invalid("OPC UA installation directory unavailable"))?;
    for part in ["pki", "opcua-client", key.as_str()] {
        if let Err(error) = dir.create_dir(part) {
            if error.kind() != StdErrorKind::AlreadyExists {
                return Err(invalid("cannot create OPC UA application directory"));
            }
        }
        dir = dir
            .open_dir_nofollow(part)
            .map_err(|_| invalid("unsafe OPC UA application directory"))?;
        path.push(part);
    }
    #[cfg(unix)]
    fs::set_permissions(&path, Permissions::from_mode(0o700))
        .map_err(|_| invalid("cannot protect application certificate store"))?;
    for (directory, file) in [("own", "cert.der"), ("private", "private.pem")] {
        let child = match dir.open_dir_nofollow(directory) {
            Ok(d) => d,
            Err(e) if e.kind() == StdErrorKind::NotFound => continue,
            Err(_) => return Err(invalid("unsafe OPC UA identity directory")),
        };
        match child.symlink_metadata(file) {
            Ok(meta) if meta.is_file() => {}
            Err(e) if e.kind() == StdErrorKind::NotFound => {}
            _ => return Err(invalid("unsafe OPC UA application certificate or key")),
        }
    }
    Ok(path)
}

/// Materialize the configured pins as the only trusted certificates for a
/// channel. A new client reads the directory only after replacement completes.
pub(super) fn prepare(
    installation_root: &InstallationRoot,
    channel_id: i32,
    config: &OpcUaChannelConfig,
    scope: DecodeScope,
) -> DriverResult<PathBuf> {
    // The upstream client reuses an existing application certificate without
    // checking its URI. An identity change therefore gets a new private store.
    let mut digest = Sha256::new();
    digest.update(b"opcua-client-identity:boot\n");
    digest.update(config.application_uri.len().to_le_bytes());
    digest.update(config.application_uri.as_bytes());
    digest.update(config.application_name.as_bytes());
    let root = installation_root.resolve(format!(
        "pki/opcua-client/channel-{channel_id}/identity-{}",
        hex::encode(digest.finalize())
    ));
    prepare_at(&root, config, scope)?;
    Ok(root)
}

pub(crate) fn prepare_at(
    root: &Path,
    config: &OpcUaChannelConfig,
    scope: DecodeScope,
) -> DriverResult<()> {
    let pins = parse_pins(config, scope)?;
    fs::create_dir_all(root)
        .map_err(|error| invalid(format!("cannot create OPC UA PKI directory: {error}")))?;
    let metadata = fs::symlink_metadata(root)
        .map_err(|error| invalid(format!("cannot inspect OPC UA PKI directory: {error}")))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(invalid("OPC UA PKI directory is not a real directory"));
    }
    #[cfg(unix)]
    {
        fs::set_permissions(root, Permissions::from_mode(0o700))
            .map_err(|error| invalid(format!("cannot restrict OPC UA PKI directory: {error}")))?;
    }
    let rejected = root.join("rejected");
    fs::create_dir_all(&rejected)
        .map_err(|error| invalid(format!("cannot create OPC UA rejected store: {error}")))?;

    let stage = tempfile::tempdir_in(root)
        .map_err(|error| invalid(format!("cannot stage OPC UA trust list: {error}")))?;
    for (filename, certificate) in pins.iter() {
        fs::write(stage.path().join(filename), certificate.as_der())
            .map_err(|error| invalid(format!("cannot stage OPC UA certificate pin: {error}")))?;
    }

    let trusted = root.join("trusted");
    if let Ok(metadata) = fs::symlink_metadata(&trusted) {
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(invalid("OPC UA trusted store is not a regular directory"));
        }
    }

    // The underlying stack consults rejected/ before trusted/. Explicitly
    // approved pins must leave rejected/ before a connection can validate.
    for (filename, _) in pins.iter() {
        let prior_rejection = rejected.join(filename);
        if prior_rejection.exists() {
            fs::remove_file(&prior_rejection).map_err(|error| {
                invalid(format!(
                    "cannot clear prior OPC UA certificate rejection: {error}"
                ))
            })?;
        }
    }

    let backup = if trusted.exists() {
        let backup = tempfile::tempdir_in(root)
            .map_err(|error| invalid(format!("cannot stage prior OPC UA trust list: {error}")))?;
        fs::remove_dir(backup.path())
            .map_err(|error| invalid(format!("cannot prepare OPC UA trust backup: {error}")))?;
        fs::rename(&trusted, backup.path())
            .map_err(|error| invalid(format!("cannot move prior OPC UA trust list: {error}")))?;
        Some(backup)
    } else {
        None
    };

    if let Err(error) = fs::rename(stage.path(), &trusted) {
        if let Some(ref backup) = backup {
            fs::rename(backup.path(), &trusted).map_err(|restore_error| {
                invalid(format!(
                    "OPC UA trust replacement failed: {error}; restoration failed: {restore_error}"
                ))
            })?;
        }
        return Err(invalid(format!("OPC UA trust replacement failed: {error}")));
    }
    if let Some(backup) = backup {
        backup
            .close()
            .map_err(|error| invalid(format!("cannot remove prior OPC UA trust list: {error}")))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::SecurityPolicy;
    use ::base64::engine::general_purpose;
    use base64::Engine as _;
    use ng_gateway_runtime::admission::ByteBudget;
    use ng_gateway_sdk::southward::opcua_client::Authentication;
    use opcua_client::{services::subscriptions::PublishLimits, transport::admission::RequestSend};
    use opcua_crypto::{CertificateStore, SecurityPolicy as UaSecurityPolicy, X509Data, X509};
    use opcua_types::{ApplicationDescription, ApplicationType, ContextOwned};
    use std::error::Error as StdError;

    fn fixture_scope() -> DecodeScope {
        DecodeScope::new(&{
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        })
    }

    fn certificate(path: &Path, uri: &str, budget: &ByteBudget) -> Result<X509, Box<dyn StdError>> {
        let description = ApplicationDescription {
            application_uri: uri.into(),
            product_uri: uri.into(),
            application_name: uri.into(),
            application_type: ApplicationType::Server,
            ..Default::default()
        };
        let data: X509Data = (description, Some(vec!["127.0.0.1".into()])).into();
        let (_, cert, key) = CertificateStore::new_with_x509_data(
            path,
            false,
            None,
            None,
            Some(data),
            budget.clone(),
        );
        if key.is_none() {
            return Err("certificate fixture did not create a key".into());
        }
        cert.ok_or_else(|| "certificate fixture did not create a certificate".into())
    }

    fn config() -> OpcUaChannelConfig {
        OpcUaChannelConfig {
            application_name: "test".into(),
            application_uri: "urn:test".into(),
            url: "opc.tcp://127.0.0.1:4840".into(),
            server_uri: None,
            client_certificate_sha256: None,
            auth: Authentication::Anonymous,
            security_policy: SecurityPolicy::Basic256Sha256,
            security_mode: SecurityMode::SignAndEncrypt,
            trusted_server_certs: Vec::new(),
            session_timeout: 30_000,
            keep_alive_interval: 30_000,
            max_failed_keep_alive_count: 3,
            subscribe_batch_size: 10,
            sampling_interval_ms: 500,
            publishing_interval_ms: 500,
            monitored_queue_size: 1,
            discard_oldest: true,
            max_concurrent_reads: 4,
            max_pending_service_requests: RequestSend::DEFAULT_SERVICE_LIMIT,
            max_pending_publish_requests: PublishLimits::DEFAULT_MAX_PENDING_REQUESTS,
            max_timeouts: 3,
        }
    }

    #[test]
    fn secure_channel_rejects_implicit_trust_and_malformed_pins() {
        let mut config = config();
        assert!(parse_pins(&config, fixture_scope()).is_err());
        config.trusted_server_certs.push("not a certificate".into());
        assert!(parse_pins(&config, fixture_scope()).is_err());
        config.security_policy = SecurityPolicy::None;
        assert!(parse_pins(&config, fixture_scope()).is_err());
        config.security_mode = SecurityMode::None;
        assert!(parse_pins(&config, fixture_scope()).is_err());
        config.trusted_server_certs.clear();
        assert!(config.validate().is_ok());
        assert!(parse_pins(&config, fixture_scope()).is_ok());
    }

    #[test]
    fn channel_policy_is_checked_before_pin_parsing() -> Result<(), Box<dyn StdError>> {
        let mut wire = serde_json::to_value(config())?;
        for (code, expected) in [(1, "Basic128Rsa15"), (2, "Basic256"), (6, "Unknown")] {
            wire["securityPolicy"] = code.into();
            let channel: OpcUaChannelConfig = serde_json::from_value(wire.clone())?;
            let reason = format!("deprecated or unsupported OPC UA security policy: {expected}");
            assert!(matches!(channel.validate(),
                Err(DriverError::ConfigurationError(message)) if message == reason));
            assert!(matches!(parse_pins(&channel, fixture_scope()),
                Err(DriverError::ConfigurationError(message)) if message == reason));
        }
        for code in [3, 4, 5] {
            wire["securityPolicy"] = code.into();
            let channel: OpcUaChannelConfig = serde_json::from_value(wire.clone())?;
            channel.validate()?;
            assert!(matches!(parse_pins(&channel, fixture_scope()),
                Err(DriverError::ConfigurationError(message)) if message.contains("require explicit trustedServerCerts")));
        }
        Ok(())
    }

    #[test]
    fn exact_pin_replacement_revokes_old_certificate_and_clears_approved_rejection(
    ) -> Result<(), Box<dyn StdError>> {
        let dir = tempfile::tempdir()?;
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(ContextOwned::DEFAULT_ALLOCATION_BYTES)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let first = certificate(&dir.path().join("first"), "urn:server:first", &budget)?;
        let second = certificate(&dir.path().join("second"), "urn:server:second", &budget)?;
        let root = dir.path().join("channel");
        fs::create_dir_all(root.join("rejected"))?;
        let first_name = CertificateStore::cert_file_name(&first)?;
        fs::write(
            root.join("rejected").join(first_name.as_str()),
            first.as_der(),
        )?;

        let mut config = config();
        config.trusted_server_certs = vec![general_purpose::STANDARD.encode(first.as_der())];
        prepare_at(&root, &config, fixture_scope())?;
        assert!(!root.join("rejected").join(first_name.as_str()).exists());
        let store = CertificateStore::new(&root, budget.clone());
        store.validate_application_instance_cert(
            &first,
            UaSecurityPolicy::Basic256Sha256,
            Some("127.0.0.1"),
            Some("urn:server:first"),
        )?;
        assert!(store
            .validate_application_instance_cert(
                &second,
                UaSecurityPolicy::Basic256Sha256,
                Some("127.0.0.1"),
                Some("urn:server:second"),
            )
            .is_err());

        config.trusted_server_certs = vec![general_purpose::STANDARD.encode(second.as_der())];
        prepare_at(&root, &config, fixture_scope())?;
        let store = CertificateStore::new(&root, budget.clone());
        assert!(!root.join("trusted").join(first_name.as_str()).exists());
        assert!(store
            .validate_application_instance_cert(
                &first,
                UaSecurityPolicy::Basic256Sha256,
                Some("127.0.0.1"),
                Some("urn:server:first"),
            )
            .is_err());
        store.validate_application_instance_cert(
            &second,
            UaSecurityPolicy::Basic256Sha256,
            Some("127.0.0.1"),
            Some("urn:server:second"),
        )?;

        config.trusted_server_certs = vec!["invalid".into()];
        assert!(prepare_at(&root, &config, fixture_scope()).is_err());
        store.validate_application_instance_cert(
            &second,
            UaSecurityPolicy::Basic256Sha256,
            Some("127.0.0.1"),
            Some("urn:server:second"),
        )?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn client_store_is_owner_only() -> Result<(), Box<dyn StdError>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("channel");
        let mut config = config();
        config.security_policy = SecurityPolicy::None;
        config.security_mode = SecurityMode::None;
        prepare_at(&root, &config, fixture_scope())?;
        assert_eq!(fs::metadata(root)?.permissions().mode() & 0o777, 0o700);
        Ok(())
    }
}
