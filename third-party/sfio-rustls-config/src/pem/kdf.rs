//! Resource admission for the synchronous PBES2 import path.

use pkcs5::{
    pbes2::{Kdf, Parameters, Pbkdf2Params, Pbkdf2Prf, ScryptParams},
    EncryptionScheme,
};
use std::{
    io,
    sync::{Mutex, MutexGuard, TryLockError},
};

use super::{Error, KEY_FILE_BYTES};

/// This standalone constructor owns no async work queue. Each linked instance
/// runs at most one encrypted derivation and declines overlapping calls.
static IMPORT: Mutex<()> = Mutex::new(());

const MAX_PBKDF2_PRF_CALLS: u64 = 1_000_000;
// Preserve the selected scrypt library's recommended N=2^17, r=8, p=1.
const MAX_SCRYPT_WORKSPACE_BYTES: u64 = 128 * 1024 * 1024 + 2048;
const MAX_SCRYPT_SALSA_CALLS: u64 = 4 * (1 << 17) * 8;
const MAX_SCRYPT_INITIAL_SALT_BYTES: u64 = 128 * 1024 * 1024;

/// Validate the decoded parameters before entering the KDF or its scratch allocation.
pub(super) fn admit(
    scheme: &EncryptionScheme<'_>,
    password_bytes: usize,
) -> Result<MutexGuard<'static, ()>, crate::Error> {
    if password_bytes > KEY_FILE_BYTES {
        return Err(Error::KdfLimit.into());
    }
    let EncryptionScheme::Pbes2(parameters) = scheme else {
        return Err(Error::InvalidKdf.into());
    };
    validate(parameters)?;
    Ok(enter(&IMPORT)?)
}

/// Hold admission until the caller's synchronous crypto and output validation return.
fn enter(slot: &Mutex<()>) -> io::Result<MutexGuard<'_, ()>> {
    slot.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => io::Error::new(
            io::ErrorKind::WouldBlock,
            "another encrypted PKCS#8 import is active",
        ),
        TryLockError::Poisoned(_) => io::Error::other("encrypted PKCS#8 import is unavailable"),
    })
}

/// Check the requested output geometry and use the locked algorithm's actual work model.
fn validate(parameters: &Parameters<'_>) -> Result<(), Error> {
    let key_size = parameters.encryption.key_size();
    if parameters
        .kdf
        .key_length()
        .is_some_and(|length| usize::from(length) != key_size)
    {
        return Err(Error::InvalidKdf);
    }
    match &parameters.kdf {
        Kdf::Pbkdf2(params) => validate_pbkdf2(params, key_size),
        Kdf::Scrypt(params) => validate_scrypt(params),
        _ => Err(Error::InvalidKdf),
    }
}

/// PBKDF2 performs the iteration count separately for each output block.
fn validate_pbkdf2(params: &Pbkdf2Params<'_>, key_size: usize) -> Result<(), Error> {
    if params.iteration_count == 0 {
        return Err(Error::InvalidKdf);
    }
    let output_bytes = match params.prf {
        Pbkdf2Prf::HmacWithSha1 => 20,
        Pbkdf2Prf::HmacWithSha224 => 28,
        Pbkdf2Prf::HmacWithSha256 => 32,
        Pbkdf2Prf::HmacWithSha384 => 48,
        Pbkdf2Prf::HmacWithSha512 => 64,
        _ => return Err(Error::InvalidKdf),
    };
    let blocks = u64::try_from(key_size.div_ceil(output_bytes)).map_err(|_| Error::KdfLimit)?;
    let calls = u64::from(params.iteration_count)
        .checked_mul(blocks)
        .ok_or(Error::KdfLimit)?;
    if calls > MAX_PBKDF2_PRF_CALLS {
        return Err(Error::KdfLimit);
    }
    Ok(())
}

