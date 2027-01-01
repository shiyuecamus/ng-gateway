//! Destination-bound user credentials. Only the installation owns private profiles.
//! The directory is never enumerated, and neither file contents nor parser errors are logged.

use super::{
    connector::TRUST_PREPARATION,
    trust,
    types::{OpcUaChannel, OpcUaChannelConfig, SecurityMode, SecurityPolicy},
};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
#[cfg(unix)]
use cap_std::fs::{MetadataExt, OpenOptionsExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions},
};
use chrono::Utc;
use ng_gateway_plugin_runtime::budget::native_budget;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    engineering::AssetDigest,
    error::{DriverError, DriverResult},
    installation::InstallationRoot,
    southward::{
        opcua_client::Authentication,
        preparation::{Context, Resources},
        RuntimeChannel,
    },
};
use opcua_client::IdentityToken;
use opcua_crypto::{rsa_key::PrivateKey, secret::SecretBytes, X509};
use opcua_types::{admission::DecodeScope, EndpointDescription, UserTokenType};
use rustix::{fs::OFlags, process};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{io::Read, sync::Arc, time::Duration};
use tokio::{
    runtime::{Handle, RuntimeFlavor},
    task, time,
};
use url::Url;
use zeroize::Zeroizing;

/// At most one file is processed in the driver trust lane. The host also accounts for
/// parsing buffers, admitted cryptographic structures and re-verification before commit.
const MAX_PROFILE: usize = 256 * 1024;
pub(super) const MATERIAL_BYTES: usize = 8 * 1024 * 1024;

fn invalid(reason: &'static str) -> DriverError {
    DriverError::ConfigurationError(reason.into())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Envelope {
    // A non-public random salt prevents the reference from being an unsalted password digest.
    nonce: Zeroizing<String>,
    url: String,
    application_uri: String,
    server_uri: String,
    security_policy: SecurityPolicy,
    server_certificate_sha256: AssetDigest,
    identity: Secret,
}

#[derive(Deserialize)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    tag = "kind",
    deny_unknown_fields
)]
enum Secret {
    UserPassword {
        username: Zeroizing<String>,
        password: Zeroizing<String>,
    },
    IssuedToken {
        token: Zeroizing<String>,
    },
    Certificate {
        certificate: String,
        private_key: Zeroizing<String>,
    },
}

fn read(root: &InstallationRoot, reference: AssetDigest) -> DriverResult<Zeroizing<Vec<u8>>> {
    let denied = || invalid("OPC UA local credential is unavailable or has unsafe permissions");
    let mut directory =
        Dir::open_ambient_dir(root.path(), ambient_authority()).map_err(|_| denied())?;
    for component in ["credentials", "opcua"] {
        directory = directory
            .open_dir_nofollow(component)
            .map_err(|_| denied())?;
        #[cfg(unix)]
        {
            let metadata = directory.dir_metadata().map_err(|_| denied())?;
            if metadata.mode() & 0o022 != 0 || !owned(metadata.uid()) {
                return Err(denied());
            }
        }
    }
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    options.custom_flags(OFlags::NONBLOCK.bits() as i32);
    let file = directory
        .open_with(format!("{reference}.json"), &options)
        .map_err(|_| denied())?;
    let metadata = file.metadata().map_err(|_| denied())?;
    #[cfg(unix)]
    if metadata.mode() & 0o077 != 0 || metadata.nlink() != 1 || !owned(metadata.uid()) {
        return Err(denied());
    }
    let len = usize::try_from(metadata.len()).map_err(|_| denied())?;
    if !metadata.is_file() || len == 0 || len > MAX_PROFILE {
        return Err(denied());
    }
    let mut bytes = Zeroizing::new(Vec::with_capacity(len + 1));
    file.take(len as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| denied())?;
    if bytes.len() != len
        || <[u8; 32]>::from(Sha256::digest(bytes.as_slice())) != <[u8; 32]>::from(reference)
    {
        return Err(invalid("OPC UA local credential identity changed"));
    }
    Ok(bytes)
}

#[cfg(unix)]
fn owned(uid: u32) -> bool {
    uid == 0 || uid == process::geteuid().as_raw()
}

impl Envelope {
    fn identity(
        self,
        config: &OpcUaChannelConfig,
        certificate: &X509,
        scope: DecodeScope,
    ) -> DriverResult<IdentityToken> {
        let denied = || {
            invalid(
                "OPC UA credential does not cover this identity, server certificate and endpoint",
            )
        };
        if self.nonce.len() != 64
            || !self.nonce.bytes().all(|b| b.is_ascii_hexdigit())
            || self.nonce.bytes().all(|b| b == b'0')
            || self.url != config.url
            || self.server_uri != config.server_uri.as_deref().ok_or_else(denied)?
            || self.application_uri != config.application_uri
            || self.security_policy != config.security_policy
            || config.security_mode != SecurityMode::SignAndEncrypt
            || <[u8; 32]>::from(self.server_certificate_sha256)
                != <[u8; 32]>::from(Sha256::digest(certificate.as_der()))
        {
            return Err(denied());
        }
        let now = Utc::now();
        certificate.validate_time(&now).map_err(|_| denied())?;
        certificate
            .validate_application_uri(&self.server_uri)
            .map_err(|_| denied())?;
        let url = Url::parse(&self.url).map_err(|_| denied())?;
        let host = url
            .host_str()
            .ok_or_else(denied)?
            .trim_start_matches('[')
            .trim_end_matches(']');
        certificate.validate_hostname(host).map_err(|_| denied())?;
        match (config.auth, self.identity) {
            (Authentication::UserPassword { .. }, Secret::UserPassword { username, password })
                if (1..=256).contains(&username.len())
                    && (1..=4096).contains(&password.len())
                    && !username.chars().any(char::is_control)
                    && !password.contains('\0') =>
            {
                Ok(IdentityToken::new_user_name(
                    username.as_str(),
                    password.as_str(),
                ))
            }
            (Authentication::IssuedToken { .. }, Secret::IssuedToken { token })
                if !token.is_empty() =>
            {
                let bytes = SecretBytes::from_base64(&token, scope).map_err(|_| denied())?;
                Ok(IdentityToken::new_issued_token(bytes))
            }
            (
                Authentication::Certificate { .. },
                Secret::Certificate {
                    certificate,
                    private_key,
                },
            ) => {
                let cert = X509::from_pem(
                    certificate.as_bytes(),
                    scope.child().map_err(|_| DriverError::DataAdmission)?,
                )
                .map_err(|_| denied())?;
                let key =
                    PrivateKey::from_pem(private_key.as_bytes(), scope).map_err(|_| denied())?;
                if !cert.matches_private_key(&key) {
                    return Err(invalid(
                        "OPC UA user certificate and private key do not match",
                    ));
                }
                if !(2048..=8192).contains(&key.bit_length()) {
                    return Err(denied());
                }
                cert.validate_time(&now).map_err(|_| denied())?;
                Ok(IdentityToken::new_x509(cert, key))
            }
            _ => Err(denied()),
        }
    }
}

