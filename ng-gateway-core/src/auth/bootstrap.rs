//! Protected installation identity and one-time bootstrap credentials.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use bcrypt::HashParts;
use ng_gateway_domain::{
    authentication, domain::auth_session::CredentialSnapshot, error::auth::AuthError,
};
use rand::{rngs::SysRng, TryRng};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions, Permissions, TryLockError},
    io::{Error as IoError, ErrorKind as StdErrorKind, Read, Write},
    path::{Path, PathBuf},
    str::FromStr,
};
use uuid::Uuid;

/// The ownership lock is transferred into the live authentication owner.
pub(super) struct SigningMaterial {
    pub key: Vec<u8>,
    pub bootstrap_update: Option<(i32, String, String)>,
    pub bootstrap_file: PathBuf,
    pub dummy_hash: String,
    pub ownership: File,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BootstrapCredential {
    installation_id: Uuid,
    username: String,
    password: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InstallationMarker {
    installation_id: Uuid,
}

pub(super) fn prepare(
    directory: &Path,
    external_key: Option<&Path>,
    installation_id: Uuid,
    credential: Option<CredentialSnapshot>,
) -> Result<SigningMaterial, AuthError> {
    create_private_directory(directory)?;
    let lock_path = directory.join("identity.lock");
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    private_mode(&mut options)?;
    let lock = options.open(&lock_path).map_err(io_error)?;
    lock.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => {
            AuthError::Unavailable("another gateway owns this database installation".into())
        }
        TryLockError::Error(error) => io_error(error),
    })?;
    bind_installation(directory, external_key, installation_id)?;
    let key = if let Some(path) = external_key {
        read_private(path, 32)?
    } else {
        let path = directory.join("signing.key");
        if !path.exists() {
            write_private_atomic(&path, &random_bytes()?)?;
        }
        read_private(&path, 32)?
    };
    if key.len() != 32 {
        return Err(AuthError::Configuration(
            "JWT signing key must contain exactly 32 raw random bytes".into(),
        ));
    }
    let bootstrap_file = directory.join("bootstrap-admin.json");
    let bootstrap_update = if let Some(credential) = credential {
        let mut needs_bootstrap =
            credential.password_hash == authentication::UNINITIALIZED_PASSWORD;
        if !needs_bootstrap {
            let parsed = HashParts::from_str(&credential.password_hash)
                .map_err(|_| AuthError::Configuration("administrator hash is invalid".into()))?;
            if parsed.get_cost() > 15 {
                return Err(AuthError::Configuration(
                    "administrator password cost exceeds the authentication work budget".into(),
                ));
            }
            for demonstration in ["system_admin", "admin", "password"] {
                if bcrypt::verify(demonstration, &credential.password_hash)
                    .map_err(|_| AuthError::Configuration("administrator hash is invalid".into()))?
                {
                    needs_bootstrap = true;
                    break;
                }
            }
        }
        if needs_bootstrap {
            let password = if bootstrap_file.exists() {
                let saved: BootstrapCredential =
                    serde_json::from_slice(&read_private(&bootstrap_file, 4096)?).map_err(
                        |_| AuthError::Configuration("bootstrap credential file is invalid".into()),
                    )?;
                if saved.installation_id != installation_id
                    || saved.username != credential.username
                    || saved.password.len() < 32
                    || saved.password.len() > 72
                {
                    return Err(AuthError::Configuration(
                        "bootstrap credential identity does not match this installation".into(),
                    ));
                }
                saved.password
            } else {
                let password = URL_SAFE_NO_PAD.encode(random_bytes()?);
                let body = serde_json::to_vec(&BootstrapCredential {
                    installation_id,
                    username: credential.username.clone(),
                    password: password.clone(),
                })
                .map_err(|_| {
                    AuthError::Unavailable("bootstrap credential encoding failed".into())
                })?;
                write_private_atomic(&bootstrap_file, &body)?;
                password
            };
            let hash = bcrypt::hash(password, 12)
                .map_err(|_| AuthError::Unavailable("bootstrap password hashing failed".into()))?;
            Some((credential.user_id, credential.password_hash, hash))
        } else {
            None
        }
    } else {
        None
    };
    let dummy_hash = bcrypt::hash(URL_SAFE_NO_PAD.encode(random_bytes()?), 12).map_err(|_| {
        AuthError::Unavailable("authentication verifier initialization failed".into())
    })?;
    Ok(SigningMaterial {
        key,
        bootstrap_update,
        bootstrap_file,
        dummy_hash,
        ownership: lock,
    })
}

