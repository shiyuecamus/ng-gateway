// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! The secure channel handles security on an OPC-UA connection.

pub(super) mod incarnation;
pub(super) mod keys;
mod tokens;

use super::received_chunk::ReceivedChunk;
use incarnation::{ChannelIncarnation, INCARNATIONS};
#[cfg(test)]
use keys::ChannelKeys;
use opcua_types::admission::{DecodeScope, Decoded};
#[cfg(test)]
use opcua_types::DateTime;
use std::{
    fmt,
    io::Cursor,
    ops::{Deref, Range},
    sync::{Arc, OnceLock},
    time::Instant,
};
use tokens::ChannelTokens;
#[cfg(test)]
use tokens::{ChannelToken, TokenTiming};

use bytes::Buf;
#[cfg(test)]
use chrono::Duration;
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use tracing::{error, trace};
use zeroize::{Zeroize, Zeroizing};

use opcua_crypto::rsa_key::{PrivateKey, PublicKey};
use opcua_crypto::{random, AesDerivedKeys, CertificateStore, SecurityPolicy, X509};
use opcua_types::namespaces::NamespaceMap;
use opcua_types::{
    status_code::StatusCode, write_u32, ByteString, ChannelSecurityToken, ContextOwned,
    DecodingOptions, Error, MessageSecurityMode, SimpleBinaryDecodable, SimpleBinaryEncodable,
};
use parking_lot::RwLock;

use super::{
    message_chunk::{MessageChunk, MessageChunkHeader, MessageChunkType, MESSAGE_SIZE_OFFSET},
    security_header::{
        AsymmetricSecurityHeader, PreparedSecurityHeader, SecurityHeader, SymmetricSecurityHeader,
    },
};

/// Original-domain, reusable security workspace; plaintext never escapes its owner.
/// Backing is destroyed before its capacity charge, and idle backing contains no keys.
pub struct SecurityWork {
    data: Vec<u8>,
    lease: ByteLease,
}

impl SecurityWork {
    /// Capture an existing channel's original domain without allocating backing.
    pub fn new(budget: &ByteBudget) -> Self {
        Self {
            data: Vec::new(),
            lease: ByteLease::new(budget.clone()),
        }
    }

    #[cfg(test)]
    pub(crate) fn retained_bytes(&self) -> usize {
        self.lease.bytes()
    }

    fn clear(&mut self) {
        // A previous full erase cleared len; do not rewrite that idle capacity on entry.
        if !self.data.is_empty() {
            self.data.zeroize();
        }
    }

    fn reserve(&mut self, size: usize) -> Result<(), StatusCode> {
        if size > self.data.capacity() {
            let old = self.lease.bytes();
            if !self.lease.grow(size) {
                return Err(StatusCode::BadEncodingLimitsExceeded);
            }
            if self.data.try_reserve_exact(size - self.data.len()).is_err() {
                let _ = self.lease.shrink_to(old);
                return Err(StatusCode::BadOutOfMemory);
            }
            let actual = self.data.capacity();
            if actual > size || !self.lease.shrink_to(actual) {
                return Err(StatusCode::BadInternalError);
            }
        }
        Ok(())
    }
}

impl Drop for SecurityWork {
    fn drop(&mut self) {
        self.clear();
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
/// Role of an application in OPC-UA communication.
pub enum Role {
    /// Role is unknown.
    Unknown,
    /// Role is client.
    Client,
    /// Role is server.
    Server,
}

/// A channel policy nonce is at most32 octets; None carries no nonce.
#[derive(Default)]
struct ChannelNonce {
    bytes: Zeroizing<[u8; 32]>,
    length: u8,
}
impl ChannelNonce {
    fn from_slice(value: &[u8], required: usize) -> Result<Self, StatusCode> {
        if required == 0 {
            return Ok(Self::default());
        }
        if value.len() != required || !matches!(required, 16 | 32) {
            return Err(StatusCode::BadNonceInvalid);
        }
        let mut nonce = Self {
            bytes: Zeroizing::new([0; 32]),
            length: required as u8,
        };
        nonce.bytes[..required].copy_from_slice(value);
        Ok(nonce)
    }
    fn as_slice(&self) -> &[u8] {
        &self.bytes[..usize::from(self.length)]
    }
}

/// Holds all of the security information related to this session
pub struct SecureChannel {
    /// Binding creates an identity once; reconnect retires it before any new IO is authorized.
    incarnation: OnceLock<Result<ChannelIncarnation, StatusCode>>,
    // The side of the secure channel that this role belongs to, client or server
    role: Role,
    /// The security policy for the connection, None or Encryption/Signing settings
    security_policy: SecurityPolicy,
    /// The security mode for the connection, None, Sign, SignAndEncrypt
    security_mode: MessageSecurityMode,
    /// Secure channel id
    secure_channel_id: u32,
    /// Issued material, receive eligibility and outbound selection have one admitted owner.
    tokens: ChannelTokens,
    /// Our certificate
    cert: Option<X509>,
    /// Our private key
    private_key: Option<PrivateKey>,
    /// Their certificate
    remote_cert: Option<X509>,
    /// Their nonce provided by open secure channel
    remote_nonce: ChannelNonce,
    /// Our nonce generated while handling open secure channel
    local_nonce: ChannelNonce,
    /// Decoding options
    encoding_context: Arc<RwLock<ContextOwned>>,
}

impl fmt::Debug for SecureChannel {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output
            .debug_struct("SecureChannel")
            .field("role", &self.role)
            .field("policy", &self.security_policy)
            .field("mode", &self.security_mode)
            .field("channel_id", &self.secure_channel_id)
            .field("token_id", &self.token_id())
            .finish_non_exhaustive()
    }
}

impl SecureChannel {
    /// Reject inconsistent channel settings before message allocation or crypto work.
    pub(crate) fn validate_security(&self) -> Result<(), StatusCode> {
        if self.security_policy == SecurityPolicy::Unknown {
            return Err(StatusCode::BadSecurityPolicyRejected);
        }
        if self.security_mode == MessageSecurityMode::Invalid
            || ((self.security_policy == SecurityPolicy::None)
                != (self.security_mode == MessageSecurityMode::None))
        {
            return Err(StatusCode::BadSecurityModeRejected);
        }
        Ok(())
    }

    /// For testing purposes only
    #[cfg(test)]
    pub fn new_no_certificate_store(role: Role) -> SecureChannel {
        let encoding_context = Arc::new(RwLock::new(ContextOwned::new_default(
            opcua_types::namespaces::NamespaceMap::try_default()
                .expect("test namespace root admission"),
            opcua_types::DecodingOptions::default(),
        )));
        let budget = encoding_context.read().allocation_budget().clone();
        SecureChannel {
            incarnation: OnceLock::new(),
            role,
            security_policy: SecurityPolicy::None,
            security_mode: MessageSecurityMode::None,
            secure_channel_id: 0,
            tokens: ChannelTokens::new(&budget),
            local_nonce: ChannelNonce::default(),
            remote_nonce: ChannelNonce::default(),
            cert: None,
            private_key: None,
            remote_cert: None,
            encoding_context,
        }
    }

    /// Create a new secure channel with the given certificate store
    /// and role.
    pub fn new(
        certificate_store: Arc<RwLock<CertificateStore>>,
        role: Role,
        encoding_context: Arc<RwLock<ContextOwned>>,
    ) -> SecureChannel {
        let budget = encoding_context.read().allocation_budget().clone();
        let (cert, private_key) = {
            let certificate_store = certificate_store.read();
            let cert = match certificate_store.read_own_cert() {
                Err(e) => {
                    error!("Failed to read own certificate: {e}. Check paths, crypto won't work");
                    None
                }
                Ok(r) => Some(r),
            };
            let pkey = match certificate_store.read_own_private_key() {
                Err(e) => {
                    error!("Failed to read own private key: {e}. Check paths, crypto won't work");
                    None
                }
                Ok(r) => Some(r),
            };
            (cert, pkey)
        };
        SecureChannel {
            incarnation: OnceLock::new(),
            role,
            security_mode: MessageSecurityMode::None,
            security_policy: SecurityPolicy::None,
            secure_channel_id: 0,
            tokens: ChannelTokens::new(&budget),
            local_nonce: ChannelNonce::default(),
            remote_nonce: ChannelNonce::default(),
            cert,
            private_key,
            remote_cert: None,
            encoding_context,
        }
    }

