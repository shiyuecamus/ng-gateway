//! The [AuthManager] trait, and tooling related to this.

use async_trait::async_trait;

use opcua_crypto::{SecurityPolicy, Thumbprint};
use opcua_types::{Error, NodeId, StatusCode, UAString, UserTokenPolicy, UserTokenType};
use tracing::{debug, error};

use crate::identity_token::{
    POLICY_ID_ANONYMOUS, POLICY_ID_ISSUED_TOKEN_NONE, POLICY_ID_ISSUED_TOKEN_RSA_OAEP,
    POLICY_ID_ISSUED_TOKEN_RSA_OAEP_SHA256, POLICY_ID_USER_PASS_NONE, POLICY_ID_USER_PASS_RSA_OAEP,
    POLICY_ID_USER_PASS_RSA_OAEP_SHA256, POLICY_ID_X509,
};

use super::{config::ANONYMOUS_USER_TOKEN_ID, ServerEndpoint, ServerUserToken};
use opcua_nodes::AccessLevel;
use std::{collections::BTreeMap, fmt::Debug};

/// Debug-safe wrapper around a password.
#[derive(Clone, PartialEq, Eq)]
pub struct Password<'a>(&'a str);

impl Debug for Password<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Password").field(&"****").finish()
    }
}

impl<'a> Password<'a> {
    /// Create a new debug-safe password.
    pub fn new(password: &'a str) -> Self {
        Self(password)
    }

    /// get the inner value. Note: you should make sure not to log this!
    pub fn get(&self) -> &str {
        self.0
    }
}

/// An immutable authenticated principal retains its admitted text across requests.
/// Cloning a principal shares the existing allocation and never copies its variable backing.
#[derive(Clone)]
pub struct UserToken(opcua_types::admission::shared::SharedDecoded<String>);

impl UserToken {
    /// Admit the principal text in its original budget before copying it.
    pub fn new(
        value: &str,
        budget: &ng_gateway_runtime::admission::ByteBudget,
    ) -> opcua_types::EncodingResult<Self> {
        opcua_types::admission::shared::SharedDecoded::build(
            opcua_types::admission::DecodeScope::new(budget),
            |scope| {
                scope.reserve_array::<u8>(value.len())?;
                Ok(value.to_owned())
            },
        )
        .map(Self)
    }

    /// Original domain required by session activation and retained request/cleanup owners.
    pub fn allocation_budget(&self) -> &ng_gateway_runtime::admission::ByteBudget {
        self.0.allocation_budget()
    }

    /// Validate the actual principal authority instead of comparing equivalent numeric limits.
    pub fn is_admitted_by(&self, budget: &ng_gateway_runtime::admission::ByteBudget) -> bool {
        self.0.is_admitted_by(budget)
    }

    /// `true` only for the framework's canonical anonymous principal.
    pub fn is_anonymous(&self) -> bool {
        self.as_ref() == ANONYMOUS_USER_TOKEN_ID
    }
}

impl AsRef<str> for UserToken {
    fn as_ref(&self) -> &str {
        self.0.as_str()
    }
}

impl PartialEq for UserToken {
    fn eq(&self, other: &Self) -> bool {
        self.as_ref() == other.as_ref()
    }
}

impl Eq for UserToken {}

impl std::fmt::Debug for UserToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("UserToken").finish_non_exhaustive()
    }
}

/// Permissions for the core and diagnostics node managers.
#[derive(Default, Debug, Clone)]
pub struct CoreServerPermissions {
    /// Whether the user can read the server diagnostics.
    pub read_diagnostics: bool,
}

