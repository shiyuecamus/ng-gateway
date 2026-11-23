//! PBES2 encryption.

use super::{EncryptionScheme, Kdf, Parameters, Pbkdf2Params, Pbkdf2Prf};
use crate::{Error, Result};
use cbc::cipher::{
    block_padding::Pkcs7, BlockCipher, BlockDecryptMut, BlockEncryptMut, KeyInit, KeyIvInit,
};
use pbkdf2::{
    hmac::digest::{
        block_buffer::Eager,
        core_api::{BlockSizeUser, BufferKindUser, CoreProxy, FixedOutputCore, UpdateCore},
        generic_array::typenum::{IsLess, Le, NonZero, U256},
        HashMarker,
    },
    pbkdf2_hmac,
};
use scrypt::scrypt;
use zeroize::Zeroizing;

/// Maximum size of a derived encryption key
const MAX_KEY_LEN: usize = 32;

fn cbc_encrypt<'a, C: BlockEncryptMut + BlockCipher + KeyInit>(
    es: EncryptionScheme<'_>,
    key: &[u8],
    iv: &[u8],
    buffer: &'a mut [u8],
    pos: usize,
) -> Result<&'a [u8]> {
    cbc::Encryptor::<C>::new_from_slices(key, iv)
        .map_err(|_| es.to_alg_params_invalid())?
        .encrypt_padded_mut::<Pkcs7>(buffer, pos)
        .map_err(|_| Error::EncryptFailed)
}

fn cbc_decrypt<'a, C: BlockDecryptMut + BlockCipher + KeyInit>(
    es: EncryptionScheme<'_>,
    key: &[u8],
    iv: &[u8],
    buffer: &'a mut [u8],
) -> Result<&'a [u8]> {
    cbc::Decryptor::<C>::new_from_slices(key, iv)
        .map_err(|_| es.to_alg_params_invalid())?
        .decrypt_padded_mut::<Pkcs7>(buffer)
        .map_err(|_| Error::EncryptFailed)
}

pub fn encrypt_in_place<'b>(
    params: &Parameters<'_>,
    password: impl AsRef<[u8]>,
    buf: &'b mut [u8],
    pos: usize,
) -> Result<&'b [u8]> {
    let es = params.encryption;
    // Derive directly into the final erasing owner and borrow it into the cipher.
    let mut key_storage = Zeroizing::new([0u8; MAX_KEY_LEN]);
    let key = key_storage
        .get_mut(..es.key_size())
        .ok_or_else(|| es.to_alg_params_invalid())?;
    derive_key(password.as_ref(), &params.kdf, key)?;

    match es {
        EncryptionScheme::Aes128Cbc { iv } => cbc_encrypt::<aes::Aes128Enc>(es, key, iv, buf, pos),
        EncryptionScheme::Aes192Cbc { iv } => cbc_encrypt::<aes::Aes192Enc>(es, key, iv, buf, pos),
        EncryptionScheme::Aes256Cbc { iv } => cbc_encrypt::<aes::Aes256Enc>(es, key, iv, buf, pos),
        #[cfg(feature = "3des")]
        EncryptionScheme::DesEde3Cbc { iv } => cbc_encrypt::<des::TdesEde3>(es, key, iv, buf, pos),
        #[cfg(feature = "des-insecure")]
        EncryptionScheme::DesCbc { .. } => Err(Error::UnsupportedAlgorithm {
            oid: super::DES_CBC_OID,
        }),
    }
}

/// Decrypt a message encrypted with PBES2-based key derivation
pub fn decrypt_in_place<'a>(
    params: &Parameters<'_>,
    password: impl AsRef<[u8]>,
    buf: &'a mut [u8],
) -> Result<&'a [u8]> {
    let es = params.encryption;
    // Derive directly into the final erasing owner and borrow it into the cipher.
    let mut key_storage = Zeroizing::new([0u8; MAX_KEY_LEN]);
    let key = key_storage
        .get_mut(..es.key_size())
        .ok_or_else(|| es.to_alg_params_invalid())?;
    derive_key(password.as_ref(), &params.kdf, key)?;

    match es {
        EncryptionScheme::Aes128Cbc { iv } => cbc_decrypt::<aes::Aes128Dec>(es, key, iv, buf),
        EncryptionScheme::Aes192Cbc { iv } => cbc_decrypt::<aes::Aes192Dec>(es, key, iv, buf),
        EncryptionScheme::Aes256Cbc { iv } => cbc_decrypt::<aes::Aes256Dec>(es, key, iv, buf),
        #[cfg(feature = "3des")]
        EncryptionScheme::DesEde3Cbc { iv } => cbc_decrypt::<des::TdesEde3>(es, key, iv, buf),
        #[cfg(feature = "des-insecure")]
        EncryptionScheme::DesCbc { iv } => cbc_decrypt::<des::Des>(es, key, iv, buf),
    }
}

/// Write the derived key into the caller's erasing buffer.
fn derive_key(password: &[u8], kdf: &Kdf<'_>, key: &mut [u8]) -> Result<()> {
    if let Some(len) = kdf.key_length() {
        if key.len() != usize::from(len) {
            return Err(kdf.to_alg_params_invalid());
        }
    }

    match kdf {
        Kdf::Pbkdf2(params) => match params.prf {
            #[cfg(feature = "sha1-insecure")]
            Pbkdf2Prf::HmacWithSha1 => derive_with_pbkdf2::<sha1::Sha1>(password, params, key),
            #[cfg(not(feature = "sha1-insecure"))]
            Pbkdf2Prf::HmacWithSha1 => {
                return Err(Error::UnsupportedAlgorithm {
                    oid: super::HMAC_WITH_SHA1_OID,
                })
            }
            Pbkdf2Prf::HmacWithSha224 => derive_with_pbkdf2::<sha2::Sha224>(password, params, key),
            Pbkdf2Prf::HmacWithSha256 => derive_with_pbkdf2::<sha2::Sha256>(password, params, key),
            Pbkdf2Prf::HmacWithSha384 => derive_with_pbkdf2::<sha2::Sha384>(password, params, key),
            Pbkdf2Prf::HmacWithSha512 => derive_with_pbkdf2::<sha2::Sha512>(password, params, key),
        },
        Kdf::Scrypt(params) => {
            scrypt(password, params.salt, &params.try_into()?, key).map_err(|_| {
                Error::AlgorithmParametersInvalid {
                    oid: super::SCRYPT_OID,
                }
            })?
        }
    }
    Ok(())
}

/// Run the selected PBKDF2 PRF with the original salt and iteration count.
fn derive_with_pbkdf2<D>(password: &[u8], params: &Pbkdf2Params<'_>, key: &mut [u8])
where
    D: CoreProxy,
    D::Core: Sync
        + HashMarker
        + UpdateCore
        + FixedOutputCore
        + BufferKindUser<BufferKind = Eager>
        + Default
        + Clone,
    <D::Core as BlockSizeUser>::BlockSize: IsLess<U256>,
    Le<<D::Core as BlockSizeUser>::BlockSize, U256>: NonZero,
{
    pbkdf2_hmac::<D>(password, params.salt, params.iteration_count, key);
}
