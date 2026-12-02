//! Reviewed point mappings and actual compiler output used by engineering publication.

pub mod goose;
pub mod mms;

use crate::management::channel::Sha256Digest;
use serde::Serialize;
use serde_json::Value;

/// Existing protocol domain corresponding to one proposed device ordinal.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct MappedDeviceView<'a> {
    /// Declared instance where established by the original source.
    pub declared_instance: Option<&'a str>,
    /// Complete effective protocol domain.
    pub domain: &'a str,
}

/// Compiled point proposal with its original driver-owned payload.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct MappedPointView<'a> {
    /// Index of the proposed device.
    pub device_index: usize,
    /// Reviewed display name.
    pub name: &'a str,
    /// Reviewed key within the proposed device.
    pub key: &'a str,
    /// Attribute or telemetry category.
    #[cfg_attr(test, schemars(schema_with = "super::request::binary_code"))]
    pub r#type: i16,
    /// Operator label for the unit, if present.
    pub unit: Option<&'a str>,
    /// Exact compiled Gateway scalar type.
    #[cfg_attr(test, schemars(range(min = 0, max = 14)))]
    pub data_type: i16,
    /// Reviewed point access mode.
    #[cfg_attr(test, schemars(range(min = 0, max = 2)))]
    pub access_mode: i16,
    /// Native payload validated by the installed driver.
    #[cfg_attr(test, schemars(with = "crate::management::schema::JsonValue"))]
    pub driver_config: &'a Value,
}

/// The complete compiled publication, including the exact protocol-specific selection.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
pub struct PublicationMappingView<Devices, Points, Acquisition> {
    /// Digest of the primary original source.
    pub digest: Sha256Digest,
    /// Device proposals in allocation order.
    pub devices: Devices,
    /// Point proposals in allocation order.
    pub points: Points,
    /// Reviewed protocol acquisition.
    pub acquisition: Acquisition,
}

/// Mapping witnesses for the reviewed transport kind.
#[derive(Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema), schemars(deny_unknown_fields))]
#[serde(tag = "protocol", rename_all = "snake_case")]
pub enum AcquisitionView<'a, Reports, Sources> {
    /// One MMS association and its exact ordered report bindings.
    Mms {
        server: usize,
        access_point: Option<&'a str>,
        reports: Reports,
    },
    /// Captured source-group provenance and device names in allocation order.
    Goose {
        sources: Sources,
        device_names: &'a [String],
    },
}