fn bind_installation(
    directory: &Path,
    external_key: Option<&Path>,
    installation_id: Uuid,
) -> Result<(), AuthError> {
    let marker_path = directory.join("installation.json");
    if marker_path.exists() {
        let marker: InstallationMarker = serde_json::from_slice(&read_private(&marker_path, 4096)?)
            .map_err(|_| AuthError::Configuration("installation marker is invalid".into()))?;
        if marker.installation_id != installation_id {
            return Err(AuthError::Configuration(
                "identity directory belongs to a different boot database".into(),
            ));
        }
        return Ok(());
    }

    let staging = marker_path.with_extension("initializing");
    let external_key = external_key.and_then(|path| fs::canonicalize(path).ok());
    for entry in fs::read_dir(directory).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        let path = entry.path();
        if entry.file_name() == OsStr::new("identity.lock")
            || path == staging
            || external_key.as_ref().is_some_and(|key| {
                fs::canonicalize(&path).is_ok_and(|candidate| candidate.as_path() == key.as_path())
            })
        {
            continue;
        }
        return Err(AuthError::Configuration(
            "identity directory contains material from another installation".into(),
        ));
    }
    let bytes = serde_json::to_vec(&InstallationMarker { installation_id })
        .map_err(|_| AuthError::Unavailable("installation marker encoding failed".into()))?;
    write_private_atomic(&marker_path, &bytes)
}

fn random_bytes() -> Result<[u8; 32], AuthError> {
    let mut bytes = [0; 32];
    SysRng
        .try_fill_bytes(&mut bytes)
        .map_err(|_| AuthError::Unavailable("operating-system entropy is unavailable".into()))?;
    Ok(bytes)
}

fn create_private_directory(path: &Path) -> Result<(), AuthError> {
    fs::create_dir_all(path).map_err(io_error)?;
    #[cfg(unix)]
    fs::set_permissions(path, Permissions::from_mode(0o700)).map_err(io_error)?;
    #[cfg(not(unix))]
    return Err(AuthError::Configuration(
        "managed credential permissions are unsupported on this platform".into(),
    ));
    Ok(())
}

fn private_mode(options: &mut OpenOptions) -> Result<(), AuthError> {
    #[cfg(unix)]
    {
        options.mode(0o600);
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = options;
        Err(AuthError::Configuration(
            "managed credential permissions are unsupported on this platform".into(),
        ))
    }
}

fn read_private(path: &Path, max_bytes: usize) -> Result<Vec<u8>, AuthError> {
    let file = File::open(path).map_err(io_error)?;
    let metadata = file.metadata().map_err(io_error)?;
    #[cfg(unix)]
    if metadata.permissions().mode() & 0o077 != 0 {
        return Err(AuthError::Configuration(
            "authentication material is readable by other users".into(),
        ));
    }
    if !metadata.is_file() || metadata.len() > max_bytes as u64 {
        return Err(AuthError::Configuration(
            "authentication material is not a bounded regular file".into(),
        ));
    }
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() > max_bytes {
        return Err(AuthError::Configuration(
            "authentication material exceeds its size limit".into(),
        ));
    }
    Ok(bytes)
}

fn write_private_atomic(path: &Path, bytes: &[u8]) -> Result<(), AuthError> {
    // The installation lock proves no live initializer owns this fixed staging file.
    let staging = path.with_extension("initializing");
    match fs::remove_file(&staging) {
        Ok(()) => {}
        Err(error) if error.kind() == StdErrorKind::NotFound => {}
        Err(error) => return Err(io_error(error)),
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    private_mode(&mut options)?;
    let mut file = options.open(&staging).map_err(io_error)?;
    file.write_all(bytes).map_err(io_error)?;
    file.sync_all().map_err(io_error)?;
    drop(file);
    fs::rename(&staging, path).map_err(io_error)?;
    let parent = path
        .parent()
        .ok_or_else(|| AuthError::Configuration("identity file has no parent".into()))?;
    File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(io_error)?;
    Ok(())
}

fn io_error(error: IoError) -> AuthError {
    AuthError::Configuration(format!("identity storage: {error}"))
}

#[cfg(test)]
mod tests {
    use super::prepare;
    use ng_gateway_domain::error::auth::AuthError;
    use std::{error::Error as StdError, fs};
    use uuid::Uuid;

    #[test]
    fn identity_directory_is_bound_to_one_boot_installation() -> Result<(), Box<dyn StdError>> {
        let directory = tempfile::tempdir()?;
        let installation_id = Uuid::new_v4();
        drop(prepare(directory.path(), None, installation_id, None)?);
        drop(prepare(directory.path(), None, installation_id, None)?);
        let result = prepare(directory.path(), None, Uuid::new_v4(), None);
        assert!(matches!(result, Err(AuthError::Configuration(_))));
        Ok(())
    }

    #[test]
    fn identity_material_without_a_boot_marker_is_rejected() -> Result<(), Box<dyn StdError>> {
        let directory = tempfile::tempdir()?;
        fs::write(directory.path().join("signing.key"), [7u8; 32])?;
        let result = prepare(directory.path(), None, Uuid::new_v4(), None);
        assert!(matches!(result, Err(AuthError::Configuration(_))));
        Ok(())
    }
}
