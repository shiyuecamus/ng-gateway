// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Functions related to encrypting / decrypting passwords in a UserNameIdentityToken.
//!
//! The code here determines how or if to encrypt the password depending on the security policy
//! and user token policy.

use opcua_types::{
    admission::{cloning::AdmittedClone, DecodeScope, Decoded},
    status_code::StatusCode,
    ByteString, UAString,
    {SignatureData, UserNameIdentityToken, UserTokenPolicy, X509IdentityToken},
};
use opcua_types::{Error, IssuedIdentityToken, MessageSecurityMode, UserTokenType};
use tracing::{error, warn};
use zeroize::Zeroizing;

use crate::policy::aes::{AesAsymmetricEncryptionAlgorithm, OaepSha1, OaepSha256};

use super::{SecurityPolicy, X509};
use crate::rsa_key::PrivateKey;

/// Trait for a type with a secret encrypted with legacy secret encryption.
pub trait LegacySecret {
    /// The raw encrypted secret.
    fn raw_secret(&self) -> &ByteString;
    /// The encryption algorithm used to encrypt the secret.
    fn encryption_algorithm(&self) -> &UAString;
}

impl LegacySecret for UserNameIdentityToken {
    fn raw_secret(&self) -> &ByteString {
        &self.password
    }

    fn encryption_algorithm(&self) -> &UAString {
        &self.encryption_algorithm
    }
}

impl LegacySecret for IssuedIdentityToken {
    fn raw_secret(&self) -> &ByteString {
        &self.token_data
    }

    fn encryption_algorithm(&self) -> &UAString {
        &self.encryption_algorithm
    }
}

impl LegacySecret for LegacyEncryptedSecret {
    fn raw_secret(&self) -> &ByteString {
        &self.secret
    }

    fn encryption_algorithm(&self) -> &UAString {
        &self.encryption_algorithm
    }
}

/// Decrypt a legacy secret using the server's nonce and private key.
pub fn legacy_decrypt_secret(
    secret: &impl LegacySecret,
    scope: DecodeScope,
    server_nonce: &[u8],
    server_key: &PrivateKey,
) -> Result<Decoded<Zeroizing<Vec<u8>>>, Error> {
    if secret.encryption_algorithm().is_empty() {
        let mut bytes = Zeroizing::new(scope.vector::<u8>(secret.raw_secret().as_ref().len())?);
        bytes.extend_from_slice(secret.raw_secret().as_ref());
        Ok(scope.finish(bytes))
    } else {
        // Determine the padding from the algorithm.
        let encryption_algorithm = secret.encryption_algorithm().as_ref();
        match encryption_algorithm {
            super::algorithms::ENC_RSA_15 => Err(Error::new(
                StatusCode::BadSecurityPolicyRejected,
                "RSA 1.5 identity encryption is no longer supported",
            )),
            super::algorithms::ENC_RSA_OAEP => legacy_secret_decrypt::<OaepSha1>(
                secret.raw_secret(),
                server_nonce,
                server_key,
                scope,
            ),
            super::algorithms::ENC_RSA_OAEP_SHA256 => legacy_secret_decrypt::<OaepSha256>(
                secret.raw_secret(),
                server_nonce,
                server_key,
                scope,
            ),
            r => {
                error!("decrypt_user_identity_token_password has rejected unsupported user identity encryption algorithm \"{}\"", encryption_algorithm);
                Err(Error::new(
                    StatusCode::BadIdentityTokenInvalid,
                    format!("Identity token rejected, unsupported encryption algorithm {r}"),
                ))
            }
        }
    }
}

/// A generic legacy encrypted secret.
pub struct LegacyEncryptedSecret {
    /// The user token policy the encrypted secret conforms to.
    pub policy: UAString,
    /// The encrypted secret.
    pub secret: ByteString,
    /// The encryption algorithm used to encrypt the secret.
    pub encryption_algorithm: UAString,
}

/// A validated borrowed view of the actual decrypted legacy token, excluding nonce and padding.
struct LegacySecretPayload<'a>(&'a [u8]);

