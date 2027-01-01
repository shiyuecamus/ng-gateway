//! RSA keys and checked OPC UA block operations owned by the AWS-LC provider.

use std::fmt;

use aws_lc_rs::{
    encoding::{AsDer, Pkcs8V1Der},
    rand::SystemRandom,
    rsa::{
        KeySize, OaepPrivateDecryptingKey, OaepPublicEncryptingKey, Pkcs1PrivateDecryptingKey,
        Pkcs1PublicEncryptingKey, PrivateDecryptingKey, PublicEncryptingKey, OAEP_SHA1_MGF1SHA1,
        OAEP_SHA256_MGF1SHA256,
    },
    signature::{self, KeyPair, RsaKeyPair},
};
use ng_gateway_pki::pem::{Document, Kind, Limits, Role};
use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::{
    admission::{shared::SharedDecoded, DecodeScope},
    EncodingResult, Error, StatusCode,
};
use x509_cert::der::Decode;
use zeroize::Zeroizing;

/// Supported RSA encryption schemes with their exact protocol padding overhead.
#[derive(Clone, Copy, Debug)]
pub enum RsaEncryptionAlgorithm {
    /// Legacy PKCS#1 v1.5 encryption.
    Pkcs1v15,
    /// OAEP with SHA-1 for both the digest and MGF1.
    OaepSha1,
    /// OAEP with SHA-256 for both the digest and MGF1.
    OaepSha256,
}

impl RsaEncryptionAlgorithm {
    /// Reject an impossible block before division, allocation or provider work.
    pub fn plaintext_block_size(self, key_bytes: usize) -> EncodingResult<usize> {
        let overhead = match self {
            Self::Pkcs1v15 => 11,
            Self::OaepSha1 => 42,
            Self::OaepSha256 => 66,
        };
        key_bytes
            .checked_sub(overhead)
            .filter(|n| *n != 0)
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadSecurityChecksFailed,
                    "RSA key cannot hold the selected padding",
                )
            })
    }

    /// Calculate the exact ciphertext length without overflowing a block count.
    pub fn ciphertext_size(
        self,
        key_bytes: usize,
        plaintext_bytes: usize,
    ) -> EncodingResult<usize> {
        let block = self.plaintext_block_size(key_bytes)?;
        plaintext_bytes
            .div_ceil(block)
            .checked_mul(key_bytes)
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "RSA ciphertext length overflows",
                )
            })
    }
}

/// RSA signature profiles recognized in OPC UA security policies.
#[derive(Clone, Copy, Debug)]
pub enum RsaSignatureAlgorithm {
    /// Deprecated PKCS#1 v1.5 with SHA-1, rejected for both signing and verification.
    Pkcs1Sha1,
    /// PKCS#1 v1.5 with SHA-256.
    Pkcs1Sha256,
    /// PSS with SHA-256 and a digest-sized salt.
    PssSha256,
}

struct PrivateMaterial {
    signing: RsaKeyPair,
    decrypting: PrivateDecryptingKey,
}

impl TryFrom<RsaKeyPair> for PrivateMaterial {
    type Error = Error;

    fn try_from(signing: RsaKeyPair) -> EncodingResult<Self> {
        // AWS-LC exposes separate native keys. Its owned PKCS#8 buffer zeroizes on drop.
        let encoded: Pkcs8V1Der<'static> = signing.as_der().map_err(|_| operation_failed())?;
        let decrypting =
            PrivateDecryptingKey::from_pkcs8(encoded.as_ref()).map_err(|_| operation_failed())?;
        Ok(Self {
            signing,
            decrypting,
        })
    }
}

/// An immutable private key; clones retain the same native material and original owner.
/// The resident Rust record and borrowed canonical public DER retain admission. Provider
/// internal key allocations and transient native work remain unmeasured.
#[derive(Clone)]
pub struct PrivateKey {
    material: SharedDecoded<PrivateMaterial>,
}

struct PublicMaterial {
    encrypting: PublicEncryptingKey,
    pkcs1: Vec<u8>,
}

/// A public-only native key and its admitted canonical verification encoding.
#[derive(Clone)]
pub struct PublicKey {
    material: SharedDecoded<PublicMaterial>,
}

impl fmt::Debug for PrivateKey {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("PrivateKey")
            .field("bits", &self.bit_length())
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for PublicKey {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("PublicKey")
            .field("bits", &self.bit_length())
            .finish_non_exhaustive()
    }
}

fn invalid_key() -> Error {
    Error::new(
        StatusCode::BadCertificateInvalid,
        "Invalid or unsupported RSA key material",
    )
}