#[allow(unused)]
#[async_trait]
/// The AuthManager trait is used to let servers control access to the server.
/// It serves two main purposes:
///
/// - It validates user credentials and returns a user token. Two clients with the
///   same user token are considered the _same_ user, and have some ability to interfere
///   with each other.
/// - It uses user tokens to check access levels.
///
/// Note that the only async methods are the ones validating access tokens. This means
/// that these methods should load and store any information you need to check user
/// access level down the line.
///
/// This is currently the only way to restrict access to core resources. For resources in
/// your own custom node managers you are free to use whatever access regime you want.
pub trait AuthManager: Send + Sync + 'static {
    /// Validate whether an anonymous user is allowed to access the given endpoint.
    /// This does not return a user token, all anonymous users share the same special token.
    async fn authenticate_anonymous_token(&self, endpoint: &ServerEndpoint) -> Result<(), Error> {
        Err(Error::new(
            StatusCode::BadIdentityTokenRejected,
            "Anonymous identity token unsupported",
        ))
    }

    /// Validate the given username and password for `endpoint`.
    /// This should return a user token associated with the user, for example the username itself.
    async fn authenticate_username_identity_token(
        &self,
        endpoint: &ServerEndpoint,
        username: &str,
        password: &Password,
        budget: &ng_gateway_runtime::admission::ByteBudget,
    ) -> Result<UserToken, Error> {
        Err(Error::new(
            StatusCode::BadIdentityTokenRejected,
            "Username identity token unsupported",
        ))
    }

    /// Validate the signing thumbprint for `endpoint`.
    /// This should return a user token associated with the user.
    async fn authenticate_x509_identity_token(
        &self,
        endpoint: &ServerEndpoint,
        signing_thumbprint: &Thumbprint,
        budget: &ng_gateway_runtime::admission::ByteBudget,
    ) -> Result<UserToken, Error> {
        Err(Error::new(
            StatusCode::BadIdentityTokenRejected,
            "X509 identity token unsupported",
        ))
    }

    /// Validate the given issued identity token for `endpoint`.
    /// This should return a user token associated with the user.
    async fn authenticate_issued_identity_token(
        &self,
        endpoint: &ServerEndpoint,
        token: &[u8],
        budget: &ng_gateway_runtime::admission::ByteBudget,
    ) -> Result<UserToken, Error> {
        Err(Error::new(
            StatusCode::BadIdentityTokenRejected,
            "Issued identity token unsupported",
        ))
    }

    /// Return the effective user access level for the given node ID
    fn effective_user_access_level(
        &self,
        token: &UserToken,
        user_access_level: AccessLevel,
        node_id: &NodeId,
    ) -> AccessLevel {
        user_access_level
    }

    /// Return whether a method is actually user executable, overriding whatever is returned by the
    /// node manager.
    fn is_user_executable(&self, token: &UserToken, method_id: &NodeId) -> bool {
        true
    }

    /// Return the valid user token policies for the given endpoint.
    /// Only valid tokens will be passed to the authenticator.
    fn user_token_policies(&self, endpoint: &ServerEndpoint) -> Vec<UserTokenPolicy>;

    /// Return whether the endpoint supports anonymous authentication.
    fn supports_anonymous(&self, endpoint: &ServerEndpoint) -> bool {
        self.user_token_policies(endpoint)
            .iter()
            .any(|e| e.token_type == UserTokenType::Anonymous)
    }

    /// Return whether the endpoint supports username/password authentication.
    fn supports_user_pass(&self, endpoint: &ServerEndpoint) -> bool {
        self.user_token_policies(endpoint)
            .iter()
            .any(|e| e.token_type == UserTokenType::UserName)
    }

    /// Return whether the endpoint supports x509-certificate authentication.
    fn supports_x509(&self, endpoint: &ServerEndpoint) -> bool {
        self.user_token_policies(endpoint)
            .iter()
            .any(|e| e.token_type == UserTokenType::Certificate)
    }

    /// Returns whether the endpoint supports issued-token authentication.
    fn supports_issued_token(&self, endpoint: &ServerEndpoint) -> bool {
        self.user_token_policies(endpoint)
            .iter()
            .any(|e| e.token_type == UserTokenType::IssuedToken)
    }

    /// Return the permissions for the core server for the given user.
    fn core_permissions(&self, token: &UserToken) -> CoreServerPermissions {
        CoreServerPermissions::default()
    }
}

/// A simple authenticator that keeps a map of valid users in memory.
/// In production applications you will almost always want to create your own
/// custom authenticator.
pub struct DefaultAuthenticator {
    users: BTreeMap<String, ServerUserToken>,
}