impl<'a> TryFrom<(&'a [u8], &[u8])> for LegacySecretPayload<'a> {
    type Error = Error;

    fn try_from((plaintext, expected_nonce): (&'a [u8], &[u8])) -> Result<Self, Self::Error> {
        let invalid = || {
            Error::new(
                StatusCode::BadIdentityTokenInvalid,
                "Invalid legacy identity token",
            )
        };
        if expected_nonce.is_empty() {
            return Err(invalid());
        }
        let prefix: [u8; 4] = plaintext
            .get(..4)
            .ok_or_else(invalid)?
            .try_into()
            .map_err(|_| invalid())?;
        let count = usize::try_from(u32::from_le_bytes(prefix)).map_err(|_| invalid())?;
        let end = 4usize.checked_add(count).ok_or_else(invalid)?;
        let payload = plaintext.get(4..end).ok_or_else(invalid)?;
        let padding = plaintext.get(end..).ok_or_else(invalid)?;
        if padding.iter().any(|byte| *byte != 0) {
            return Err(invalid());
        }
        let secret_length = payload
            .len()
            .checked_sub(expected_nonce.len())
            .ok_or_else(invalid)?;
        let (secret, actual_nonce) = payload.split_at(secret_length);
        aws_lc_rs::constant_time::verify_slices_are_equal(actual_nonce, expected_nonce)
            .map_err(|_| invalid())?;
        Ok(Self(secret))
    }
}

impl AsRef<[u8]> for LegacySecretPayload<'_> {
    fn as_ref(&self) -> &[u8] {
        self.0
    }
}

/// Encrypt a client side user's password using the server nonce and cert.
/// This is described in part 4, 7.41 of the OPC-UA standard.
impl LegacyEncryptedSecret {
    /// Construct a secret only after admitting its actual backing in the retained caller scope.
    pub fn encrypt(
        scope: &DecodeScope,
        channel_security_policy: SecurityPolicy,
        channel_security_mode: MessageSecurityMode,
        user_token_policy: &UserTokenPolicy,
        nonce: &[u8],
        cert: &Option<X509>,
        secret_to_encrypt: &[u8],
    ) -> Result<LegacyEncryptedSecret, Error> {
        if !matches!(
            user_token_policy.token_type,
            UserTokenType::UserName | UserTokenType::IssuedToken
        ) {
            return Err(Error::new(
                StatusCode::BadIdentityTokenInvalid,
                "Only username and issued tokens carry an encrypted secret",
            ));
        }
        let policy = channel_security_policy.resolve_user_token(
            channel_security_mode,
            user_token_policy.token_type,
            user_token_policy.security_policy_uri.as_ref(),
        )?;
        match policy {
            SecurityPolicy::None => {
                if channel_security_mode == MessageSecurityMode::None {
                    warn!("A user identity's password is being sent over the network in plain text. This could be a serious security issue");
                }
                Ok(LegacyEncryptedSecret {
                    secret: {
                        let mut bytes = scope.vector::<u8>(secret_to_encrypt.len())?;
                        bytes.extend_from_slice(secret_to_encrypt);
                        ByteString::from(bytes)
                    },
                    encryption_algorithm: UAString::null(),
                    policy: user_token_policy.policy_id.try_clone(scope)?,
                })
            }
            security_policy => {
                let password = legacy_secret_encrypt(
                    secret_to_encrypt,
                    nonce,
                    cert.as_ref().ok_or_else(|| {
                        Error::new(
                            StatusCode::BadCertificateInvalid,
                            "Encrypted user token requires a server certificate",
                        )
                    })?,
                    security_policy,
                    scope,
                )?;

                Ok(LegacyEncryptedSecret {
                    secret: password,
                    encryption_algorithm: UAString::copy_from(
                        security_policy
                            .asymmetric_encryption_algorithm()
                            .ok_or_else(|| {
                                Error::new(
                                    StatusCode::BadSecurityPolicyRejected,
                                    "Security policy does not support asymmetric encryption",
                                )
                            })?,
                        scope,
                    )?,
                    policy: user_token_policy.policy_id.try_clone(scope)?,
                })
            }
        }
    }
}

