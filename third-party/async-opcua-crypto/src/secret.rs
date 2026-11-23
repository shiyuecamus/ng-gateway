//! Shared authentication material retains its original admission and erases its final backing.

use std::fmt;

use base64::{engine::general_purpose::STANDARD, Engine};
use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::{
    admission::{shared::SharedDecoded, DecodeScope},
    EncodingResult, Error, StatusCode,
};
use zeroize::Zeroizing;

/// Immutable secret bytes; observers share backing and Debug never exposes material.
#[derive(Clone)]
pub struct SecretBytes {
    bytes: SharedDecoded<Zeroizing<Vec<u8>>>,
}

impl SecretBytes {
    /// Admit the actual shared owner and buffer before copying borrowed material.
    pub fn copy_from(input: &[u8], scope: DecodeScope) -> EncodingResult<Self> {
        let bytes = SharedDecoded::build(scope, |scope| {
            let mut bytes = Zeroizing::new(scope.vector::<u8>(input.len())?);
            bytes.extend_from_slice(input);
            Ok(bytes)
        })?;
        Ok(Self { bytes })
    }

    /// Decode canonical standard Base64 into an admitted destination without an unowned Vec.
    pub fn from_base64(input: &str, scope: DecodeScope) -> EncodingResult<Self> {
        let capacity = input.len().div_ceil(4).checked_mul(3).ok_or_else(|| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "Secret encoding length overflows",
            )
        })?;
        let bytes = SharedDecoded::build(scope, |scope| {
            let mut bytes = Zeroizing::new(scope.vector::<u8>(capacity)?);
            bytes.resize(capacity, 0);
            let written = STANDARD
                .decode_slice(input, &mut bytes)
                .map_err(|_| Error::new(StatusCode::BadDecodingError, "Invalid encoded secret"))?;
            bytes.truncate(written);
            Ok(bytes)
        })?;
        Ok(Self { bytes })
    }

    /// Borrow plaintext only while retaining its original immutable owner.
    pub fn as_slice(&self) -> &[u8] {
        self.bytes.as_slice()
    }

    /// Original aggregate domain; a refreshed token cannot invent a replacement pool.
    pub fn allocation_budget(&self) -> &ByteBudget {
        self.bytes.allocation_budget()
    }
}

impl fmt::Debug for SecretBytes {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str("SecretBytes([REDACTED])")
    }
}

impl AsRef<[u8]> for SecretBytes {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issued_secret_is_admitted_before_decode_and_shared_until_last_observer() -> EncodingResult<()>
    {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let secret = SecretBytes::from_base64("c2VjcmV0", DecodeScope::new(&budget))?;
        let observer = secret.clone();
        let retained = budget.used_bytes();
        assert!(retained >= secret.as_slice().len());
        assert_eq!(secret.as_slice(), b"secret");
        assert_eq!(secret.as_slice().as_ptr(), observer.as_slice().as_ptr());
        assert_eq!(format!("{secret:?}"), "SecretBytes([REDACTED])");
        assert_eq!(budget.used_bytes(), retained);
        drop(secret);
        assert_eq!(budget.used_bytes(), retained);
        drop(observer);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        for encoded in ["c2VjcmV0=", "YQ=", "YQ==garbage", "YR=="] {
            assert!(SecretBytes::from_base64(encoded, DecodeScope::new(&budget)).is_err());
            assert_eq!(
                budget.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
        }
        let denied = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(0).expect("test quota total"))
                .expect("test budget admission")
        };
        assert_eq!(
            SecretBytes::copy_from(b"secret", DecodeScope::new(&denied))
                .err()
                .map(|e| e.status()),
            Some(StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(
            denied.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