impl DefaultAuthenticator {
    /// Create a new default authenticator with the given set of users.
    pub fn new(users: BTreeMap<String, ServerUserToken>) -> Self {
        Self { users }
    }
}

#[async_trait]
impl AuthManager for DefaultAuthenticator {
    async fn authenticate_anonymous_token(&self, endpoint: &ServerEndpoint) -> Result<(), Error> {
        if !endpoint.user_token_ids.contains(ANONYMOUS_USER_TOKEN_ID) {
            return Err(Error::new(
                StatusCode::BadIdentityTokenRejected,
                format!(
                    "Endpoint \"{}\" does not support anonymous authentication",
                    endpoint.path
                ),
            ));
        }
        Ok(())
    }

    async fn authenticate_username_identity_token(
        &self,
        endpoint: &ServerEndpoint,
        username: &str,
        password: &Password,
        budget: &ng_gateway_runtime::admission::ByteBudget,
    ) -> Result<UserToken, Error> {
        let token_password = password.get();
        for user_token_id in &endpoint.user_token_ids {
            if let Some(server_user_token) = self.users.get(user_token_id) {
                if server_user_token.is_user_pass() && server_user_token.user == username {
                    // test for empty password
                    let valid = if let Some(server_password) = server_user_token.pass.as_ref() {
                        server_password.as_bytes() == token_password.as_bytes()
                    } else {
                        token_password.is_empty()
                    };

                    if !valid {
                        error!("Username identity authentication failed");
                        return Err(Error::new(
                            StatusCode::BadIdentityTokenRejected,
                            "Username identity authentication failed",
                        ));
                    } else {
                        return UserToken::new(user_token_id, budget);
                    }
                }
            }
        }
        error!("Username identity authentication failed");
        Err(Error::new(
            StatusCode::BadIdentityTokenRejected,
            "Username identity authentication failed",
        ))
    }

    async fn authenticate_x509_identity_token(
        &self,
        endpoint: &ServerEndpoint,
        signing_thumbprint: &Thumbprint,
        budget: &ng_gateway_runtime::admission::ByteBudget,
    ) -> Result<UserToken, Error> {
        // Check the endpoint to see if this token is supported
        for user_token_id in &endpoint.user_token_ids {
            if let Some(server_user_token) = self.users.get(user_token_id) {
                if let Some(ref user_thumbprint) = server_user_token.thumbprint {
                    // The signing cert matches a user's identity, so it is valid
                    if user_thumbprint == signing_thumbprint {
                        return UserToken::new(user_token_id, budget);
                    }
                }
            }
        }
        Err(Error::new(
            StatusCode::BadIdentityTokenRejected,
            "Authentication failed",
        ))
    }

    fn user_token_policies(&self, endpoint: &ServerEndpoint) -> Vec<UserTokenPolicy> {
        let Ok(password_policy_id) = user_pass_security_policy_id(endpoint) else {
            return Vec::new();
        };
        let mut user_identity_tokens = Vec::with_capacity(3);

        // Anonymous policy
        if endpoint.user_token_ids.contains(ANONYMOUS_USER_TOKEN_ID) {
            user_identity_tokens.push(UserTokenPolicy {
                policy_id: UAString::from(POLICY_ID_ANONYMOUS),
                token_type: UserTokenType::Anonymous,
                issued_token_type: UAString::null(),
                issuer_endpoint_url: UAString::null(),
                security_policy_uri: UAString::null(),
            });
        }
        // User pass policy
        if endpoint.user_token_ids.iter().any(|id| {
            id != ANONYMOUS_USER_TOKEN_ID
                && self.users.get(id).is_some_and(|token| token.is_user_pass())
        }) {
            // The endpoint may set a password security policy
            user_identity_tokens.push(UserTokenPolicy {
                policy_id: password_policy_id.into(),
                token_type: UserTokenType::UserName,
                issued_token_type: UAString::null(),
                issuer_endpoint_url: UAString::null(),
                security_policy_uri: user_pass_security_policy_uri(endpoint),
            });
        }
        // X509 policy
        if endpoint.user_token_ids.iter().any(|id| {
            id != ANONYMOUS_USER_TOKEN_ID && self.users.get(id).is_some_and(|token| token.is_x509())
        }) {
            user_identity_tokens.push(UserTokenPolicy {
                policy_id: UAString::from(POLICY_ID_X509),
                token_type: UserTokenType::Certificate,
                issued_token_type: UAString::null(),
                issuer_endpoint_url: UAString::null(),
                security_policy_uri: UAString::from(SecurityPolicy::Basic256Sha256.to_uri()),
            });
        }

        if user_identity_tokens.is_empty() {
            debug!(
                "user_identity_tokens() returned zero endpoints for endpoint {} / {} {}",
                endpoint.path, endpoint.security_policy, endpoint.security_mode
            );
        }

        user_identity_tokens
    }