fn operation_failed() -> Error {
    Error::new(StatusCode::BadSecurityChecksFailed, "RSA operation failed")
}

fn rsa_algorithm(algorithm: x509_cert::spki::AlgorithmIdentifierRef<'_>) -> EncodingResult<()> {
    if algorithm.oid != const_oid::db::rfc5912::RSA_ENCRYPTION
        || algorithm.parameters.is_some_and(|p| !p.is_null())
    {
        return Err(invalid_key());
    }
    Ok(())
}

fn validate_public_parts(modulus: &[u8], exponent: &[u8]) -> EncodingResult<()> {
    let first = modulus.first().ok_or_else(invalid_key)?;
    let bits = modulus
        .len()
        .checked_mul(8)
        .and_then(|bits| bits.checked_sub(first.leading_zeros() as usize))
        .ok_or_else(invalid_key)?;
    if !(2048..=4096).contains(&bits) || exponent.len() > 5 {
        return Err(invalid_key());
    }
    let exponent = exponent
        .iter()
        .try_fold(0u64, |value, byte| {
            value.checked_mul(256)?.checked_add(u64::from(*byte))
        })
        .ok_or_else(invalid_key)?;
    // Preserve the previous public exponent bound before allocating provider BIGNUMs.
    if !(2..=(1u64 << 33) - 1).contains(&exponent) {
        return Err(invalid_key());
    }
    Ok(())
}

impl PrivateKey {
    /// Generate an RSA key of 2048, 3072 or 4096 bits.
    pub fn generate(bits: u32, scope: DecodeScope) -> EncodingResult<Self> {
        let size = match bits {
            0..=2047 => {
                return Err(Error::new(
                    StatusCode::BadSecurityPolicyRejected,
                    "RSA keys must be at least 2048 bits",
                ))
            }
            2048 => KeySize::Rsa2048,
            3072 => KeySize::Rsa3072,
            4096 => KeySize::Rsa4096,
            _ => {
                return Err(Error::new(
                    StatusCode::BadNotSupported,
                    "RSA key generation supports 2048, 3072 or 4096 bits",
                ))
            }
        };
        let material = SharedDecoded::build(scope, |scope| {
            // Reserve the concrete key record before entering bounded provider generation.
            scope.reserve_array::<PrivateMaterial>(1)?;
            let signing = RsaKeyPair::generate(size).map_err(|_| operation_failed())?;
            // The provider creates this canonical DER; admit its real retained bytes before
            // publication. Its private allocation peaks are outside the data measure.
            scope.reserve_array::<u8>(signing.public_key().as_ref().len())?;
            let material = PrivateMaterial::try_from(signing)?;
            if material.decrypting.key_size_bits() != bits as usize {
                return Err(operation_failed());
            }
            Ok(material)
        })?;
        Ok(Self { material })
    }

    /// Import exactly one complete PKCS#1 or PKCS#8 key; no trailing block is ignored.
    pub fn from_pem(input: &[u8], scope: DecodeScope) -> EncodingResult<Self> {
        let document = Document::parse(
            input,
            Role::PrivateKey,
            Limits {
                encoded_bytes: 16 * 1024,
                decoded_block_bytes: 12 * 1024,
                decoded_total_bytes: 12 * 1024,
                blocks: 1,
            },
        )
        .map_err(|_| invalid_key())?;
        let block = document
            .blocks()
            .next()
            .ok_or_else(invalid_key)?
            .map_err(|_| invalid_key())?;
        let kind = block.kind();
        let temporary = scope.child()?;
        let mut bytes = Zeroizing::new(temporary.vector::<u8>(block.decoded_len())?);
        bytes.resize(block.decoded_len(), 0);
        block.decode_into(&mut bytes).map_err(|_| invalid_key())?;
        let bytes = temporary.finish(bytes);
        Self::from_der(&bytes, kind, scope)
    }

