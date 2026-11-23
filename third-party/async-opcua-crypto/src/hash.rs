// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Hashing functions used for producing and verifying digital signatures

use std::result::Result;

use hmac::{digest, Hmac, Mac};
use sha1::Sha1;
use sha2::Sha256;

use opcua_types::{status_code::StatusCode, Error};

use super::{SHA1_SIZE, SHA256_SIZE};

type HmacSha256 = Hmac<Sha256>;
type HmacSha1 = Hmac<Sha1>;
type Sha1Output = digest::CtOutput<HmacSha1>;
type Sha256Output = digest::CtOutput<HmacSha256>;

/// Pseudo random `P_SHA` implementation for creating pseudo random range of bytes from an input
///
/// [IETF RFC 4346](https://www.ietf.org/rfc/rfc4346.txt)
///
/// [IETF RFC 5246](https://tools.ietf.org/html/rfc5246)
///
/// P_SHA1(secret, seed) = HMAC_SHA1(secret, A(1) + seed) +
///                        HMAC_SHA1(secret, A(2) + seed) +
///                        HMAC_SHA1(secret, A(3) + seed) + ...
///
/// Where A(n) is defined as:
///   A(0) = seed
///   A(n) = HMAC_SHA1(secret, A(n-1))
/// + indicates that the results are appended to previous results.
pub(crate) fn p_sha1(secret: &[u8], seed: &[u8], output: &mut [u8]) -> Result<(), Error> {
    if output.is_empty() {
        return Ok(());
    }
    let mut previous = sign_sha1(secret, seed)?.into_bytes();
    let length = output.len();
    let mut written = 0;
    for chunk in output.chunks_mut(SHA1_SIZE) {
        let mut block = HmacSha1::new_from_slice(secret)
            .map_err(|_| Error::new(StatusCode::BadSecurityChecksFailed, "Invalid HMAC key"))?;
        block.update(&previous);
        block.update(seed);
        let bytes = block.finalize().into_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
        written += chunk.len();
        if written < length {
            previous = sign_sha1(secret, &previous)?.into_bytes();
        }
    }
    Ok(())
}

/// Fill caller-owned output with P_SHA256 without concatenation or temporary heap buffers.
pub(crate) fn p_sha256(secret: &[u8], seed: &[u8], output: &mut [u8]) -> Result<(), Error> {
    if output.is_empty() {
        return Ok(());
    }
    let mut previous = sign_sha256(secret, seed)?.into_bytes();
    let length = output.len();
    let mut written = 0;
    for chunk in output.chunks_mut(SHA256_SIZE) {
        let mut block = HmacSha256::new_from_slice(secret)
            .map_err(|_| Error::new(StatusCode::BadSecurityChecksFailed, "Invalid HMAC key"))?;
        block.update(&previous);
        block.update(seed);
        let bytes = block.finalize().into_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
        written += chunk.len();
        if written < length {
            previous = sign_sha256(secret, &previous)?.into_bytes();
        }
    }
    Ok(())
}

fn sign_sha1(key: &[u8], data: &[u8]) -> Result<Sha1Output, Error> {
    let mut mac = HmacSha1::new_from_slice(key)
        .map_err(|_| Error::new(StatusCode::BadSecurityChecksFailed, "Invalid HMAC key"))?;
    mac.update(data);
    Ok(mac.finalize())
}

fn sign_sha256(key: &[u8], data: &[u8]) -> Result<Sha256Output, Error> {
    let mut mac = HmacSha256::new_from_slice(key)
        .map_err(|_| Error::new(StatusCode::BadSecurityChecksFailed, "Invalid HMAC key"))?;
    mac.update(data);
    Ok(mac.finalize())
}

/// Write the SHA1 HMAC signature of `data` using `key` into `signature`.
pub(crate) fn hmac_sha1(key: &[u8], data: &[u8], signature: &mut [u8]) -> Result<(), Error> {
    if signature.len() == SHA1_SIZE {
        let result = sign_sha1(key, data)?;
        signature.copy_from_slice(&result.into_bytes());
        Ok(())
    } else {
        Err(Error::new(
            StatusCode::BadInvalidArgument,
            format!(
                "Signature buffer length must be exactly {} bytes to receive hmac_sha1 signature",
                SHA1_SIZE
            ),
        ))
    }
}

/// Verify that the HMAC for the data block matches the supplied signature
pub(crate) fn verify_hmac_sha1(key: &[u8], data: &[u8], signature: &[u8]) -> bool {
    if signature.len() != SHA1_SIZE {
        false
    } else {
        let Ok(mut mac) = HmacSha1::new_from_slice(key) else {
            return false;
        };
        mac.update(data);
        mac.verify_slice(signature).is_ok()
    }
}

/// Write the SHA256 HMAC signature of `data` using `key` into `signature`.
pub(crate) fn hmac_sha256(key: &[u8], data: &[u8], signature: &mut [u8]) -> Result<(), Error> {
    if signature.len() == SHA256_SIZE {
        let result = sign_sha256(key, data)?;
        signature.copy_from_slice(&result.into_bytes());
        Ok(())
    } else {
        Err(Error::new(
            StatusCode::BadInvalidArgument,
            format!(
                "Signature buffer length must be exactly {} bytes to receive hmac_sha256 signature",
                SHA256_SIZE
            ),
        ))
    }
}

/// Verify that the HMAC for the data block matches the supplied signature
pub(crate) fn verify_hmac_sha256(key: &[u8], data: &[u8], signature: &[u8]) -> bool {
    if signature.len() != SHA256_SIZE {
        false
    } else {
        let Ok(mut mac) = HmacSha256::new_from_slice(key) else {
            return false;
        };
        mac.update(data);
        mac.verify_slice(signature).is_ok()
    }
}

#[cfg(test)]
mod p_sha_vectors;
