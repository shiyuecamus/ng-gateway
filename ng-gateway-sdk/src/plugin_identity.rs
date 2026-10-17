//! Build provenance gate for trusted dynamic plugins.
//!
//! Passing this gate is necessary for the current Rust trait-object boundary,
//! but does not provide a stable Rust ABI or sandbox a hostile shared library.

pub mod resident;

use crate::sdk::{SDK_BOOT_CONTRACT, SDK_BUILD_ID, SDK_VERSION};
use libloading::{Library, Symbol};
use std::{ffi::CStr, os::raw::c_char};
use thiserror::Error;

/// The identity symbol namespace exported by a library.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PluginKind {
    /// A southward device driver.
    Southward,
    /// A northward application plugin.
    Northward,
}

impl PluginKind {
    fn symbols(self) -> [&'static [u8]; 3] {
        match self {
            Self::Southward => [
                b"ng_driver_boot_contract",
                b"ng_driver_sdk_version",
                b"ng_driver_build_id",
            ],
            Self::Northward => [
                b"ng_plugin_boot_contract",
                b"ng_plugin_sdk_version",
                b"ng_plugin_build_id",
            ],
        }
    }
}

/// Identity successfully matched to the host before plugin initialization.
#[derive(Clone, Debug)]
pub struct PluginBuildIdentity {
    /// Boot contract required before any native metadata is called.
    pub boot_contract: String,
    /// Exact SDK package version.
    pub sdk_version: String,
    /// Fingerprint of the source and compilation inputs.
    pub build_id: String,
}

/// A plugin cannot cross the host's Rust object boundary with this identity.
#[derive(Debug, Error)]
pub enum PluginIdentityError {
    /// A required C identity symbol is missing.
    #[error("Missing plugin identity symbol {symbol}: {detail}")]
    MissingSymbol { symbol: String, detail: String },
    /// A string export did not return a valid UTF-8 C string.
    #[error("Invalid plugin identity field {0}")]
    InvalidField(String),
    /// The boot contract differs.
    #[error("Boot contract mismatch: plugin={plugin} host={host}")]
    BootContract { plugin: String, host: String },
    /// The exact SDK version differs.
    #[error("SDK version mismatch: plugin={plugin} host={host}")]
    SdkVersion { plugin: String, host: String },
    /// The source, dependency or compilation provenance differs.
    #[error("Plugin build identity mismatch: plugin={plugin} host={host}; rebuild host and plugins together")]
    BuildIdentity { plugin: String, host: String },
}

impl PluginBuildIdentity {
    /// Reject every mismatch; package SemVer never substitutes for build identity.
    pub fn validate(&self) -> Result<(), PluginIdentityError> {
        if self.boot_contract != SDK_BOOT_CONTRACT {
            return Err(PluginIdentityError::BootContract {
                plugin: self.boot_contract.clone(),
                host: SDK_BOOT_CONTRACT.into(),
            });
        }
        if self.sdk_version != SDK_VERSION {
            return Err(PluginIdentityError::SdkVersion {
                plugin: self.sdk_version.clone(),
                host: SDK_VERSION.to_owned(),
            });
        }
        if self.build_id.len() != 64
            || !self
                .build_id
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(PluginIdentityError::InvalidField("build_id".into()));
        }
        if self.build_id != SDK_BUILD_ID {
            return Err(PluginIdentityError::BuildIdentity {
                plugin: self.build_id.clone(),
                host: SDK_BUILD_ID.to_owned(),
            });
        }
        Ok(())
    }
}

