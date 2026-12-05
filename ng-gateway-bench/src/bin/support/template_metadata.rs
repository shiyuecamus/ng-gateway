//! Read template metadata from the driver selected by Cargo.

use anyhow::Result as AnyhowResult;
#[cfg(feature = "modbus")]
use ng_driver_modbus::{NG_DRIVER_METADATA_JSON, NG_DRIVER_TYPE};
#[cfg(feature = "opcua")]
use ng_driver_opcua::{NG_DRIVER_METADATA_JSON, NG_DRIVER_TYPE};
use ng_gateway_sdk::ui_schema::DriverSchemas;

pub(super) fn driver_schemas() -> AnyhowResult<(&'static str, DriverSchemas)> {
    anyhow::ensure!(
        !NG_DRIVER_METADATA_JSON.is_empty(),
        "driver returned empty metadata json"
    );
    let schemas = serde_json::from_slice(&NG_DRIVER_METADATA_JSON)?;
    Ok((NG_DRIVER_TYPE, schemas))
}
