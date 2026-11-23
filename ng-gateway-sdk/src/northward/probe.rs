//! Metadata inspection of host-owned immutable native snapshots.

use crate::{
    bin_inspect::{BinaryArch, BinaryOsType},
    error::NorthwardError,
    plugin_identity::{
        resident::{NativeImageError, NativeImageRegistry, ResidentImage},
        validate_library, PluginKind,
    },
    ui_schema::PluginConfigSchemas,
};
use libloading::Symbol;
use serde::{Deserialize, Serialize};
use std::{
    ffi::CStr,
    os::raw::{c_char, c_uchar},
    path::Path,
    ptr, slice,
    sync::Arc,
};

/// Summary information about a northward library discovered via FFI symbols.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NorthwardProbeInfo {
    pub plugin_type: String,
    pub name: String,
    pub description: Option<String>,
    pub version: String,
    pub boot_contract: String,
    pub sdk_version: String,
    /// Exact source and compilation provenance matched to the host.
    pub build_id: String,
    pub metadata: PluginConfigSchemas,
    /// File size in bytes of the probed library.
    pub size: i64,
    /// SHA-256 checksum (hex, lowercase).
    pub checksum: String,
    /// Detected OS type from the binary header.
    pub os_type: BinaryOsType,
    /// Detected CPU architecture from the binary header.
    pub os_arch: BinaryArch,
}

#[inline]
fn read_cstr(ptr: *const c_char, label: &str, path: &Path) -> Result<String, NorthwardError> {
    if ptr.is_null() {
        return Err(NorthwardError::LoadError(format!(
            "Northward symbol '{}' returned NULL in {} (plugin panic or invalid ABI)",
            label,
            path.display()
        )));
    }
    Ok(unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned())
}

impl TryFrom<&ResidentImage> for NorthwardProbeInfo {
    type Error = NorthwardError;
    fn try_from(image: &ResidentImage) -> Result<Self, Self::Error> {
        let library = image.library();
        let path = image.source_path();
        image
            .verify_exports(&[
                b"ng_plugin_boot_contract",
                b"ng_plugin_sdk_version",
                b"ng_plugin_build_id",
            ])
            .map_err(|error| NorthwardError::LoadError(error.to_string()))?;
        let identity = validate_library(library, PluginKind::Northward).map_err(|error| {
            NorthwardError::ConfigurationError {
                message: error.to_string(),
            }
        })?;

        image
            .verify_exports(&[
                b"ng_plugin_type",
                b"ng_plugin_name",
                b"ng_plugin_description",
                b"ng_plugin_version",
                b"ng_plugin_metadata_json_ptr",
            ])
            .map_err(|error| NorthwardError::LoadError(error.to_string()))?;
        let plugin_type_fn: Symbol<unsafe extern "C" fn() -> *const c_char> =
            unsafe { library.get(b"ng_plugin_type") }.map_err(|e| {
                NorthwardError::LoadError(format!(
                    "Missing 'ng_plugin_type' in {}: {e}",
                    path.display()
                ))
            })?;

        let name_fn: Symbol<unsafe extern "C" fn() -> *const c_char> =
            unsafe { library.get(b"ng_plugin_name") }.map_err(|e| {
                NorthwardError::LoadError(format!(
                    "Missing 'ng_plugin_name' in {}: {e}",
                    path.display()
                ))
            })?;

        let description_fn: Symbol<unsafe extern "C" fn() -> *const c_char> =
            unsafe { library.get(b"ng_plugin_description") }.map_err(|e| {
                NorthwardError::LoadError(format!(
                    "Missing 'ng_plugin_description' in {}: {e}",
                    path.display()
                ))
            })?;

        let version_fn: Symbol<unsafe extern "C" fn() -> *const c_char> =
            unsafe { library.get(b"ng_plugin_version") }.map_err(|e| {
                NorthwardError::LoadError(format!(
                    "Missing 'ng_plugin_version' in {}: {e}",
                    path.display()
                ))
            })?;

        let metadata_ptr_fn: Symbol<unsafe extern "C" fn(*mut *const c_uchar, *mut usize)> =
            unsafe { library.get(b"ng_plugin_metadata_json_ptr") }.map_err(|e| {
                NorthwardError::LoadError(format!(
                    "Missing 'ng_plugin_metadata_json_ptr' in {}: {e}",
                    path.display()
                ))
            })?;

        let plugin_type = read_cstr(unsafe { plugin_type_fn() }, "ng_plugin_type", path)?;
        let name = read_cstr(unsafe { name_fn() }, "ng_plugin_name", path)?;
        let description_ptr = unsafe { description_fn() };
        let description = if description_ptr.is_null() {
            None
        } else {
            Some(
                unsafe { CStr::from_ptr(description_ptr) }
                    .to_string_lossy()
                    .into_owned(),
            )
        };
        let version = read_cstr(unsafe { version_fn() }, "ng_plugin_version", path)?;

        let mut ptr: *const c_uchar = ptr::null();
        let mut len: usize = 0;
        unsafe { metadata_ptr_fn(&mut ptr, &mut len) };
        if ptr.is_null() || len == 0 || len as u64 > image.metadata_byte_limit() {
            return Err(NorthwardError::LoadError(format!(
            "Failed to obtain northward metadata json from {} (ptr={:?} len={}); plugin panic or metadata serialization failed",
            path.display(),
            ptr,
            len
        )));
        }
        let json_slice = unsafe { slice::from_raw_parts(ptr, len) };
        let metadata: PluginConfigSchemas = serde_json::from_slice(json_slice).map_err(|e| {
            NorthwardError::LoadError(format!(
                "Failed to parse northward metadata json in {}: {e}",
                path.display()
            ))
        })?;

        Ok(NorthwardProbeInfo {
            plugin_type,
            name,
            description,
            version,
            boot_contract: identity.boot_contract,
            sdk_version: identity.sdk_version,
            build_id: identity.build_id,
            metadata,
            size: image.size() as i64,
            checksum: image.checksum().to_owned(),
            os_type: image.os_type(),
            os_arch: image.os_arch(),
        })
    }
}

/// Read metadata from an explicitly budgeted, process-resident native image.
pub async fn probe_north_library(
    registry: Arc<NativeImageRegistry>,
    path: &Path,
) -> Result<NorthwardProbeInfo, NorthwardError> {
    registry
        .with_image(path, None, |image| {
            Ok(NorthwardProbeInfo::try_from(image.as_ref()))
        })
        .await
        .map_err(|error| match error {
            NativeImageError::PlatformMismatch(message) => {
                NorthwardError::ConfigurationError { message }
            }
            error => NorthwardError::LoadError(error.to_string()),
        })?
}
