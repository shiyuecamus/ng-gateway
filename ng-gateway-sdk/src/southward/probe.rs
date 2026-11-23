//! Metadata inspection of host-owned immutable native snapshots.

use crate::{
    bin_inspect::{BinaryArch, BinaryOsType},
    error::{DriverError, DriverResult},
    plugin_identity::{
        resident::{NativeImageError, NativeImageRegistry, ResidentImage},
        validate_library, PluginKind,
    },
    ui_schema::DriverSchemas,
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

/// Summary information about a driver library discovered via FFI symbols.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriverProbeInfo {
    pub driver_type: String,
    pub name: String,
    pub description: Option<String>,
    pub version: String,
    pub boot_contract: String,
    pub sdk_version: String,
    /// Exact source and compilation provenance matched to the host.
    pub build_id: String,
    pub metadata: DriverSchemas,
    /// File size in bytes of the probed driver library.
    pub size: i64,
    /// SHA-256 checksum (hex, lowercase).
    pub checksum: String,
    /// Detected OS type from the binary header.
    pub os_type: BinaryOsType,
    /// Detected CPU architecture from the binary header.
    pub os_arch: BinaryArch,
}

#[inline]
fn read_cstr(ptr: *const c_char, label: &str, path: &Path) -> DriverResult<String> {
    if ptr.is_null() {
        return Err(DriverError::LoadError(format!(
            "Driver symbol '{}' returned NULL in {} (plugin panic or invalid ABI)",
            label,
            path.display()
        )));
    }
    Ok(unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned())
}

impl TryFrom<&ResidentImage> for DriverProbeInfo {
    type Error = DriverError;
    fn try_from(image: &ResidentImage) -> DriverResult<Self> {
        let library = image.library();
        let path = image.source_path();
        // Gate: boot contract, SDK version, driver type, version, metadata JSON.
        image
            .verify_exports(&[
                b"ng_driver_boot_contract",
                b"ng_driver_sdk_version",
                b"ng_driver_build_id",
            ])
            .map_err(|error| DriverError::LoadError(error.to_string()))?;
        let identity = validate_library(library, PluginKind::Southward)
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;

        image
            .verify_exports(&[
                b"ng_driver_type",
                b"ng_driver_name",
                b"ng_driver_description",
                b"ng_driver_version",
                b"ng_driver_metadata_json_ptr",
            ])
            .map_err(|error| DriverError::LoadError(error.to_string()))?;
        let driver_type_fn: Symbol<unsafe extern "C" fn() -> *const c_char> =
            unsafe { library.get(b"ng_driver_type") }.map_err(|e| {
                DriverError::LoadError(format!(
                    "Missing 'ng_driver_type' in {}: {e}",
                    path.display()
                ))
            })?;

        let name_fn: Symbol<unsafe extern "C" fn() -> *const c_char> =
            unsafe { library.get(b"ng_driver_name") }.map_err(|e| {
                DriverError::LoadError(format!(
                    "Missing 'ng_driver_name' in {}: {e}",
                    path.display()
                ))
            })?;

        let description_fn: Symbol<unsafe extern "C" fn() -> *const c_char> =
            unsafe { library.get(b"ng_driver_description") }.map_err(|e| {
                DriverError::LoadError(format!(
                    "Missing 'ng_driver_description' in {}: {e}",
                    path.display()
                ))
            })?;

        let version_fn: Symbol<unsafe extern "C" fn() -> *const c_char> =
            unsafe { library.get(b"ng_driver_version") }.map_err(|e| {
                DriverError::LoadError(format!(
                    "Missing 'ng_driver_version' in {}: {e}",
                    path.display()
                ))
            })?;

        let metadata_ptr_fn: Symbol<unsafe extern "C" fn(*mut *const c_uchar, *mut usize)> =
            unsafe { library.get(b"ng_driver_metadata_json_ptr") }.map_err(|e| {
                DriverError::LoadError(format!(
                    "Missing 'ng_driver_metadata_json_ptr' in {}: {e}",
                    path.display()
                ))
            })?;

        // Validate API version.
        let driver_type = read_cstr(unsafe { driver_type_fn() }, "ng_driver_type", path)?;
        let name = read_cstr(unsafe { name_fn() }, "ng_driver_name", path)?;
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
        let version = read_cstr(unsafe { version_fn() }, "ng_driver_version", path)?;

        let mut ptr: *const c_uchar = ptr::null();
        let mut len: usize = 0;
        unsafe { metadata_ptr_fn(&mut ptr, &mut len) };
        if ptr.is_null() || len == 0 || len as u64 > image.metadata_byte_limit() {
            return Err(DriverError::LoadError(format!(
            "Failed to obtain metadata json from {} (ptr={:?} len={}); plugin panic or metadata serialization failed",
            path.display(),
            ptr,
            len
        )));
        }
        let json_slice = unsafe { slice::from_raw_parts(ptr, len) };
        let driver_metadata: DriverSchemas = serde_json::from_slice(json_slice).map_err(|e| {
            DriverError::LoadError(format!(
                "Failed to parse driver metadata json in {}: {e}",
                path.display()
            ))
        })?;

        Ok(DriverProbeInfo {
            driver_type,
            name,
            description,
            version,
            boot_contract: identity.boot_contract,
            sdk_version: identity.sdk_version,
            build_id: identity.build_id,
            metadata: driver_metadata,
            size: image.size() as i64,
            checksum: image.checksum().to_owned(),
            os_type: image.os_type(),
            os_arch: image.os_arch(),
        })
    }
}

/// Read metadata from an explicitly budgeted, process-resident native image.
pub async fn probe_driver_library(
    registry: Arc<NativeImageRegistry>,
    path: &Path,
) -> DriverResult<DriverProbeInfo> {
    registry
        .with_image(path, None, |image| {
            Ok(DriverProbeInfo::try_from(image.as_ref()))
        })
        .await
        .map_err(|error| match error {
            NativeImageError::PlatformMismatch(message) => DriverError::ConfigurationError(message),
            error => DriverError::LoadError(error.to_string()),
        })?
}