/// Encrypt a client side user's password using the server nonce and cert. This is described in table 176
/// OPC UA part 4. This function is prefixed "legacy" because 1.04 describes another way of encrypting passwords.
pub(crate) fn legacy_secret_encrypt(
    password: &[u8],
    server_nonce: &[u8],
    server_cert: &X509,
    policy: SecurityPolicy,
    scope: &DecodeScope,
) -> Result<ByteString, Error> {
    if server_nonce.is_empty() {
        return Err(Error::new(
            StatusCode::BadNonceInvalid,
            "Encrypted user token requires a nonce",
        ));
    }
    let count = password
        .len()
        .checked_add(server_nonce.len())
        .ok_or_else(|| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "User token length overflows",
            )
        })?;
    let prefix = u32::try_from(count).map_err(|_| {
        Error::new(
            StatusCode::BadEncodingLimitsExceeded,
            "User token length exceeds wire range",
        )
    })?;
    let plaintext_size = count.checked_add(4).ok_or_else(|| {
        Error::new(
            StatusCode::BadEncodingLimitsExceeded,
            "User token length overflows",
        )
    })?;
    let temporary = scope.child()?;
    let mut plaintext = Zeroizing::new(temporary.vector::<u8>(plaintext_size)?);
    plaintext.extend_from_slice(&prefix.to_le_bytes());
    plaintext.extend_from_slice(password);
    plaintext.extend_from_slice(server_nonce);
    let public_key = server_cert.public_key(scope.child()?)?;
    let cipher_size = policy.calculate_cipher_text_size(plaintext_size, &public_key)?;
    let mut cipher = scope.vector::<u8>(cipher_size)?;
    cipher.resize(cipher_size, 0);
    let actual = policy.asymmetric_encrypt(&public_key, &plaintext, &mut cipher)?;
    if actual != cipher_size {
        return Err(Error::new(
            StatusCode::BadInternalError,
            "RSA ciphertext differs from admitted layout",
        ));
    }
    Ok(ByteString::from(cipher))
}

/// Decrypt the client's password using the server's nonce and private key. This function is prefixed
/// "legacy" because 1.04 describes another way of encrypting passwords.
pub(crate) fn legacy_secret_decrypt<T: AesAsymmetricEncryptionAlgorithm>(
    secret: &ByteString,
    server_nonce: &[u8],
    server_key: &PrivateKey,
    scope: DecodeScope,
) -> Result<Decoded<Zeroizing<Vec<u8>>>, Error> {
    let invalid = || {
        Error::new(
            StatusCode::BadIdentityTokenInvalid,
            "Invalid legacy identity token",
        )
    };
    let source = secret.as_ref();
    let block_size = server_key.size();
    if source.is_empty() || block_size == 0 || !source.len().is_multiple_of(block_size) {
        return Err(invalid());
    }
    let temporary = scope.child()?;
    let mut plaintext = Zeroizing::new(temporary.vector::<u8>(source.len())?);
    plaintext.resize(source.len(), 0);
    let actual_size = server_key
        .decrypt(T::ALGORITHM, source, &mut plaintext)
        .map_err(|_| invalid())?;
    let actual = plaintext.get(..actual_size).ok_or_else(invalid)?;
    let payload = LegacySecretPayload::try_from((actual, server_nonce))?;
    let mut result = Zeroizing::new(scope.vector::<u8>(payload.as_ref().len())?);
    result.extend_from_slice(payload.as_ref());
    Ok(scope.finish(result))
}

/// Verify that the X509 identity token supplied to a server contains a valid signature.
pub fn verify_x509_identity_token(
    certificate_store: &crate::CertificateStore,
    token: &X509IdentityToken,
    scope: DecodeScope,
    user_token_signature: &SignatureData,
    security_policy: SecurityPolicy,
    server_cert: &X509,
    server_nonce: &[u8],
) -> Result<(), Error> {
    if security_policy == SecurityPolicy::None {
        return Err(Error::new(
            StatusCode::BadSecurityPolicyRejected,
            "X.509 identity requires a signature policy",
        ));
    }
    security_policy.ensure_supported()?;
    let signing_cert =
        super::x509::X509::from_byte_string(&token.certificate_data, scope.child()?)?;
    certificate_store.validate_user_identity_cert(&signing_cert, security_policy)?;
    super::verify_signature_data(
        user_token_signature,
        scope,
        security_policy,
        &signing_cert,
        server_cert,
        server_nonce,
    )
}