    fn from_der(bytes: &[u8], kind: Kind, scope: DecodeScope) -> EncodingResult<Self> {
        let pkcs1_bytes = match kind {
            Kind::Pkcs8PrivateKey => {
                let info = pkcs8::PrivateKeyInfo::from_der(bytes).map_err(|_| invalid_key())?;
                rsa_algorithm(info.algorithm)?;
                info.private_key
            }
            Kind::Pkcs1PrivateKey => bytes,
            _ => return Err(invalid_key()),
        };
        let key = pkcs1::RsaPrivateKey::from_der(pkcs1_bytes).map_err(|_| invalid_key())?;
        validate_public_parts(key.modulus.as_bytes(), key.public_exponent.as_bytes())?;
        let material = SharedDecoded::build(scope, |scope| {
            scope.reserve_array::<PrivateMaterial>(1)?;
            let material = match kind {
                Kind::Pkcs8PrivateKey => PrivateMaterial {
                    signing: RsaKeyPair::from_pkcs8(bytes).map_err(|_| invalid_key())?,
                    decrypting: PrivateDecryptingKey::from_pkcs8(bytes)
                        .map_err(|_| invalid_key())?,
                },
                Kind::Pkcs1PrivateKey => PrivateMaterial::try_from(
                    RsaKeyPair::from_der(bytes).map_err(|_| invalid_key())?,
                )?,
                _ => return Err(invalid_key()),
            };
            scope.reserve_array::<u8>(material.signing.public_key().as_ref().len())?;
            Ok(material)
        })?;
        Ok(Self { material })
    }

    /// Original aggregate domain retained by every observer of this native key.
    pub fn allocation_budget(&self) -> &ByteBudget {
        self.material.allocation_budget()
    }

    /// Modulus width in bytes, including any non-byte-aligned leading bits.
    pub fn size(&self) -> usize {
        self.material.signing.public_modulus_len()
    }

    /// Exact modulus length in bits reported by the native provider.
    pub fn bit_length(&self) -> usize {
        self.material.decrypting.key_size_bits()
    }

    /// Export into admitted, zeroizing caller-owned backing.
    pub fn pkcs8_der(&self, scope: &DecodeScope) -> EncodingResult<Zeroizing<Vec<u8>>> {
        let encoded: Pkcs8V1Der<'static> =
            self.material.signing.as_der().map_err(|_| invalid_key())?;
        let mut bytes = Zeroizing::new(scope.vector::<u8>(encoded.as_ref().len())?);
        bytes.extend_from_slice(encoded.as_ref());
        Ok(bytes)
    }

    pub(crate) fn public_key_der(&self) -> &[u8] {
        self.material.signing.public_key().as_ref()
    }

    /// Sign directly into the original target; short destinations fail before provider work.
    pub fn sign(
        &self,
        algorithm: RsaSignatureAlgorithm,
        data: &[u8],
        out: &mut [u8],
    ) -> EncodingResult<usize> {
        let encoding: &dyn signature::RsaEncoding = match algorithm {
            RsaSignatureAlgorithm::Pkcs1Sha1 => {
                return Err(Error::new(
                    StatusCode::BadSecurityPolicyRejected,
                    "RSA PKCS#1 SHA-1 signing is deprecated",
                ))
            }
            RsaSignatureAlgorithm::Pkcs1Sha256 => &signature::RSA_PKCS1_SHA256,
            RsaSignatureAlgorithm::PssSha256 => &signature::RSA_PSS_SHA256,
        };
        let out = out.get_mut(..self.size()).ok_or_else(operation_failed)?;
        self.material
            .signing
            .sign(encoding, &SystemRandom::new(), data, out)
            .map_err(|_| operation_failed())?;
        Ok(out.len())
    }

    pub(crate) fn decrypt(
        &self,
        algorithm: RsaEncryptionAlgorithm,
        source: &[u8],
        target: &mut [u8],
    ) -> EncodingResult<usize> {
        let block = self.size();
        if !source.len().is_multiple_of(block) {
            return Err(operation_failed());
        }
        algorithm.plaintext_block_size(block)?;
        // Provider output requires a modulus-sized destination. A bounded erased stack block
        // preserves the caller's actual plaintext target even when it is smaller than the key.
        let mut scratch = Zeroizing::new([0u8; 512]);
        let mut written = 0usize;
        let result = (|| {
            for cipher in source.chunks_exact(block) {
                let buffer = scratch.get_mut(..block).ok_or_else(operation_failed)?;
                let count = match algorithm {
                    RsaEncryptionAlgorithm::Pkcs1v15 => {
                        Pkcs1PrivateDecryptingKey::new(self.material.decrypting.clone())
                            .and_then(|key| key.decrypt(cipher, buffer))
                            .map(|plain| plain.len())
                    }
                    RsaEncryptionAlgorithm::OaepSha1 | RsaEncryptionAlgorithm::OaepSha256 => {
                        let digest = match algorithm {
                            RsaEncryptionAlgorithm::OaepSha1 => &OAEP_SHA1_MGF1SHA1,
                            _ => &OAEP_SHA256_MGF1SHA256,
                        };
                        OaepPrivateDecryptingKey::new(self.material.decrypting.clone())
                            .and_then(|key| key.decrypt(digest, cipher, buffer, None))
                            .map(|plain| plain.len())
                    }
                }
                .map_err(|_| operation_failed())?;
                let end = written.checked_add(count).ok_or_else(operation_failed)?;
                target
                    .get_mut(written..end)
                    .ok_or_else(operation_failed)?
                    .copy_from_slice(&buffer[..count]);
                written = end;
            }
            Ok(written)
        })();
        if result.is_err() {
            // A later malformed block must not leave earlier plaintext in the caller's target.
            target.fill(0);
        }
        result
    }
}