    /// Return `true` if this channel is for a client.
    pub fn is_client_role(&self) -> bool {
        self.role == Role::Client
    }

    /// Set the application certificate.
    pub fn set_cert(&mut self, cert: Option<X509>) {
        self.cert = cert;
    }

    /// Get the application certificate.
    pub fn cert(&self) -> Option<X509> {
        self.cert.clone()
    }

    /// Set the remote certificate.
    pub fn set_remote_cert(&mut self, remote_cert: Option<X509>) {
        self.remote_cert = remote_cert;
    }

    /// Get the remote certificate.
    pub fn remote_cert(&self) -> Option<X509> {
        self.remote_cert.clone()
    }

    /// Set the application private key.
    pub fn set_private_key(&mut self, private_key: Option<PrivateKey>) {
        self.private_key = private_key;
    }

    /// Get the application security mode.
    pub fn security_mode(&self) -> MessageSecurityMode {
        self.security_mode
    }

    /// Set the application security mode.
    pub fn set_security_mode(&mut self, security_mode: MessageSecurityMode) {
        self.security_mode = security_mode;
    }

    /// Get the application security policy.
    pub fn security_policy(&self) -> SecurityPolicy {
        self.security_policy
    }

    /// Set the application security policy.
    pub fn set_security_policy(&mut self, security_policy: SecurityPolicy) {
        self.security_policy = security_policy;
    }

    /// Clear the configured security token.
    pub fn clear_security_token(&mut self) {
        self.incarnation = OnceLock::new();
        self.secure_channel_id = 0;
        self.tokens.clear();
        self.local_nonce = ChannelNonce::default();
        self.remote_nonce = ChannelNonce::default();
    }

    pub(crate) fn incarnation(&self) -> Result<ChannelIncarnation, StatusCode> {
        *self.incarnation.get_or_init(|| INCARNATIONS.issue())
    }

    /// Admit and prepare a complete token/key transition before publishing any new active fields.
    pub fn install_security_token(
        &mut self,
        token: ChannelSecurityToken,
        remote_nonce: &ByteString,
    ) -> Result<(), StatusCode> {
        self.incarnation()?;
        self.validate_security()?;
        if token.channel_id == 0 || token.token_id == 0 || token.revised_lifetime == 0 {
            return Err(StatusCode::BadSecureChannelTokenUnknown);
        }
        if self.secure_channel_id != 0 && self.secure_channel_id != token.channel_id {
            return Err(StatusCode::BadSecureChannelIdInvalid);
        }
        if !self
            .tokens
            .is_admitted_by(self.context().allocation_budget())
        {
            return Err(StatusCode::BadInvalidArgument);
        }
        let nonce = ChannelNonce::from_slice(
            remote_nonce.as_ref(),
            self.security_policy.secure_channel_nonce_length(),
        )?;
        self.tokens.install(
            &token,
            nonce.as_slice(),
            self.local_nonce.as_slice(),
            self.security_policy,
            &self.role,
        )?;
        self.remote_nonce = nonce;
        self.secure_channel_id = token.channel_id;
        Ok(())
    }

    /// Set the ID of the secure channel, this is chosen by the server.
    pub fn set_secure_channel_id(&mut self, secure_channel_id: u32) {
        self.secure_channel_id = secure_channel_id;
    }

    /// Get the ID of the secure channel on the server.
    pub fn secure_channel_id(&self) -> u32 {
        self.secure_channel_id
    }

    /// Return the latest issued token identity, independent of Server outbound selection.
    pub fn token_id(&self) -> u32 {
        self.tokens.latest_id()
    }

    /// Set the offset in time between the clock of the server and client.
    pub fn set_client_offset(&mut self, client_offset: chrono::Duration) {
        self.encoding_context.write().options_mut().client_offset = client_offset;
    }

    /// Set the decoding options, will not change the client offset.
    pub fn set_decoding_options(&mut self, decoding_options: DecodingOptions<'static>) {
        let mut context = self.encoding_context.write();
        let offset = context.options().client_offset;
        (*context.options_mut()) = DecodingOptions {
            client_offset: offset,
            ..decoding_options
        };
    }

    /// Get a reference to the encoding context.
    pub fn context(&self) -> impl Deref<Target = ContextOwned> + '_ {
        self.encoding_context.read()
    }

    /// Get a reference counted reference to the encoding context.
    pub fn context_arc(&self) -> Arc<RwLock<ContextOwned>> {
        self.encoding_context.clone()
    }

    /// Set the namespace map.
    pub fn set_namespaces(&self, namespaces: NamespaceMap) -> Result<(), Error> {
        self.encoding_context.write().set_namespaces(namespaces)
    }