    fn core_permissions(&self, token: &UserToken) -> CoreServerPermissions {
        self.users
            .get(token.as_ref())
            .map(|r| CoreServerPermissions {
                read_diagnostics: r.read_diagnostics,
            })
            .unwrap_or_default()
    }
}

/// Return the username policy ID only for supported channel and token policies.
pub fn user_pass_security_policy_id(endpoint: &ServerEndpoint) -> Result<&'static str, Error> {
    match endpoint.resolve_password_policy(UserTokenType::UserName)? {
        SecurityPolicy::None => Ok(POLICY_ID_USER_PASS_NONE),
        SecurityPolicy::Basic256Sha256 | SecurityPolicy::Aes128Sha256RsaOaep => {
            Ok(POLICY_ID_USER_PASS_RSA_OAEP)
        }
        SecurityPolicy::Aes256Sha256RsaPss => Ok(POLICY_ID_USER_PASS_RSA_OAEP_SHA256),
        _ => Err(Error::new(
            StatusCode::BadSecurityPolicyRejected,
            "Unsupported username token security policy",
        )),
    }
}

/// Return the issued token policy ID only for supported channel and token policies.
pub fn issued_token_security_policy(endpoint: &ServerEndpoint) -> Result<&'static str, Error> {
    match endpoint.resolve_password_policy(UserTokenType::IssuedToken)? {
        SecurityPolicy::None => Ok(POLICY_ID_ISSUED_TOKEN_NONE),
        SecurityPolicy::Basic256Sha256 | SecurityPolicy::Aes128Sha256RsaOaep => {
            Ok(POLICY_ID_ISSUED_TOKEN_RSA_OAEP)
        }
        SecurityPolicy::Aes256Sha256RsaPss => Ok(POLICY_ID_ISSUED_TOKEN_RSA_OAEP_SHA256),
        _ => Err(Error::new(
            StatusCode::BadSecurityPolicyRejected,
            "Unsupported issued token security policy",
        )),
    }
}

/// Return the explicit password policy URI, or inherit the endpoint policy.
pub fn user_pass_security_policy_uri(endpoint: &ServerEndpoint) -> UAString {
    if endpoint.password_security_policy.is_some() {
        UAString::from(endpoint.password_security_policy().to_uri())
    } else {
        UAString::null()
    }
}

#[cfg(test)]
mod principal_owner_contract_tests {
    use super::*;

    /// Factory refusal precedes retained text, while clones share the actual original allocation.
    #[test]
    fn principal_original_domain_refusal_clone_under_full_quota_and_last_owner_privacy(
    ) -> opcua_types::EncodingResult<()> {
        let budget = {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(4096).expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let text = "synthetic-original-principal".repeat(16);
        let blocker = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadInternalError,
                    "Cannot fill principal owner test domain",
                )
            })?;
        assert!(matches!(UserToken::new(&text,&budget),
            Err(error) if error.status()==StatusCode::BadEncodingLimitsExceeded));
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(blocker);
        let principal = UserToken::new(&text, &budget)?;
        let credit = budget.used_bytes();
        assert!(
            credit > text.len(),
            "actual immutable principal header was not admitted"
        );
        let blocker = budget.reserve(budget.limit() - credit).ok_or_else(|| {
            Error::new(
                StatusCode::BadInternalError,
                "Cannot fill principal clone test domain",
            )
        })?;
        let observer = principal.clone();
        assert!(
            std::ptr::eq(principal.as_ref().as_ptr(), observer.as_ref().as_ptr()),
            "principal clone copied variable backing"
        );
        assert_eq!(budget.used_bytes(), budget.limit());
        assert!(observer.is_admitted_by(&budget));
        assert_eq!(observer.as_ref(), text);
        assert!(
            !format!("{observer:?}").contains(&text),
            "principal debug exposed identity text"
        );
        drop(blocker);
        drop(principal);
        assert_eq!(budget.used_bytes(), credit);
        drop(observer);
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}