/// Bound the scrypt 0.11.0 workspace, ROMix calls and initial salted input.
fn validate_scrypt(params: &ScryptParams<'_>) -> Result<(), Error> {
    let n = params.cost_parameter;
    let p = u64::from(params.parallelization);
    let block = 128 * u64::from(params.block_size);
    if n < 2 || !n.is_power_of_two() || p == 0 || block == 0 {
        return Err(Error::InvalidKdf);
    }
    // B has p blocks, V has N blocks, and T has one block. ROMix runs 2*N
    // BlockMix calls per lane, each invoking Salsa20/8 on 2*r chunks.
    let workspace = n
        .checked_add(p)
        .and_then(|sum| sum.checked_add(1))
        .and_then(|blocks| block.checked_mul(blocks))
        .ok_or(Error::KdfLimit)?;
    let initial_prf_calls = block * p / 32;
    let salsa_calls = n.checked_mul(initial_prf_calls).ok_or(Error::KdfLimit)?;
    // The first PBKDF2 invocation hashes the salt plus a counter for each
    // 32-byte output block. The final invocation hashes B, already bounded above.
    let salt_input = u64::try_from(params.salt.len())
        .ok()
        .and_then(|bytes| bytes.checked_add(4))
        .and_then(|bytes| bytes.checked_mul(initial_prf_calls))
        .ok_or(Error::KdfLimit)?;
    if workspace > MAX_SCRYPT_WORKSPACE_BYTES
        || salsa_calls > MAX_SCRYPT_SALSA_CALLS
        || salt_input > MAX_SCRYPT_INITIAL_SALT_BYTES
    {
        return Err(Error::KdfLimit);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pkcs5::pbes2::EncryptionScheme::Aes256Cbc;
    use std::thread;

    #[test]
    fn decoded_pbkdf2_parameters_charge_each_prf_output_block() {
        for (prf, iterations) in [
            (Pbkdf2Prf::HmacWithSha256, 1_000_000),
            (Pbkdf2Prf::HmacWithSha224, 500_000),
        ] {
            let parameters = |iteration_count| Parameters {
                encryption: Aes256Cbc { iv: &[0; 16] },
                kdf: Kdf::Pbkdf2(Pbkdf2Params {
                    salt: b"fixture-salt",
                    iteration_count,
                    key_length: Some(32),
                    prf,
                }),
            };
            assert!(validate(&parameters(iterations)).is_ok());
            assert!(matches!(
                validate(&parameters(iterations + 1)),
                Err(Error::KdfLimit)
            ));
            assert!(matches!(validate(&parameters(0)), Err(Error::InvalidKdf)));
        }
    }

    #[test]
    fn decoded_scrypt_parameters_charge_workspace_cpu_and_salt_intake() {
        let params = |n, r, p, salt| ScryptParams {
            cost_parameter: n,
            block_size: r,
            parallelization: p,
            key_length: None,
            salt,
        };
        let salt = b"fixture-salt";
        for (n, r, p) in [(1 << 14, 8, 1), (1 << 17, 8, 1), (1 << 15, 8, 4)] {
            assert!(validate_scrypt(&params(n, r, p, salt)).is_ok());
        }
        for (n, r, p) in [(0, 8, 1), (7, 8, 1), (16, 0, 1), (16, 8, 0)] {
            assert!(matches!(
                validate_scrypt(&params(n, r, p, salt)),
                Err(Error::InvalidKdf)
            ));
        }
        for (n, r, p) in [(1 << 16, 16, 1), (1 << 15, 8, 5), (1 << 63, 8, 1)] {
            assert!(matches!(
                validate_scrypt(&params(n, r, p, salt)),
                Err(Error::KdfLimit)
            ));
        }
        let long_salt = vec![0u8; 65_000];
        assert!(matches!(
            validate_scrypt(&params(16, 64, 12, &long_salt)),
            Err(Error::KdfLimit)
        ));
    }

    #[test]
    fn encrypted_import_slot_refuses_overlap_and_recovers_after_return() -> io::Result<()> {
        let slot = Mutex::new(());
        let first = enter(&slot)?;
        let busy = thread::scope(|scope| {
            scope
                .spawn(|| matches!(enter(&slot), Err(error) if error.kind() == io::ErrorKind::WouldBlock))
                .join()
                .map_err(|_| io::Error::other("fixture worker panicked"))
        })?;
        assert!(busy);
        drop(first);
        drop(enter(&slot)?);
        Ok(())
    }
}