    /// Get the decoding options.
    pub fn decoding_options(&self) -> DecodingOptions<'static> {
        self.context().options().clone()
    }

    /// Test if the secure channel token needs to be renewed. The algorithm determines it needs
    /// to be renewed if the issue period has elapsed by 75% or more.
    pub fn should_renew_security_token(&self) -> bool {
        self.tokens
            .latest()
            .is_some_and(|token| Instant::now() >= token.timing.renew_at)
    }

    /// Admit exact variable security metadata before creating DER/URI buffers.
    pub fn make_security_header(
        &self,
        message_type: MessageChunkType,
        budget: &ByteBudget,
    ) -> Result<PreparedSecurityHeader, Error> {
        let incarnation = self
            .incarnation()
            .map_err(|status| Error::new(status, "Native association identity is unavailable"))?;
        if !message_type.is_open_secure_channel() {
            let (token_id, token) = self.tokens.outbound(&self.role, Instant::now())?;
            let lease = budget.reserve(0).ok_or_else(|| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "security metadata quota",
                )
            })?;
            let outbound_key = if self.security_policy == SecurityPolicy::None {
                None
            } else {
                Some(
                    token
                        .local
                        .as_ref()
                        .ok_or_else(|| {
                            Error::new(
                                StatusCode::BadSecurityChecksFailed,
                                "Missing original outbound key",
                            )
                        })?
                        .clone(),
                )
            };
            return Ok(PreparedSecurityHeader {
                value: SecurityHeader::Symmetric(SymmetricSecurityHeader { token_id }),
                outbound_key,
                expires_at: Some(token.timing.send_until),
                token_generation: Some(token.generation),
                policy: self.security_policy,
                mode: self.security_mode,
                channel_id: self.secure_channel_id,
                incarnation,
                _lease: lease,
            });
        }
        let uri = self.security_policy.to_uri();
        let cert = if self.security_policy == SecurityPolicy::None {
            None
        } else {
            Some(self.cert.as_ref().ok_or_else(|| {
                Error::new(
                    StatusCode::BadCertificateInvalid,
                    "missing local certificate",
                )
            })?)
        };
        let sender_size = cert.map_or(0, |cert| cert.as_der().len());
        let thumbprint_size = if cert.is_some() && self.remote_cert.is_some() {
            20
        } else {
            0
        };
        let peak = uri
            .len()
            .checked_add(sender_size)
            .and_then(|n| n.checked_add(thumbprint_size))
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "security metadata length overflow",
                )
            })?;
        let mut lease = budget.reserve(peak).ok_or_else(|| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "security metadata quota",
            )
        })?;
        let receiver_certificate_thumbprint = if thumbprint_size > 0 {
            let digest = self
                .remote_cert
                .as_ref()
                .ok_or_else(|| {
                    Error::new(
                        StatusCode::BadCertificateInvalid,
                        "missing remote certificate",
                    )
                })?
                .thumbprint()
                .map_err(|_| {
                    Error::new(
                        StatusCode::BadCertificateInvalid,
                        "remote certificate digest",
                    )
                })?;
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(thumbprint_size).map_err(|_| {
                Error::new(
                    StatusCode::BadOutOfMemory,
                    "certificate digest allocation failed",
                )
            })?;
            bytes.extend_from_slice(digest.value());
            ByteString::from(bytes)
        } else {
            ByteString::null()
        };
        let sender_certificate = if let Some(cert) = cert {
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(sender_size).map_err(|_| {
                Error::new(
                    StatusCode::BadOutOfMemory,
                    "Certificate output allocation failed",
                )
            })?;
            if bytes.capacity() != sender_size {
                return Err(Error::new(
                    StatusCode::BadInternalError,
                    "Certificate output backing differs from admission",
                ));
            }
            bytes.extend_from_slice(cert.as_der());
            ByteString::from(bytes)
        } else {
            ByteString::null()
        };
        let mut security_policy_uri = String::new();
        security_policy_uri
            .try_reserve_exact(uri.len())
            .map_err(|_| {
                Error::new(
                    StatusCode::BadOutOfMemory,
                    "security policy URI allocation failed",
                )
            })?;
        security_policy_uri.push_str(uri);
        let value = SecurityHeader::Asymmetric(AsymmetricSecurityHeader {
            security_policy_uri: security_policy_uri.into(),
            sender_certificate,
            receiver_certificate_thumbprint,
        });
        let retained = uri
            .len()
            .checked_add(sender_size)
            .and_then(|n| n.checked_add(thumbprint_size))
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "security metadata length overflow",
                )
            })?;
        if !lease.shrink_to(retained) {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "security metadata ownership mismatch",
            ));
        }
        Ok(PreparedSecurityHeader {
            value,
            outbound_key: None,
            expires_at: None,
            token_generation: None,
            policy: self.security_policy,
            mode: self.security_mode,
            channel_id: self.secure_channel_id,
            incarnation,
            _lease: lease,
        })
    }

    /// Exact local signature width without reparsing a certificate allocation.
    pub(crate) fn outgoing_signature_size(
        &self,
        message_type: MessageChunkType,
    ) -> Result<usize, Error> {
        if self.security_policy == SecurityPolicy::None
            || self.security_mode == MessageSecurityMode::None
        {
            return Ok(0);
        }
        if message_type.is_open_secure_channel() {
            self.private_key
                .as_ref()
                .map(PrivateKey::size)
                .ok_or_else(|| Error::new(StatusCode::BadCertificateInvalid, "missing signing key"))
        } else {
            Ok(self.security_policy.symmetric_signature_size())
        }
    }

    /// Encryption payload/cipher widths for an outbound chunk, without creating a public key.
    pub(crate) fn outgoing_padding_info(
        &self,
        message_type: MessageChunkType,
    ) -> Result<(usize, usize, usize), Error> {
        if self.security_policy == SecurityPolicy::None {
            return Ok((0, 0, 0));
        }
        if message_type.is_open_secure_channel() {
            let key_size = self
                .remote_cert
                .as_ref()
                .ok_or_else(|| {
                    Error::new(
                        StatusCode::BadCertificateInvalid,
                        "missing encryption certificate",
                    )
                })?
                .public_key_size()
                .map_err(|_| {
                    Error::new(StatusCode::BadCertificateInvalid, "invalid encryption key")
                })?;
            let padding = self.security_policy.asymmetric_padding_info(key_size)?;
            Ok((padding.block_size, key_size, padding.minimum_padding))
        } else if self.security_mode == MessageSecurityMode::SignAndEncrypt {
            let padding = self.security_policy.symmetric_padding_info();
            Ok((
                padding.block_size,
                padding.block_size,
                padding.minimum_padding,
            ))
        } else {
            Ok((0, 0, 0))
        }
    }

    /// Creates a nonce for the connection.
    ///
    /// OPC UA Part 6 states that when `SecurityMode=None`, OpenSecureChannel
    /// messages are not signed or encrypted, nonces are ignored, and the nonce
    /// fields should be set to null. Keep the in-memory nonce empty in that
    /// case so `local_nonce_as_byte_string()` serializes a protocol-compliant
    /// null `ByteString` for strict clients such as KepServerEX.
    pub fn create_random_nonce(&mut self) -> Result<(), StatusCode> {
        self.validate_security()?;
        let length = self.security_policy.secure_channel_nonce_length();
        let mut bytes = Zeroizing::new([0u8; 32]);
        if length > bytes.len() {
            return Err(StatusCode::BadSecurityPolicyRejected);
        }
        random::bytes(&mut bytes[..length]);
        self.local_nonce = ChannelNonce::from_slice(&bytes[..length], length)?;
        Ok(())
    }

    /// Sets the remote certificate
    pub fn set_remote_cert_from_byte_string(
        &mut self,
        remote_cert: &ByteString,
    ) -> Result<(), Error> {
        self.remote_cert = if remote_cert.is_null_or_empty() {
            None
        } else {
            Some(X509::from_byte_string(
                remote_cert,
                DecodeScope::new(self.context().allocation_budget()),
            )?)
        };
        Ok(())
    }

    /// For secure channel requests, validate that the nonce has the correct length.
    pub fn validate_secure_channel_nonce_length(&self, nonce: &ByteString) -> Result<(), Error> {
        if self.security_policy != SecurityPolicy::None
            && nonce.len() != self.security_policy.secure_channel_nonce_length()
        {
            error!(
                "Nonce is invalid length {}, expecting {}. {:?}",
                nonce.len(),
                self.security_policy.secure_channel_nonce_length(),
                nonce.len()
            );
            Err(Error::new(
                StatusCode::BadNonceInvalid,
                "SecureChannel nonce has invalid length",
            ))
        } else {
            Ok(())
        }
    }

    /// Set their nonce which should be the same as the symmetric key
    pub fn set_remote_nonce_from_byte_string(&mut self, value: &ByteString) -> Result<(), Error> {
        self.remote_nonce = ChannelNonce::from_slice(
            value.as_ref(),
            self.security_policy.secure_channel_nonce_length(),
        )?;
        Ok(())
    }

    /// Part 6
    /// 6.7.5
    /// Deriving keys Once the SecureChannel is established the Messages are signed and encrypted with
    /// keys derived from the Nonces exchanged in the OpenSecureChannel call. These keys are derived by passing the Nonces to a pseudo-random function which produces a sequence of bytes from a set of inputs. A pseudo-random function is represented by the following function declaration:
    ///
    /// ```c++
    /// Byte[] PRF( Byte[] secret,  Byte[] seed,  Int32 length,  Int32 offset)
    /// ```
    ///
    /// Where length is the number of bytes to return and offset is a number of bytes from the beginning of the sequence.
    ///
    /// The lengths of the keys that need to be generated depend on the SecurityPolicy used for the channel.
    /// The following information is specified by the SecurityPolicy:
    ///
    /// a) SigningKeyLength (from the DerivedSignatureKeyLength);
    /// b) EncryptingKeyLength (implied by the SymmetricEncryptionAlgorithm);
    /// c) EncryptingBlockSize (implied by the SymmetricEncryptionAlgorithm).
    ///
    /// The parameters passed to the pseudo random function are specified in Table 33.
    ///
    /// Table 33 – Cryptography key generation parameters
    ///
    /// Key | Secret | Seed | Length | Offset
    /// ClientSigningKey | ServerNonce | ClientNonce | SigningKeyLength | 0
    /// ClientEncryptingKey | ServerNonce | ClientNonce | EncryptingKeyLength | SigningKeyLength
    /// ClientInitializationVector | ServerNonce | ClientNonce | EncryptingBlockSize | SigningKeyLength + EncryptingKeyLength
    /// ServerSigningKey | ClientNonce | ServerNonce | SigningKeyLength | 0
    /// ServerEncryptingKey | ClientNonce | ServerNonce | EncryptingKeyLength | SigningKeyLength
    /// ServerInitializationVector | ClientNonce | ServerNonce | EncryptingBlockSize | SigningKeyLength + EncryptingKeyLength
    ///
    /// The Client keys are used to secure Messages sent by the Client. The Server keys
    /// are used to secure Messages sent by the Server.
    ///
    /// Get the deadline as an [`Instant`] for token renewal, used
    /// for timeouts on the server.
    pub fn token_renewal_deadline(&self) -> Instant {
        self.tokens
            .latest()
            .map_or_else(Instant::now, |token| token.timing.accept_until)
    }

    /// Calculates the signature size for a message depending on the supplied security header
    pub fn signature_size(&self, security_header: &SecurityHeader) -> Result<usize, Error> {
        match security_header {
            SecurityHeader::Asymmetric(header) if !header.sender_certificate.is_null() => {
                X509::from_byte_string(
                    &header.sender_certificate,
                    DecodeScope::new(self.context().allocation_budget()),
                )?
                .public_key_size()
                .map_err(|_| Error::new(StatusCode::BadCertificateInvalid, "invalid signing key"))
            }
            SecurityHeader::Asymmetric(_) => Ok(0),
            SecurityHeader::Symmetric(_) => Ok(self.security_policy.symmetric_signature_size()),
        }
    }

    /// Get the plain text block size and minimum padding for this channel.
    /// Only makes sense if security policy is not None, and security mode is
    /// SignAndEncrypt
    pub fn get_padding_block_sizes(
        &self,
        security_header: &SecurityHeader,
        message_type: MessageChunkType,
    ) -> Result<(usize, usize), Error> {
        if self.security_policy == SecurityPolicy::None
            || self.security_mode != MessageSecurityMode::SignAndEncrypt
                && !message_type.is_open_secure_channel()
        {
            return Ok((0, 0));
        }

        match security_header {
            SecurityHeader::Asymmetric(security_header) => {
                if security_header.sender_certificate.is_null() {
                    error!(
                        "Sender has not supplied a certificate so it is doubtful that this will work"
                    );
                    Ok((self.security_policy.plain_block_size(), 1))
                } else {
                    // Padding requires we look at the remote certificate and security policy
                    let x509 = self.remote_cert().ok_or_else(|| {
                        Error::new(
                            StatusCode::BadCertificateInvalid,
                            "Missing server certificate, this is required for asymmetric encryption"
                        )
                    })?;
                    let pk =
                        x509.public_key(DecodeScope::new(self.context().allocation_budget()))?;
                    let padding = self.security_policy.asymmetric_padding_info(pk.size())?;
                    Ok((padding.block_size, padding.minimum_padding))
                }
            }
            SecurityHeader::Symmetric(_) => {
                // Plain text block size comes from policy
                let padding = self.security_policy.symmetric_padding_info();
                Ok((padding.block_size, padding.minimum_padding))
            }
        }
    }

    // Takes an unpadded message chunk and adds padding as well as space to the end to accomodate a signature.
    // Also modifies the message size to include the new padding/signature
    fn add_space_for_padding_and_signature(
        &self,
        message_chunk: &MessageChunk,
        security_header: &SecurityHeader,
        work: &mut SecurityWork,
    ) -> Result<(), Error> {
        let message_type = message_chunk
            .message_header(&self.decoding_options())?
            .message_type;
        let prefix = super::message_chunk::MESSAGE_CHUNK_HEADER_SIZE
            .checked_add(security_header.byte_len())
            .and_then(|n| n.checked_add(8))
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "security prefix overflow",
                )
            })?;
        let body = message_chunk
            .data
            .len()
            .checked_sub(prefix)
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "invalid plaintext chunk",
                )
            })?;
        let signature_size = self.outgoing_signature_size(message_type)?;
        let (block, _, minimum_padding) = self.outgoing_padding_info(message_type)?;
        let bytes_to_encrypt = 8usize
            .checked_add(body)
            .and_then(|n| n.checked_add(signature_size))
            .and_then(|n| n.checked_add(minimum_padding))
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "security padding overflow",
                )
            })?;
        let extra = if block == 0 {
            0
        } else {
            (block - bytes_to_encrypt % block) % block
        };
        let padding_size = minimum_padding.checked_add(extra).ok_or_else(|| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "security padding overflow",
            )
        })?;
        let size = message_chunk
            .data
            .len()
            .checked_add(padding_size)
            .and_then(|n| n.checked_add(signature_size))
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "security workspace overflow",
                )
            })?;
        work.reserve(size)?;
        let data = &mut work.data;
        data.extend_from_slice(&message_chunk.data);
        if padding_size > 0 {
            match minimum_padding {
                1 => data.resize(data.len() + padding_size, ((padding_size - 1) & 0xff) as u8),
                2 => {
                    data.resize(
                        data.len() + padding_size - 1,
                        ((padding_size - 2) & 0xff) as u8,
                    );
                    data.push(((padding_size - 2) >> 8) as u8);
                }
                _ => {
                    return Err(Error::new(
                        StatusCode::BadSecurityChecksFailed,
                        "unsupported padding width",
                    ))
                }
            }
        }
        data.resize(size, 0);
        Self::update_message_size(data, size)?;
        Ok(())
    }

    fn update_message_size(data: &mut [u8], message_size: usize) -> Result<(), Error> {
        // Read and rewrite the message_size in the header
        let mut stream = Cursor::new(data);
        stream.advance(MESSAGE_SIZE_OFFSET);
        let message_size = u32::try_from(message_size).map_err(|_| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "wire chunk size overflow",
            )
        })?;
        write_u32(&mut stream, message_size)
    }

    /// Writes message size and truncates the message to fit.
    pub fn update_message_size_and_truncate(
        mut data: Vec<u8>,
        message_size: usize,
    ) -> Result<Vec<u8>, Error> {
        Self::update_message_size(&mut data[..], message_size)?;
        // Truncate vector to the size
        data.truncate(message_size);
        Ok(data)
    }

    fn log_crypto_data(message: &str, data: &[u8]) {
        crate::debug::log_buffer(message, data);
    }

    /// Exact destination length for one already planned plaintext chunk.
    pub fn encoded_chunk_size(
        &self,
        chunk: &MessageChunk,
        header: &PreparedSecurityHeader,
    ) -> Result<usize, StatusCode> {
        self.validate_security()?;
        if header.incarnation != self.incarnation()?
            || header.policy != self.security_policy
            || header.mode != self.security_mode
            || header.channel_id != self.secure_channel_id
        {
            return Err(StatusCode::BadInvalidState);
        }
        if header
            .expires_at
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(StatusCode::BadSecureChannelTokenUnknown);
        }
        if header
            .outbound_key
            .as_ref()
            .is_some_and(|key| !key.is_admitted_by(self.context().allocation_budget()))
        {
            return Err(StatusCode::BadInvalidArgument);
        }
        if self.security_policy == SecurityPolicy::None
            || self.security_mode == MessageSecurityMode::None
        {
            return Ok(chunk.data.len());
        }
        let kind = chunk.message_header(&self.decoding_options())?.message_type;
        let prefix = super::message_chunk::MESSAGE_CHUNK_HEADER_SIZE
            .checked_add(header.byte_len())
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        let plain_body = chunk
            .data
            .len()
            .checked_sub(prefix)
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        let signature = self.outgoing_signature_size(kind)?;
        let (plain_block, cipher_block, minimum) = self.outgoing_padding_info(kind)?;
        let padded = plain_body
            .checked_add(signature)
            .and_then(|n| n.checked_add(minimum))
            .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
        let size = if plain_block > 0 {
            padded
                .div_ceil(plain_block)
                .checked_mul(cipher_block)
                .and_then(|n| prefix.checked_add(n))
        } else {
            prefix.checked_add(padded)
        };
        size.ok_or(StatusCode::BadEncodingLimitsExceeded)
    }

    /// Applies security to a message chunk and yields a encrypted/signed block to be streamed
    pub fn apply_security(
        &self,
        message_chunk: &MessageChunk,
        security_header: &PreparedSecurityHeader,
        work: &mut SecurityWork,
        dst: &mut [u8],
    ) -> Result<usize, StatusCode> {
        if !work
            .lease
            .is_admitted_by(self.context().allocation_budget())
        {
            return Err(StatusCode::BadInvalidState);
        }
        work.clear();
        let result = (|| {
            let expected = self.encoded_chunk_size(message_chunk, security_header)?;
            if dst.len() < expected {
                return Err(StatusCode::BadEncodingLimitsExceeded);
            }
            if !message_chunk.is_open_secure_channel(&self.decoding_options())
                && self.security_mode != MessageSecurityMode::None
                && security_header.outbound_key.is_none()
            {
                return Err(StatusCode::BadSecurityChecksFailed);
            }
            let size = if self.security_policy != SecurityPolicy::None
                && (self.security_mode == MessageSecurityMode::Sign
                    || self.security_mode == MessageSecurityMode::SignAndEncrypt)
            {
                let encrypted_data_offset = super::message_chunk::MESSAGE_CHUNK_HEADER_SIZE
                    .checked_add(security_header.byte_len())
                    .ok_or(StatusCode::BadEncodingLimitsExceeded)?;
                if encrypted_data_offset
                    .checked_add(8)
                    .is_none_or(|size| size > message_chunk.data.len())
                {
                    return Err(StatusCode::BadEncodingLimitsExceeded);
                }

                // S - Message Header
                // S - Security Header
                // S - Sequence Header - E
                // S - Body            - E
                // S - Padding         - E
                //     Signature       - E

                self.add_space_for_padding_and_signature(message_chunk, security_header, work)?;
                let data = &mut work.data;
                Self::log_crypto_data("Chunk before padding", &message_chunk.data[..]);
                Self::log_crypto_data("Chunk after padding", &data[..]);

                // Encrypted range is from the sequence header to the end
                let encrypted_range = encrypted_data_offset..data.len();

                // Encrypt and sign - open secure channel
                let encrypted_size =
                    if message_chunk.is_open_secure_channel(&self.decoding_options()) {
                        self.asymmetric_sign_and_encrypt(
                            self.security_policy,
                            data,
                            encrypted_range,
                            dst,
                        )?
                    } else {
                        // Symmetric encrypt and sign
                        let signed_range =
                            0..(data.len() - self.security_policy.symmetric_signature_size());
                        self.seal_symmetric(
                            security_header
                                .outbound_key
                                .as_ref()
                                .ok_or(StatusCode::BadSecurityChecksFailed)?,
                            data,
                            signed_range,
                            encrypted_range,
                            dst,
                        )?
                    };

                Self::log_crypto_data("Chunk after encryption", &dst[..encrypted_size]);

                encrypted_size
            } else {
                let size = message_chunk.data.len();
                if size > dst.len() {
                    error!(
                    "The size of the message chunk {} exceeds the size of the destination buffer {}",
                    size,
                    dst.len()
                );
                    return Err(StatusCode::BadEncodingLimitsExceeded);
                }
                dst[..size].copy_from_slice(&message_chunk.data[..]);
                size
            };
            Ok(size)
        })();
        // Every return path retires plaintext, including crypto and allocation failures.
        work.clear();
        result
    }

    fn decode_message_header(
        &self,
        src: &[u8],
    ) -> Result<(MessageChunkHeader, Decoded<SecurityHeader>, usize), Error> {
        let context = self.context();
        let scope = DecodeScope::new(context.allocation_budget());
        let decoding_options = DecodingOptions {
            allocation: Some(&scope),
            ..context.options().clone()
        };
        let mut stream = Cursor::new(&src);
        let message_header = MessageChunkHeader::decode(&mut stream, &decoding_options)?;
        let security_header = SecurityHeader::decode_from_stream(
            &mut stream,
            message_header.message_type.is_open_secure_channel(),
            &decoding_options,
        )?;
        let encrypted_data_offset = stream.position() as usize;
        if message_header.message_size as usize != src.len() {
            return Err(Error::new(
                StatusCode::BadUnexpectedError,
                format!(
                    "The message size {} is not the same as the supplied buffer {}",
                    message_header.message_size,
                    src.len()
                ),
            ));
        }

        Ok((
            message_header,
            scope.finish(security_header),
            encrypted_data_offset,
        ))
    }

    fn decrypt_open_secure_channel(
        &self,
        src: Vec<u8>,
        security_header: &SecurityHeader,
        encrypted_range: Range<usize>,
    ) -> Result<(MessageChunk, SecurityPolicy), Error> {
        // The OpenSecureChannel is the first thing we receive so we must examine
        // the security policy and use it to determine if the packet must be decrypted.

        trace!("Decrypting OpenSecureChannel");

        // Asymmetric decrypt and verify

        let security_header = match security_header {
            SecurityHeader::Asymmetric(security_header) => security_header,
            _ => {
                return Err(Error::new(
                    StatusCode::BadUnexpectedError,
                    format!("Expected asymmetric security header, got {security_header:?}"),
                ));
            }
        };

        // The security policy dictates the encryption / signature algorithms used by the request
        let security_policy_uri = security_header.security_policy_uri.as_ref();
        let security_policy = SecurityPolicy::from_uri(security_policy_uri);
        match security_policy {
            SecurityPolicy::Unknown => {
                return Err(Error::new(
                    StatusCode::BadSecurityPolicyRejected,
                    format!(
                        "Security policy \"{security_policy_uri}\" provided by client is unknown so it is has been rejected"
                    ),
                ));
            }
            SecurityPolicy::None => {
                // Nothing to do
                return Ok((MessageChunk { data: src }, security_policy));
            }
            _ => {}
        }

        // Asymmetric decrypt and verify

        // The OpenSecureChannel Messages are always signed and encrypted if the SecurityMode
        // is not None. Even if the SecurityMode is Sign and not SignAndEncrypt.

        // An OpenSecureChannelRequest uses Asymmetric encryption - decrypt using the server's private
        // key, verify signature with client's public key.

        // This code doesn't *care* if the cert is trusted, merely that it was used to sign the message
        if security_header.sender_certificate.is_null() {
            return Err(Error::new(
                StatusCode::BadCertificateInvalid,
                "Sender certificate is null",
            ));
        }

        let sender_certificate_len = security_header.sender_certificate.len();
        trace!(
            "Sender certificate byte length = {}",
            sender_certificate_len
        );
        let sender_certificate = X509::from_byte_string(
            &security_header.sender_certificate,
            DecodeScope::new(self.context().allocation_budget()),
        )?;

        let verification_key =
            sender_certificate.public_key(DecodeScope::new(self.context().allocation_budget()))?;
        let receiver_thumbprint = &security_header.receiver_certificate_thumbprint;
        trace!("Receiver thumbprint = {:?}", receiver_thumbprint);

        let mut decrypted_data = Vec::new();
        decrypted_data
            .try_reserve_exact(encrypted_range.end)
            .map_err(|_| {
                Error::new(
                    StatusCode::BadOutOfMemory,
                    "incoming crypto workspace allocation failed",
                )
            })?;
        decrypted_data.resize(encrypted_range.end, 0);
        let decrypted_size = self.asymmetric_decrypt_and_verify(
            security_policy,
            &verification_key,
            receiver_thumbprint,
            &src,
            encrypted_range,
            &mut decrypted_data,
        )?;

        let msg = Self::update_message_size_and_truncate(decrypted_data, decrypted_size)?;

        Ok((MessageChunk { data: msg }, security_policy))
    }

    fn decrypt_chunk(
        &self,
        src: Vec<u8>,
        security_header: &SecurityHeader,
        encrypted_start: usize,
    ) -> Result<MessageChunk, Error> {
        let SecurityHeader::Symmetric(security_header) = security_header else {
            return Err(Error::new(
                StatusCode::BadUnexpectedError,
                format!("Expected symmetric security header, got {security_header:?}"),
            ));
        };

        let mut decrypted_data = Vec::new();
        decrypted_data.try_reserve_exact(src.len()).map_err(|_| {
            Error::new(
                StatusCode::BadOutOfMemory,
                "incoming crypto workspace allocation failed",
            )
        })?;
        decrypted_data.resize(src.len(), 0);
        let decrypted_size = self.decrypt_symmetric(
            &src,
            encrypted_start,
            security_header.token_id,
            &mut decrypted_data,
        )?;

        // Value returned from decrypt_symmetric is the end of the actual decrypted data.
        Ok(MessageChunk {
            data: Self::update_message_size_and_truncate(decrypted_data, decrypted_size)?,
        })
    }

    fn is_secure_connection(&self) -> bool {
        !matches!(self.security_policy, SecurityPolicy::None)
            && matches!(
                self.security_mode,
                MessageSecurityMode::Sign | MessageSecurityMode::SignAndEncrypt
            )
    }

    /// Authenticate, validate association/sequence, then commit token observation atomically.
    pub fn receive_chunk(
        &mut self,
        received: ReceivedChunk,
        sequence: &mut Option<super::sequence_number::SequenceNumberHandle>,
    ) -> Result<(ReceivedChunk, Decoded<super::message_chunk_info::ChunkInfo>), Error> {
        let (chunk, policy) = self.verify_received(received)?;
        let info = chunk.chunk_info(self)?;
        if self.secure_channel_id != 0
            && info.message_header.secure_channel_id != self.secure_channel_id
        {
            return Err(Error::new(
                StatusCode::BadSecureChannelIdInvalid,
                "Incoming chunk has a different secure channel",
            ));
        }
        if self.secure_channel_id == 0 && !info.message_header.message_type.is_open_secure_channel()
        {
            return Err(Error::new(
                StatusCode::BadSecureChannelIdInvalid,
                "Data requires an established secure channel",
            ));
        }
        let effective_policy = policy.unwrap_or(self.security_policy);
        if policy.is_some()
            && (self.role != Role::Server || self.secure_channel_id != 0)
            && effective_policy != self.security_policy
        {
            return Err(Error::new(
                StatusCode::BadSecurityPolicyRejected,
                "An established channel cannot change security policy",
            ));
        }
        let mut next_sequence = sequence.clone().unwrap_or_else(|| {
            super::sequence_number::SequenceNumberHandle::new(
                effective_policy.legacy_sequence_numbers(),
            )
        });
        next_sequence.validate_and_increment(info.sequence_header.sequence_number)?;
        if let SecurityHeader::Symmetric(header) = &info.security_header {
            self.tokens.observe(header.token_id, &self.role);
        }
        if self.role == Role::Server && policy.is_some() {
            self.security_policy = effective_policy;
        }
        *sequence = Some(next_sequence);
        Ok((chunk, info))
    }

    /// Validate role selection at actual I/O without mutating prepared material.
    pub(crate) fn validate_send_token(&self, generation: u64) -> Result<(), StatusCode> {
        self.validate_security()?;
        self.tokens.validate_send(generation, &self.role)
    }

    /// Admit the actual alternate plaintext buffer before any crypto destination is allocated.
    pub(crate) fn verify_received(
        &self,
        mut received: ReceivedChunk,
    ) -> Result<(ReceivedChunk, Option<SecurityPolicy>), Error> {
        self.incarnation()
            .map_err(|status| Error::new(status, "Native association identity is unavailable"))?;
        if !received
            .lease
            .is_admitted_by(self.context().allocation_budget())
        {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "incoming chunk belongs to another aggregate domain",
            ));
        }
        let (header, security, offset) = self.decode_message_header(&received.chunk.data)?;
        let policy = if header.message_type.is_open_secure_channel() {
            match security.as_ref() {
                SecurityHeader::Asymmetric(header) => Some(SecurityPolicy::from_uri(
                    header.security_policy_uri.as_ref(),
                )),
                _ => {
                    return Err(Error::new(
                        StatusCode::BadSecurityChecksFailed,
                        "OPN has no asymmetric security header",
                    ))
                }
            }
        } else {
            None
        };
        if policy == Some(SecurityPolicy::Unknown) {
            return Err(Error::new(
                StatusCode::BadSecurityPolicyRejected,
                "unrecognized incoming security policy",
            ));
        }
        if policy.is_none() {
            self.validate_security()
                .map_err(|status| Error::new(status, "Invalid incoming channel configuration"))?;
        }
        if let SecurityHeader::Symmetric(header) = security.as_ref() {
            self.tokens
                .receive(header.token_id, &self.role, Instant::now())?;
        }
        let encrypted = policy.is_some_and(|policy| policy != SecurityPolicy::None)
            || (policy.is_none() && self.is_secure_connection());
        if encrypted && !received.lease.grow(received.chunk.data.len()) {
            return Err(Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "aggregate incoming crypto workspace bytes exhausted",
            ));
        }
        let data = std::mem::take(&mut received.chunk.data);
        let size = header.message_size as usize;
        let chunk = if header.message_type.is_open_secure_channel() {
            self.decrypt_open_secure_channel(data, security.as_ref(), offset..size)?
                .0
        } else if self.is_secure_connection() {
            self.decrypt_chunk(data, security.as_ref(), offset)?
        } else {
            MessageChunk { data }
        };
        received.chunk = chunk;
        if !received.lease.shrink_to(received.chunk.data.capacity()) {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "incoming crypto backing exceeds admitted peak",
            ));
        }
        Ok((received, policy))
    }

    /// Use the security policy to asymmetric encrypt and sign the specified chunk of data.
    /// Signs the source data in place.
    fn asymmetric_sign_and_encrypt(
        &self,
        security_policy: SecurityPolicy,
        src: &mut [u8],
        encrypted_range: Range<usize>,
        dst: &mut [u8],
    ) -> Result<usize, StatusCode> {
        let header_size = encrypted_range.start;

        let signing_key = self
            .private_key
            .as_ref()
            .ok_or(StatusCode::BadCertificateInvalid)?;
        let signing_key_size = signing_key.size();

        let signed_range = 0..(encrypted_range.end - signing_key_size);
        let signature_range = signed_range.end..encrypted_range.end;

        trace!(
            "Header size = {}, Encrypted range = {:?}, Signed range = {:?}, Signature range = {:?}, signature size = {}",
            header_size, encrypted_range, signed_range, signature_range, signing_key_size
        );

        let encryption_key = self
            .remote_cert
            .as_ref()
            .ok_or(StatusCode::BadCertificateInvalid)?
            .public_key(DecodeScope::new(self.context().allocation_budget()))?;

        // Encryption will change the size of the chunk. Since we sign before encrypting, we need to
        // compute that size and change the message header to be that new size
        let cipher_text_size = {
            let plain_text_size = encrypted_range.end - encrypted_range.start;
            let cipher_text_size =
                security_policy.calculate_cipher_text_size(plain_text_size, &encryption_key)?;
            trace!(
                "plain_text_size = {}, encrypted_text_size = {}",
                plain_text_size,
                cipher_text_size
            );
            cipher_text_size
        };
        Self::update_message_size(src, header_size + cipher_text_size)?;
        dst[0..encrypted_range.start].copy_from_slice(&src[0..encrypted_range.start]);

        // Sign the message header, security header, sequence header, body, padding
        let (l, r) = src.split_at_mut(signed_range.end);
        security_policy.asymmetric_sign(signing_key, l, &mut r[0..signing_key_size])?;

        // tmp[signature_range.clone()].copy_from_slice(&signature);
        assert_eq!(encrypted_range.end, signature_range.end);

        Self::log_crypto_data("Chunk after signing", &src[..signature_range.end]);

        // Encrypt the sequence header, payload, signature portion into dst
        let encrypted_size = security_policy.asymmetric_encrypt(
            &encryption_key,
            &src[encrypted_range.clone()],
            &mut dst[encrypted_range.start..],
        )?;

        // Validate encrypted size is right
        if encrypted_size != cipher_text_size {
            error!(
                encrypted_size,
                cipher_text_size, "Asymmetric cipher produced an unexpected length"
            );
            return Err(StatusCode::BadSecurityChecksFailed);
        }

        //{
        //    debug!("Encrypted size in bytes = {} compared to encrypted range {:?}", encrypted_size, encrypted_range);
        //    Self::log_crypto_data("Decrypted data", src);
        //    Self::log_crypto_data("Encrypted data", &dst[0..encrypted_size]);
        //}

        Ok(header_size + encrypted_size)
    }

    fn check_padding_bytes(
        padding_bytes: &[u8],
        expected_padding_byte: u8,
        padding_range_start: usize,
    ) -> Result<(), Error> {
        for (i, b) in padding_bytes.iter().enumerate() {
            if *b != expected_padding_byte {
                return Err(Error::new(
                    StatusCode::BadSecurityChecksFailed,
                    format!(
                        "Expected padding byte {}, got {} at index {}",
                        expected_padding_byte,
                        *b,
                        padding_range_start + i
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Verify that the padding is correct. Padding is expected to be before the supplied padding end index.
    ///
    /// Function returns the padding range so caller can strip the range if it so desires.
    fn verify_padding(
        &self,
        src: &[u8],
        key_size: usize,
        padding_end: usize,
    ) -> Result<Range<usize>, Error> {
        let malformed = || {
            Error::new(
                StatusCode::BadSecurityChecksFailed,
                "Invalid message padding",
            )
        };
        let width = if key_size > 256 { 2 } else { 1 };
        let metadata_start = padding_end.checked_sub(width).ok_or_else(malformed)?;
        let metadata = src.get(metadata_start..padding_end).ok_or_else(malformed)?;
        let low = metadata[0];
        let size = usize::from(low)
            + if width == 2 {
                usize::from(metadata[1]) << 8
            } else {
                0
            };
        let start = padding_end
            .checked_sub(size + width)
            .ok_or_else(malformed)?;
        let padding_range = start..padding_end;
        let repeated = src.get(start..metadata_start + 1).ok_or_else(malformed)?;
        Self::check_padding_bytes(repeated, low, start)?;
        Ok(padding_range)
    }

    #[allow(clippy::too_many_arguments)]
    fn asymmetric_decrypt_and_verify(
        &self,
        security_policy: SecurityPolicy,
        verification_key: &PublicKey,
        receiver_thumbprint: &ByteString,
        src: &[u8],
        encrypted_range: Range<usize>,
        dst: &mut [u8],
    ) -> Result<usize, Error> {
        // Asymmetric encrypt requires the caller supply the security policy
        if !security_policy.is_supported() {
            return Err(Error::new(
                StatusCode::BadSecurityPolicyRejected,
                format!(
                    "Security policy {security_policy} is not supported by asymmetric_decrypt_and_verify and has been rejected"
                ),
            ));
        }

        // Unlike decrypt_symmetric, this code always decrypts and verifies regardless
        // of security mode. This is part of the OpenSecureChannel request on a sign / signencrypt
        // mode connection.

        // The sender_certificate is is the cert used to sign the message, i.e. the client's cert
        //
        // The receiver certificate thumbprint identifies which of our certs was used by the client
        // to encrypt the message. We have to work out from the thumbprint which cert to use

        let our_cert = self.cert.as_ref().ok_or_else(|| {
            Error::new(
                StatusCode::BadCertificateInvalid,
                "missing application certificate",
            )
        })?;
        let our_thumbprint = our_cert.thumbprint().map_err(|_| {
            Error::new(
                StatusCode::BadCertificateInvalid,
                "application certificate digest",
            )
        })?;
        if our_thumbprint.value() != receiver_thumbprint.as_ref() {
            Err(Error::new(
                StatusCode::BadNoValidCertificates,
                "Supplied thumbprint does not match application certificate's thumbprint",
            ))
        } else {
            // Copy message, security header
            dst[..encrypted_range.start].copy_from_slice(&src[..encrypted_range.start]);

            // Decrypt and copy encrypted block
            // Note that the unencrypted size can be less than the encrypted size due to removal
            // of padding, so the ranges that were supplied to this function must be offset to compensate.
            trace!("Decrypting message range {:?}", encrypted_range);
            let private_key = self.private_key.as_ref().ok_or_else(|| {
                Error::new(
                    StatusCode::BadCertificateInvalid,
                    "Missing application private key",
                )
            })?;
            let decrypted_size = security_policy.asymmetric_decrypt(
                private_key,
                &src[encrypted_range.clone()],
                &mut dst[encrypted_range.start..encrypted_range.end],
            )?;
            let verification_key_signature_size = verification_key.size();
            let malformed = || {
                Error::new(
                    StatusCode::BadSecurityChecksFailed,
                    "Invalid asymmetric message layout",
                )
            };
            let decrypted_end = encrypted_range
                .start
                .checked_add(decrypted_size)
                .filter(|end| *end <= encrypted_range.end)
                .ok_or_else(malformed)?;
            let signature_dst_offset = decrypted_end
                .checked_sub(verification_key_signature_size)
                .filter(|end| *end >= encrypted_range.start + 8)
                .ok_or_else(malformed)?;
            let signature_range_dst =
                signature_dst_offset..(signature_dst_offset + verification_key_signature_size);

            // The signed range is from 0 to the end of the plaintext except for key size
            let signed_range_dst = 0..signature_dst_offset;

            // Self::log_crypto_data("Decrypted data = ", &dst[..signature_range_dst.end]);

            // Verify signature (contained encrypted portion) using verification key
            trace!(
                "Verifying signature range {:?} with signature at {:?}",
                signed_range_dst,
                signature_range_dst
            );
            // Padding width follows the receiver's encryption key; borrow its original width.
            let key_size = private_key.size();
            security_policy.asymmetric_verify_signature(
                verification_key,
                &dst[signed_range_dst],
                &dst[signature_range_dst.clone()],
            )?;

            // Verify that the padding is correct
            let padding_range = self.verify_padding(dst, key_size, signature_range_dst.start)?;
            if padding_range.start < encrypted_range.start + 8 {
                return Err(malformed());
            }

            // Decrypted and verified into dst
            Ok(padding_range.start)
        }
    }

    /// Set the local nonce.
    pub fn set_local_nonce(&mut self, value: &[u8]) -> Result<(), StatusCode> {
        self.local_nonce =
            ChannelNonce::from_slice(value, self.security_policy.secure_channel_nonce_length())?;
        Ok(())
    }

    /// Borrow the original inline local nonce.
    pub fn local_nonce(&self) -> &[u8] {
        self.local_nonce.as_slice()
    }

    /// The outgoing wire DTO retains its own request admission.
    pub fn local_nonce_as_byte_string(&self) -> ByteString {
        if self.local_nonce.as_slice().is_empty() {
            ByteString::null()
        } else {
            ByteString::from(self.local_nonce.as_slice())
        }
    }

    /// Replace an inline policy-exact peer nonce.
    pub fn set_remote_nonce(&mut self, value: &[u8]) -> Result<(), StatusCode> {
        self.remote_nonce =
            ChannelNonce::from_slice(value, self.security_policy.secure_channel_nonce_length())?;
        Ok(())
    }

    /// Borrow the original inline remote nonce.
    pub fn remote_nonce(&self) -> &[u8] {
        self.remote_nonce.as_slice()
    }

    /// The outgoing wire DTO retains its own request admission.
    pub fn remote_nonce_as_byte_string(&self) -> ByteString {
        if self.remote_nonce.as_slice().is_empty() {
            ByteString::null()
        } else {
            ByteString::from(self.remote_nonce.as_slice())
        }
    }

    fn get_remote_keys(&self, token_id: u32) -> Option<&AesDerivedKeys> {
        self.tokens
            .receive(token_id, &self.role, Instant::now())
            .ok()?
            .remote
            .as_deref()
    }

    /// Encode data using security. Destination buffer is expected to be same size as src and expected
    /// to have space for for a signature if a signature is to be appended
    ///
    /// Signing is done first and then encryption
    ///
    /// S - Message Header
    /// S - Security Header
    /// S - Sequence Header - E
    /// S - Body            - E
    /// S - Padding         - E
    ///     Signature       - E
    pub(crate) fn seal_symmetric(
        &self,
        keys: &AesDerivedKeys,
        src: &mut [u8],
        signed_range: Range<usize>,
        encrypted_range: Range<usize>,
        dst: &mut [u8],
    ) -> Result<usize, StatusCode> {
        self.validate_security()?;
        let encrypted_size = match self.security_mode {
            MessageSecurityMode::None => return Err(StatusCode::BadSecurityModeRejected),
            MessageSecurityMode::Sign => {
                trace!("encrypt_and_sign security mode == Sign");
                let size = self.symmetric_sign_in_place(keys, src, signed_range)?;
                dst[0..size].copy_from_slice(&src[0..size]);
                size
            }
            MessageSecurityMode::SignAndEncrypt => {
                trace!(
                    "encrypt_and_sign security mode == SignAndEncrypt, signed_range = {:?}, encrypted_range = {:?}",
                    signed_range, encrypted_range
                );

                // Sign the block
                self.symmetric_sign_in_place(keys, src, signed_range)?;

                // Encrypt the sequence header, payload, signature
                let encrypted_size = self.security_policy.symmetric_encrypt(
                    keys,
                    &src[encrypted_range.clone()],
                    &mut dst[encrypted_range.start..],
                )?;
                // Copy the message header / security header
                dst[..encrypted_range.start].copy_from_slice(&src[..encrypted_range.start]);

                encrypted_range.start + encrypted_size
            }
            MessageSecurityMode::Invalid => {
                return Err(StatusCode::BadSecurityModeRejected);
            }
        };
        Ok(encrypted_size)
    }

    fn symmetric_sign_in_place(
        &self,
        keys: &AesDerivedKeys,
        buf: &mut [u8],
        signed_range: Range<usize>,
    ) -> Result<usize, StatusCode> {
        let signature_size = self.security_policy.symmetric_signature_size();
        trace!(
            "signed_range = {:?}, signature len = {}",
            signed_range,
            signature_size
        );

        // Sign the message header, security header, sequence header, body, padding
        let (l, r) = buf.split_at_mut(signed_range.end);
        self.security_policy
            .symmetric_sign(keys, l, &mut r[0..signature_size])?;

        Ok(signed_range.end + signature_size)
    }

    /// Authenticate into the original admitted plaintext destination before publication.
    pub(crate) fn decrypt_symmetric(
        &self,
        src: &[u8],
        encrypted_start: usize,
        token_id: u32,
        dst: &mut [u8],
    ) -> Result<usize, Error> {
        self.validate_security()
            .map_err(|status| Error::new(status, "Invalid incoming channel configuration"))?;
        let dst = dst.get_mut(..src.len()).ok_or_else(|| {
            Error::new(
                StatusCode::BadInvalidArgument,
                "Plaintext destination is too short",
            )
        })?;
        if self.security_mode == MessageSecurityMode::None {
            dst.copy_from_slice(src);
            return Ok(src.len());
        }
        let malformed = || {
            Error::new(
                StatusCode::BadSecurityChecksFailed,
                "Invalid symmetric message layout",
            )
        };
        let signature_start = src
            .len()
            .checked_sub(self.security_policy.symmetric_signature_size())
            .ok_or_else(malformed)?;
        if encrypted_start
            .checked_add(8)
            .is_none_or(|minimum| minimum > signature_start)
        {
            return Err(malformed());
        }
        let keys = self.get_remote_keys(token_id).ok_or_else(|| {
            Error::new(
                StatusCode::BadSecureChannelTokenUnknown,
                "Missing or expired channel token",
            )
        })?;
        if self.security_mode == MessageSecurityMode::Sign {
            self.security_policy.symmetric_verify_signature(
                keys,
                &src[..signature_start],
                &src[signature_start..],
            )?;
            dst.copy_from_slice(src);
            return Ok(signature_start);
        }
        let ciphertext = src.get(encrypted_start..).ok_or_else(malformed)?;
        let block_size = self.security_policy.plain_block_size();
        if block_size == 0 || ciphertext.is_empty() || !ciphertext.len().is_multiple_of(block_size)
        {
            return Err(malformed());
        }
        dst[..encrypted_start].copy_from_slice(&src[..encrypted_start]);
        let decrypted_size = self.security_policy.symmetric_decrypt(
            keys,
            ciphertext,
            &mut dst[encrypted_start..],
        )?;
        if decrypted_size != ciphertext.len() {
            return Err(malformed());
        }
        self.security_policy.symmetric_verify_signature(
            keys,
            &dst[..signature_start],
            &dst[signature_start..],
        )?;
        // Signature verification precedes reading attacker-controlled padding. No caller can
        // interpret the destination until this function returns a successful body boundary.
        let padding = self.verify_padding(
            dst,
            self.security_policy.encrypting_key_length(),
            signature_start,
        )?;
        if padding.start < encrypted_start + 8 {
            return Err(malformed());
        }
        Ok(padding.start)
    }
}

#[cfg(test)]
mod renewal_deadline_tests {
    use super::*;

    #[test]
    fn revised_lifetime_is_milliseconds_with_exact_bounded_overlap() {
        let wall = DateTime::now();
        let now = Instant::now();
        let mut token = ChannelSecurityToken {
            channel_id: 1,
            token_id: 1,
            created_at: wall,
            revised_lifetime: 2000,
        };
        let timing = TokenTiming::new(&token, wall, now).expect("Valid token timing");
        assert_eq!(
            timing.renew_at,
            now + std::time::Duration::from_millis(1500)
        );
        assert_eq!(
            timing.send_until,
            now + std::time::Duration::from_millis(2000)
        );
        assert_eq!(
            timing.accept_until,
            now + std::time::Duration::from_millis(2500)
        );
        assert!(TokenTiming::new(&token, wall + Duration::seconds(3), now).is_err());
        token.revised_lifetime = u32::MAX;
        assert_eq!(
            TokenTiming::new(&token, wall, now)
                .expect("Bounded UInt32 lifetime")
                .accept_until
                .duration_since(now)
                .as_millis(),
            5_368_709_119
        );
        assert!(
            !SecureChannel::new_no_certificate_store(Role::Client).should_renew_security_token()
        );
    }
}
#[cfg(test)]
mod key_ownership_tests;
#[cfg(test)]
mod token_lifecycle_tests;