#[cfg(test)]
mod authentication_factory_contract_tests {
    use super::*;
    use crate::ServerBuilder;
    use ng_gateway_runtime::admission::ByteBudget;
    use opcua_types::{ContextOwned, MessageSecurityMode};

    #[test]
    fn invalid_channel_and_token_policies_are_rejected_before_publication() {
        let auth = DefaultAuthenticator::new(BTreeMap::new());
        for name in ["Basic128Rsa15", "Basic256", "NotRecognized"] {
            for password in [false, true] {
                let mut endpoint = ServerEndpoint::new(
                    "/",
                    SecurityPolicy::Basic256Sha256,
                    MessageSecurityMode::SignAndEncrypt,
                    &[ANONYMOUS_USER_TOKEN_ID.to_owned()],
                );
                if password {
                    endpoint.password_security_policy = Some(name.into());
                } else {
                    endpoint.security_policy = name.into();
                }
                let errors = endpoint
                    .validate("test", &auth.users)
                    .expect_err("an unsupported policy must invalidate the endpoint");
                assert!(errors.iter().any(|message| message.contains(name)));
                assert!(auth.user_token_policies(&endpoint).is_empty());
                for result in [
                    user_pass_security_policy_id(&endpoint),
                    issued_token_security_policy(&endpoint),
                ] {
                    assert_eq!(
                        result.err().map(|err| err.status()),
                        Some(StatusCode::BadSecurityPolicyRejected)
                    );
                }
            }
        }
    }

    #[test]
    fn explicit_none_password_policy_requires_more_than_a_signature() {
        let mut endpoint = ServerEndpoint::new(
            "/",
            SecurityPolicy::Basic256Sha256,
            MessageSecurityMode::Sign,
            &[String::from("operator")],
        );
        let auth = DefaultAuthenticator::new(BTreeMap::from([(
            String::from("operator"),
            ServerUserToken::user_pass("operator", "fixture"),
        )]));
        assert_eq!(endpoint.validate("test", &auth.users), Ok(()));
        endpoint.password_security_policy = Some(SecurityPolicy::None.to_uri().into());
        assert!(endpoint.validate("test", &auth.users).is_err());
        assert!(auth.user_token_policies(&endpoint).is_empty());
        for result in [
            user_pass_security_policy_id(&endpoint),
            issued_token_security_policy(&endpoint),
        ] {
            assert_eq!(
                result.err().map(|err| err.status()),
                Some(StatusCode::BadSecurityPolicyRejected)
            );
        }
        endpoint.security_mode = MessageSecurityMode::SignAndEncrypt.to_string();
        assert_eq!(endpoint.validate("test", &auth.users), Ok(()));
        assert_eq!(auth.user_token_policies(&endpoint).len(), 1);
    }

