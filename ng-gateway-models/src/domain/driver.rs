use super::common::{PageParams, TimeRangeParams};
use crate::{
    entities::driver::{ActiveModel, Entity as DriverEntity, Model as DriverModel},
    enums::common::{OsArch, OsType, SourceType},
    initializer::SeedableTrait,
};
use chrono::{DateTime, Utc};
use sea_orm::{
    DeriveIntoActiveModel, DerivePartialModel, FromQueryResult, IntoActiveModel, ModelTrait,
};
use serde::{Deserialize, Serialize};
use validator::Validate;

#[derive(Debug, Clone, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct DriverPageParams {
    pub name: Option<String>,
    pub driver_type: Option<String>,
    pub source: Option<SourceType>,
    pub version: Option<String>,
    pub sdk_version: Option<String>,
    pub os_type: Option<OsType>,
    pub os_arch: Option<OsArch>,
    #[serde(flatten)]
    #[validate(nested)]
    pub page: PageParams,
    #[serde(flatten)]
    #[validate(nested)]
    pub time_range: TimeRangeParams,
}

#[derive(Debug, Serialize, Deserialize, DerivePartialModel, FromQueryResult)]
#[serde(rename_all = "camelCase")]
#[sea_orm(entity = "<crate::entities::prelude::DriverModel as ModelTrait>::Entity")]
pub struct DriverInfo {
    pub id: i32,
    pub name: String,
    pub description: Option<String>,
    pub driver_type: String,
    pub source: SourceType,
    pub version: String,
    pub boot_contract: String,
    pub sdk_version: String,
    pub os_type: OsType,
    pub os_arch: OsArch,
    pub size: i64,
    pub path: String,
    pub checksum: String,
    pub metadata: serde_json::Value,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq, DeriveIntoActiveModel, Validate, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewDriver {
    pub name: String,
    pub description: Option<String>,
    pub driver_type: String,
    pub source: SourceType,
    pub version: String,
    pub boot_contract: String,
    pub sdk_version: String,
    pub os_type: OsType,
    pub os_arch: OsArch,
    pub size: i64,
    pub path: String,
    pub checksum: String,
    pub metadata: serde_json::Value,
}

impl SeedableTrait for NewDriver {
    type ActiveModel = ActiveModel;
    type Entity = DriverEntity;

    fn get_active_model(&self) -> Self::ActiveModel {
        self.clone().into_active_model()
    }
}

#[derive(Clone, Debug, PartialEq, DeriveIntoActiveModel, Validate, Deserialize)]
pub struct UpdateDriver {
    pub id: i32,
    pub name: String,
    pub description: Option<Option<String>>,
    pub driver_type: String,
    pub source: SourceType,
    pub version: String,
    pub boot_contract: String,
    pub sdk_version: String,
    pub os_type: OsType,
    pub os_arch: OsArch,
    pub size: i64,
    pub path: String,
    pub checksum: String,
    pub metadata: serde_json::Value,
}

#[derive(Debug, Clone, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct PathEntityId {
    pub entity: String,
    pub id: i32,
}

#[derive(Debug, Clone, Deserialize, Validate)]
#[serde(rename_all = "camelCase")]
pub struct TemplateQuery {
    pub locale: Option<String>,
}

/// Immutable artifact identity used by engineering verification and the loaded-library witness.
/// A DB identity alone does not prove that the running factory came from these bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, FromQueryResult)]
#[serde(rename_all = "camelCase")]
pub struct DriverArtifactIdentity {
    pub checksum: String,
    pub driver_type: String,
    pub version: String,
    pub boot_contract: String,
    pub sdk_version: String,
    pub os_type: OsType,
    pub os_arch: OsArch,
    pub size: i64,
}

#[derive(Debug, thiserror::Error)]
#[error("invalid driver artifact identity: {0}")]
pub struct DriverArtifactIdentityError(pub &'static str);

impl DriverArtifactIdentity {
    /// Reject missing or malformed identities before they can authorize a physical route.
    pub fn validate(&self) -> Result<(), DriverArtifactIdentityError> {
        if self.checksum.len() != 64
            || !self
                .checksum
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(DriverArtifactIdentityError(
                "checksum must be a lowercase SHA-256 digest",
            ));
        }
        if self.driver_type.is_empty()
            || self.driver_type.len() > 128
            || !self.driver_type.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
            })
        {
            return Err(DriverArtifactIdentityError(
                "driver type must be a canonical identifier",
            ));
        }
        for value in [&self.version, &self.sdk_version] {
            if value.is_empty()
                || value.len() > 128
                || value.chars().any(char::is_whitespace)
                || value.chars().any(char::is_control)
            {
                return Err(DriverArtifactIdentityError(
                    "version must be a nonempty bounded identifier",
                ));
            }
        }
        if self.boot_contract != ng_gateway_sdk::sdk::SDK_BOOT_CONTRACT
            || self.size <= 0
            || self.os_type == OsType::Unknown
            || self.os_arch == OsArch::Unknown
        {
            return Err(DriverArtifactIdentityError(
                "boot contract, binary size and platform must be valid",
            ));
        }
        Ok(())
    }
}

impl TryFrom<&DriverModel> for DriverArtifactIdentity {
    type Error = DriverArtifactIdentityError;
    fn try_from(value: &DriverModel) -> Result<Self, Self::Error> {
        let identity = Self {
            checksum: value.checksum.clone(),
            driver_type: value.driver_type.clone(),
            version: value.version.clone(),
            boot_contract: value.boot_contract.clone(),
            sdk_version: value.sdk_version.clone(),
            os_type: value.os_type,
            os_arch: value.os_arch,
            size: value.size,
        };
        identity.validate()?;
        Ok(identity)
    }
}