/// Read only the three C identity exports and reject incompatible libraries.
///
/// Call this before metadata, logging, runtimes or factories. Loading a shared
/// object already permits its native constructors to run; only trusted plugins
/// may be supplied to the loader.
pub fn validate_library(
    library: &Library,
    kind: PluginKind,
) -> Result<PluginBuildIdentity, PluginIdentityError> {
    let [contract_symbol, sdk_symbol, build_symbol] = kind.symbols();
    let boot_contract = read_export(library, contract_symbol)?;
    // Reject an old contract before asking it for any newer identity exports.
    if boot_contract != SDK_BOOT_CONTRACT {
        return Err(PluginIdentityError::BootContract {
            plugin: boot_contract,
            host: SDK_BOOT_CONTRACT.into(),
        });
    }
    let sdk_version = read_export(library, sdk_symbol)?;
    if sdk_version != SDK_VERSION {
        return Err(PluginIdentityError::SdkVersion {
            plugin: sdk_version,
            host: SDK_VERSION.to_owned(),
        });
    }
    let identity = PluginBuildIdentity {
        boot_contract,
        sdk_version,
        build_id: read_export(library, build_symbol)?,
    };
    identity.validate()?;
    Ok(identity)
}

fn missing_symbol(symbol: &[u8], error: libloading::Error) -> PluginIdentityError {
    PluginIdentityError::MissingSymbol {
        symbol: String::from_utf8_lossy(symbol).into_owned(),
        detail: error.to_string(),
    }
}

fn read_export(library: &Library, symbol: &[u8]) -> Result<String, PluginIdentityError> {
    let function: Symbol<unsafe extern "C" fn() -> *const c_char> =
        unsafe { library.get(symbol) }.map_err(|error| missing_symbol(symbol, error))?;
    let pointer = unsafe { function() };
    let field = || PluginIdentityError::InvalidField(String::from_utf8_lossy(symbol).into_owned());
    if pointer.is_null() {
        return Err(field());
    }
    unsafe { CStr::from_ptr(pointer) }
        .to_str()
        .map(str::to_owned)
        .map_err(|_| field())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command};

    fn host_identity() -> PluginBuildIdentity {
        PluginBuildIdentity {
            boot_contract: SDK_BOOT_CONTRACT.into(),
            sdk_version: SDK_VERSION.to_owned(),
            build_id: SDK_BUILD_ID.to_owned(),
        }
    }

    #[test]
    fn exact_identity_is_accepted() -> Result<(), PluginIdentityError> {
        host_identity().validate()
    }

    #[test]
    fn each_incompatible_boundary_is_rejected() {
        let mut identity = host_identity();
        identity.boot_contract = "pre-boot".into();
        assert!(matches!(
            identity.validate(),
            Err(PluginIdentityError::BootContract { .. })
        ));
        identity = host_identity();
        identity.sdk_version.push_str("-different");
        assert!(matches!(
            identity.validate(),
            Err(PluginIdentityError::SdkVersion { .. })
        ));
        identity = host_identity();
        identity.build_id = if SDK_BUILD_ID.starts_with('0') {
            "1"
        } else {
            "0"
        }
        .repeat(64);
        assert!(matches!(
            identity.validate(),
            Err(PluginIdentityError::BuildIdentity { .. })
        ));
        identity.build_id = "not-a-fingerprint".into();
        assert!(matches!(
            identity.validate(),
            Err(PluginIdentityError::InvalidField(_))
        ));
    }

    #[test]
    fn old_native_symbol_is_rejected_before_any_identity_export_is_called(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("old_driver.rs");
        fs::write(
            &source,
            "#[no_mangle] pub extern \"C\" fn ng_driver_api_version() -> u32 { std::process::abort() }\n#[no_mangle] pub extern \"C\" fn ng_driver_sdk_version() -> *const std::ffi::c_char { std::process::abort() }\n",
        )?;
        let image = directory.path().join(format!(
            "{}old_driver{}",
            std::env::consts::DLL_PREFIX,
            std::env::consts::DLL_SUFFIX
        ));
        let compiler = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".into());
        let compiled = Command::new(compiler)
            .args(["--crate-type=cdylib", "--edition=2021"])
            .arg(&source)
            .arg("-o")
            .arg(&image)
            .output()?;
        assert!(
            compiled.status.success(),
            "isolated old driver failed to compile: {}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        let library = unsafe { Library::new(&image) }?;
        assert!(matches!(
            validate_library(&library, PluginKind::Southward),
            Err(PluginIdentityError::MissingSymbol { symbol, .. })
                if symbol == "ng_driver_boot_contract"
        ));
        Ok(())
    }
}