    #[test]
    fn sample_endpoints_use_modern_token_policies_and_allow_anonymous_none(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = ByteBudget::try_new(
            ByteBudget::control_bytes()? + ContextOwned::DEFAULT_ALLOCATION_BYTES,
        )?;
        let sample = ServerBuilder::new_sample(budget);
        let config = sample.config();
        let auth = DefaultAuthenticator::new(config.user_tokens.clone());
        assert_eq!(config.endpoints.len(), 7);
        for (id, endpoint) in &config.endpoints {
            assert_eq!(endpoint.validate(id, &auth.users), Ok(()));
            let policy = endpoint.security_policy();
            let expected = match policy {
                SecurityPolicy::None => POLICY_ID_USER_PASS_NONE,
                SecurityPolicy::Basic256Sha256 | SecurityPolicy::Aes128Sha256RsaOaep => {
                    POLICY_ID_USER_PASS_RSA_OAEP
                }
                SecurityPolicy::Aes256Sha256RsaPss => POLICY_ID_USER_PASS_RSA_OAEP_SHA256,
                _ => return Err(format!("unsupported sample endpoint {id}").into()),
            };
            assert_eq!(user_pass_security_policy_id(endpoint)?, expected);
            assert_eq!(issued_token_security_policy(endpoint)?, expected);
            let tokens = auth.user_token_policies(endpoint);
            assert!(tokens
                .iter()
                .any(|token| token.token_type == UserTokenType::Anonymous));
            assert!(tokens
                .iter()
                .any(|token| token.token_type == UserTokenType::UserName
                    && token.policy_id.as_ref() == expected));
            assert!(tokens
                .iter()
                .any(|token| token.token_type == UserTokenType::Certificate
                    && token.security_policy_uri.as_ref()
                        == SecurityPolicy::Basic256Sha256.to_uri()));
        }
        Ok(())
    }

    /// Real username/certificate lookup preserves validation and creates only original-domain principals.
    #[tokio::test]
    async fn real_default_authentication_principal_factories_respect_quota_and_private_errors(
    ) -> opcua_types::EncodingResult<()> {
        let budget = {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(8192).expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let thumbprint = Thumbprint::new(&[7u8; 20]);
        let users = BTreeMap::from([
            (
                "operator-user".to_owned(),
                ServerUserToken::user_pass("synthetic-user", "synthetic-password")
                    .read_diagnostics(true),
            ),
            (
                "operator-certificate".to_owned(),
                ServerUserToken {
                    user: "synthetic-certificate-subject".to_owned(),
                    x509: Some("synthetic-fixture".to_owned()),
                    thumbprint: Some(thumbprint.clone()),
                    ..Default::default()
                },
            ),
        ]);
        let auth = DefaultAuthenticator::new(users);
        let endpoint = ServerEndpoint::new(
            "",
            opcua_crypto::SecurityPolicy::Basic256Sha256,
            opcua_types::MessageSecurityMode::Sign,
            &[
                "operator-user".to_owned(),
                "operator-certificate".to_owned(),
            ],
        );
        let blocker = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadInternalError,
                    "Cannot fill authentication factory test domain",
                )
            })?;
        let user = auth
            .authenticate_username_identity_token(
                &endpoint,
                "synthetic-user",
                &Password::new("synthetic-password"),
                &budget,
            )
            .await;
        assert!(matches!(user,Err(error) if error.status()==StatusCode::BadEncodingLimitsExceeded));
        let certificate = auth
            .authenticate_x509_identity_token(&endpoint, &thumbprint, &budget)
            .await;
        assert!(
            matches!(certificate,Err(error) if error.status()==StatusCode::BadEncodingLimitsExceeded)
        );
        let rejected = auth
            .authenticate_username_identity_token(
                &endpoint,
                "synthetic-user",
                &Password::new("invalid-synthetic-password"),
                &budget,
            )
            .await
            .err()
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadInternalError,
                    "Invalid credentials unexpectedly authenticated",
                )
            })?;
        assert_eq!(rejected.status(), StatusCode::BadIdentityTokenRejected);
        let diagnostic = rejected.to_string();
        assert!(!diagnostic.contains("synthetic-user"));
        assert!(!diagnostic.contains("synthetic-password"));
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(blocker);
        let user = auth
            .authenticate_username_identity_token(
                &endpoint,
                "synthetic-user",
                &Password::new("synthetic-password"),
                &budget,
            )
            .await?;
        let certificate = auth
            .authenticate_x509_identity_token(&endpoint, &thumbprint, &budget)
            .await?;
        assert_eq!(user.as_ref(), "operator-user");
        assert_eq!(certificate.as_ref(), "operator-certificate");
        assert!(user.is_admitted_by(&budget) && certificate.is_admitted_by(&budget));
        assert!(auth.core_permissions(&user).read_diagnostics);
        drop((user, certificate));
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
