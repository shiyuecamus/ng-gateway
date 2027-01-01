// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Symmetric encryption / decryption wrapper.

use std::{fmt, result::Result};
use zeroize::Zeroizing;

use aes::cipher::{block_padding::NoPadding, BlockDecryptMut, BlockEncryptMut, KeyIvInit};

use opcua_types::status_code::StatusCode;
use opcua_types::Error;

type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;
type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;
type Aes256CbcEnc = cbc::Encryptor<aes::Aes256>;
type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;

// The mode owns its IV and the cipher owns its expanded key independently of AesKey.
const _: () = {
    const fn require_erasure<T: zeroize::ZeroizeOnDrop>() {}
    require_erasure::<Aes128CbcEnc>();
    require_erasure::<Aes128CbcDec>();
    require_erasure::<Aes256CbcEnc>();
    require_erasure::<Aes256CbcDec>();
};

type EncryptResult = Result<usize, Error>;

/// Supported AES key bytes are inline and erased when their owner retires.
pub struct AesKey {
    value: Zeroizing<[u8; 32]>,
    length: u8,
}
impl TryFrom<&[u8]> for AesKey {
    type Error = Error;
    fn try_from(value: &[u8]) -> Result<Self, Self::Error> {
        if !matches!(value.len(), 16 | 32) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "AES key length must be 16 or32 octets",
            ));
        }
        let mut key = Self {
            value: Zeroizing::new([0; 32]),
            length: value.len() as u8,
        };
        key.value[..value.len()].copy_from_slice(value);
        Ok(key)
    }
}
impl fmt::Debug for AesKey {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.debug_struct("AesKey").finish_non_exhaustive()
    }
}
impl AesKey {
    /// Get the raw value of this AES key.
    pub fn value(&self) -> &[u8] {
        &self.value[..usize::from(self.length)]
    }

    pub(crate) fn encrypt_aes128_cbc(
        &self,
        src: &[u8],
        iv: &[u8],
        dst: &mut [u8],
    ) -> EncryptResult {
        Aes128CbcEnc::new_from_slices(self.value(), iv)
            .map_err(|_| {
                Error::new(
                    StatusCode::BadSecurityChecksFailed,
                    "Invalid AES key or IV length",
                )
            })?
            .encrypt_padded_b2b_mut::<NoPadding>(src, dst)
            .map_err(|e| Error::new(StatusCode::BadUnexpectedError, e.to_string()))?;
        Ok(src.len())
    }

    pub(crate) fn encrypt_aes256_cbc(
        &self,
        src: &[u8],
        iv: &[u8],
        dst: &mut [u8],
    ) -> EncryptResult {
        Aes256CbcEnc::new_from_slices(self.value(), iv)
            .map_err(|_| {
                Error::new(
                    StatusCode::BadSecurityChecksFailed,
                    "Invalid AES key or IV length",
                )
            })?
            .encrypt_padded_b2b_mut::<NoPadding>(src, dst)
            .map_err(|e| Error::new(StatusCode::BadUnexpectedError, e.to_string()))?;
        Ok(src.len())
    }

    pub(crate) fn decrypt_aes128_cbc(
        &self,
        src: &[u8],
        iv: &[u8],
        dst: &mut [u8],
    ) -> EncryptResult {
        Aes128CbcDec::new_from_slices(self.value(), iv)
            .map_err(|_| {
                Error::new(
                    StatusCode::BadSecurityChecksFailed,
                    "Invalid AES key or IV length",
                )
            })?
            .decrypt_padded_b2b_mut::<NoPadding>(src, dst)
            .map_err(|e| Error::new(StatusCode::BadUnexpectedError, e.to_string()))?;
        Ok(src.len())
    }

    pub(crate) fn decrypt_aes256_cbc(
        &self,
        src: &[u8],
        iv: &[u8],
        dst: &mut [u8],
    ) -> EncryptResult {
        Aes256CbcDec::new_from_slices(self.value(), iv)
            .map_err(|_| {
                Error::new(
                    StatusCode::BadSecurityChecksFailed,
                    "Invalid AES key or IV length",
                )
            })?
            .decrypt_padded_b2b_mut::<NoPadding>(src, dst)
            .map_err(|e| Error::new(StatusCode::BadUnexpectedError, e.to_string()))?;
        Ok(src.len())
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    #[test]
    fn test_aeskey_cross_thread() {
        let v: [u8; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let k = AesKey::try_from(v.as_ref()).expect("Valid fixture AES key");
        let child = thread::spawn(move || {
            assert_eq!(k.value(), v);
        });
        child
            .join()
            .expect("Fixture key crossed the thread boundary");
    }
}