/// Check the advertised token type without opening a local user profile.
pub(super) fn offered(endpoint: &EndpointDescription, auth: Authentication) -> bool {
    let expected = match auth {
        Authentication::Anonymous => UserTokenType::Anonymous,
        Authentication::UserPassword { .. } => UserTokenType::UserName,
        Authentication::IssuedToken { .. } => UserTokenType::IssuedToken,
        Authentication::Certificate { .. } => UserTokenType::Certificate,
    };
    match endpoint.user_identity_tokens.as_deref() {
        None => expected == UserTokenType::Anonymous,
        Some(policies) => policies.iter().any(|p| p.token_type == expected),
    }
}

/// The caller owns a bounded blocking trust-preparation slot. No endpoint discovery
/// service needs the secret. Only validation and session creation materialize it.
pub(super) fn load(
    root: &InstallationRoot,
    config: &OpcUaChannelConfig,
    budget: &ByteBudget,
) -> DriverResult<IdentityToken> {
    let pins = trust::parse_pins(config, DecodeScope::new(budget))?;
    let Some(reference) = config.auth.reference() else {
        return Ok(IdentityToken::Anonymous);
    };
    let _storage = budget
        .reserve(MAX_PROFILE * 4)
        .ok_or(DriverError::DataAdmission)?;
    let cert = pins
        .iter()
        .next()
        .filter(|_| pins.iter().len() == 1)
        .ok_or_else(|| invalid("OPC UA identity requires exactly one server certificate"))?
        .1;
    let original = read(root, reference)?;
    let profile: Envelope = serde_json::from_slice(&original)
        .map_err(|_| invalid("invalid OPC UA credential profile"))?;
    profile.identity(config, cert, DecodeScope::new(budget))
}

/// Hold the reviewed non-secret config in its original storage. Compare typed values
/// exactly. Secret material is reopened against the reference on every new session.
pub(super) struct Policy {
    source: Arc<dyn RuntimeChannel>,
}

impl Policy {
    pub(super) fn required(config: &OpcUaChannelConfig) -> bool {
        config.auth.reference().is_some()
            || config.security_mode != SecurityMode::None
            || !config.trusted_server_certs.is_empty()
    }

    pub(super) async fn compile(context: Context) -> DriverResult<Option<Arc<dyn Resources>>> {
        let channel = context
            .channel
            .downcast_ref::<OpcUaChannel>()
            .ok_or_else(|| invalid("missing OPC UA policy"))?;
        if !Self::required(&channel.config) {
            return Ok(None);
        }
        let policy = Self {
            source: Arc::clone(&context.channel),
        };
        policy.verify(context).await?;
        Ok(Some(Arc::new(policy)))
    }
}

#[async_trait::async_trait]
impl Resources for Policy {
    fn retained_bytes(&self) -> usize {
        MATERIAL_BYTES
    }
    fn accepts(&self, channel: &dyn RuntimeChannel) -> bool {
        matches!((self.source.downcast_ref::<OpcUaChannel>(),channel.downcast_ref::<OpcUaChannel>()),
            (Some(a),Some(b)) if a.config==b.config)
    }
    async fn verify(&self, context: Context) -> DriverResult<()> {
        context.check()?;
        if !self.accepts(context.channel.as_ref()) {
            return Err(invalid("OPC UA policy changed"));
        }
        let channel = context
            .channel
            .downcast_ref::<OpcUaChannel>()
            .ok_or_else(|| invalid("missing OPC UA channel"))?;
        let _permit = tokio::select! {
            biased;
            _=context.cancel.cancelled()=>return Err(DriverError::ServiceUnavailable),
            _=time::sleep_until(context.deadline.into())=>return Err(DriverError::Timeout(Duration::ZERO)),
            result=TRUST_PREPARATION.acquire()=>result.map_err(|_|DriverError::ServiceUnavailable)?,
        };
        if !matches!(
            Handle::current().runtime_flavor(),
            RuntimeFlavor::MultiThread
        ) {
            return Err(DriverError::ServiceUnavailable);
        }
        let budget = native_budget(context.installation_root.allocation_budget())
            .map_err(|_| DriverError::DataAdmission)?;
        task::block_in_place(|| {
            load(&context.installation_root, &channel.config, &budget).map(drop)
        })?;
        context.check()
    }
}
