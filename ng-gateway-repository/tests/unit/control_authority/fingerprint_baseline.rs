//! Source147 private fingerprint oracle. Its owned FromQueryResult projection
//! deliberately preserves the original eight-field macro and sequential errors.
use super::super::JsonLimits;
use crate::control_operation::{canonical_json, invalid, nonnegative, statement, ControlError};
use ng_gateway_domain::{
    domain::driver::DriverArtifactIdentity,
    enums::common::{OsArch, OsType},
};
use ng_gateway_test_support::sqlite_rows::SqliteInteger;
use sea_orm::{ConnectionTrait, FromQueryResult};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

#[derive(FromQueryResult)]
struct OriginalArtifact {
    checksum: String,
    driver_type: String,
    version: String,
    boot_contract: String,
    sdk_version: String,
    os_type: SqliteInteger<OsType>,
    os_arch: SqliteInteger<OsArch>,
    size: i64,
}
impl From<OriginalArtifact> for DriverArtifactIdentity {
    fn from(value: OriginalArtifact) -> Self {
        Self {
            checksum: value.checksum,
            driver_type: value.driver_type,
            version: value.version,
            boot_contract: value.boot_contract,
            sdk_version: value.sdk_version,
            os_type: value.os_type.0,
            os_arch: value.os_arch.0,
            size: value.size,
        }
    }
}

pub(super) async fn fingerprint<C: ConnectionTrait>(
    db: &C,
    channel_id: i32,
    device_id: i32,
    limits: &JsonLimits,
) -> Result<String, ControlError> {
    let size = db.query_one_raw(statement("SELECT length(CAST(COALESCE(c.driver_config,'null') AS BLOB))+length(CAST(COALESCE(d.driver_config,'null') AS BLOB))+length(CAST(COALESCE(a.checksum,'')||COALESCE(a.driver_type,'')||COALESCE(a.version,'')||COALESCE(a.boot_contract,'')||COALESCE(a.sdk_version,'') AS BLOB)) AS config_bytes FROM device d JOIN channel c ON c.id=d.channel_id LEFT JOIN driver a ON a.id=c.driver_id WHERE d.id=? AND c.id=?",vec![device_id.into(),channel_id.into()])).await?
        .ok_or_else(|| invalid("engineering device does not belong to the channel"))?;
    if nonnegative(size.try_get("", "config_bytes")?)? > limits.max_bytes {
        return Err(invalid(
            "engineering route configuration exceeds control request budget",
        ));
    }
    let row = db.query_one_raw(statement("SELECT c.driver_id,c.driver_config AS channel_config,d.driver_config AS device_config FROM device d JOIN channel c ON c.id=d.channel_id WHERE d.id=? AND c.id=?",vec![device_id.into(),channel_id.into()])).await?
        .ok_or_else(|| invalid("engineering route disappeared during verification"))?;
    let channel: Value = serde_json::from_str(&row.try_get::<String>("", "channel_config")?)?;
    let device: Value = row
        .try_get::<Option<String>>("", "device_config")?
        .map(|value| serde_json::from_str(&value))
        .transpose()?
        .unwrap_or(Value::Null);
    let driver_id = row.try_get::<i32>("", "driver_id")?;
    let registered = db.query_one_raw(statement(
        "SELECT checksum,driver_type,version,boot_contract,sdk_version,os_type,os_arch,size FROM driver WHERE id=?",
        vec![driver_id.into()],
    )).await?.ok_or_else(|| invalid("physical route has no registered driver artifact"))?;
    let artifact: DriverArtifactIdentity =
        OriginalArtifact::from_query_result(&registered, "")?.into();
    artifact
        .validate()
        .map_err(|error| invalid(&error.to_string()))?;
    let value = json!({"driverId":driver_id,"artifact":artifact,"channel":channel,"device":device});
    Ok(hex::encode(Sha256::digest(
        canonical_json(&value, limits.max_bytes, limits.max_depth, limits.max_nodes)?.as_bytes(),
    )))
}