impl PublicKey {
    /// Validate one complete RSA SPKI and publish only public native material.
    pub fn from_spki(encoded: &[u8], scope: DecodeScope) -> EncodingResult<Self> {
        let info = x509_cert::spki::SubjectPublicKeyInfoRef::from_der(encoded)
            .map_err(|_| invalid_key())?;
        rsa_algorithm(info.algorithm)?;
        let pkcs1 = info.subject_public_key.as_bytes().ok_or_else(invalid_key)?;
        let parts = pkcs1::RsaPublicKey::from_der(pkcs1).map_err(|_| invalid_key())?;
        validate_public_parts(parts.modulus.as_bytes(), parts.public_exponent.as_bytes())?;
        let material = SharedDecoded::build(scope, |scope| {
            scope.reserve_array::<PublicMaterial>(1)?;
            let encrypting = PublicEncryptingKey::from_der(encoded).map_err(|_| invalid_key())?;
            let mut bytes = scope.vector::<u8>(pkcs1.len())?;
            bytes.extend_from_slice(pkcs1);
            Ok(PublicMaterial {
                encrypting,
                pkcs1: bytes,
            })
        })?;
        Ok(Self { material })
    }

    /// Native modulus width in bytes.
    pub fn size(&self) -> usize {
        self.material.encrypting.key_size_bytes()
    }

    /// Exact native modulus length in bits.
    pub fn bit_length(&self) -> usize {
        self.material.encrypting.key_size_bits()
    }

    /// Verify a SHA-256 signature. Deprecated SHA-1 signatures always fail.
    pub fn verify(&self, algorithm: RsaSignatureAlgorithm, data: &[u8], signature: &[u8]) -> bool {
        let parameters = match algorithm {
            RsaSignatureAlgorithm::Pkcs1Sha1 => return false,
            RsaSignatureAlgorithm::Pkcs1Sha256 => &signature::RSA_PKCS1_2048_8192_SHA256,
            RsaSignatureAlgorithm::PssSha256 => &signature::RSA_PSS_2048_8192_SHA256,
        };
        signature::UnparsedPublicKey::new(parameters, &self.material.pkcs1)
            .verify(data, signature)
            .is_ok()
    }

    pub(crate) fn encrypt(
        &self,
        algorithm: RsaEncryptionAlgorithm,
        source: &[u8],
        target: &mut [u8],
    ) -> EncodingResult<usize> {
        let cipher_block = self.size();
        let plain_block = algorithm.plaintext_block_size(cipher_block)?;
        let required = algorithm.ciphertext_size(cipher_block, source.len())?;
        if target.len() < required {
            return Err(operation_failed());
        }
        let mut written = 0usize;
        for plain in source.chunks(plain_block) {
            let end = written
                .checked_add(cipher_block)
                .ok_or_else(operation_failed)?;
            let buffer = target.get_mut(written..end).ok_or_else(operation_failed)?;
            let count = match algorithm {
                RsaEncryptionAlgorithm::Pkcs1v15 => {
                    Pkcs1PublicEncryptingKey::new(self.material.encrypting.clone())
                        .and_then(|key| key.encrypt(plain, buffer))
                        .map(|cipher| cipher.len())
                }
                RsaEncryptionAlgorithm::OaepSha1 | RsaEncryptionAlgorithm::OaepSha256 => {
                    let digest = match algorithm {
                        RsaEncryptionAlgorithm::OaepSha1 => &OAEP_SHA1_MGF1SHA1,
                        _ => &OAEP_SHA256_MGF1SHA256,
                    };
                    OaepPublicEncryptingKey::new(self.material.encrypting.clone())
                        .and_then(|key| key.encrypt(digest, plain, buffer, None))
                        .map(|cipher| cipher.len())
                }
            }
            .map_err(|_| operation_failed())?;
            if count != cipher_block {
                return Err(operation_failed());
            }
            written = end;
        }
        Ok(written)
    }
}

#[cfg(test)]
mod tests;
