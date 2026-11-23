//! ThingsBoard model conversion implementation (low-frequency path).
//!
//! This module implements `NorthwardModelConverter` for ThingsBoard, converting JSON
//! config into a typed, downcastable `PluginConfig` object. This MUST be deterministic
//! and MUST NOT perform any network or blocking I/O.

use super::config::ThingsBoardPluginConfig;
use ng_gateway_sdk::{
    error::{NorthwardError, NorthwardResult},
    northward::PluginConfig,
    supervision::converter::NorthwardModelConverter,
};
use std::sync::Arc;

/// ThingsBoard default model converter.
#[derive(Debug, Clone, Default)]
pub struct ThingsBoardConverter;

impl NorthwardModelConverter for ThingsBoardConverter {
    fn convert_plugin_config(
        &self,
        config: serde_json::Value,
    ) -> NorthwardResult<Arc<dyn PluginConfig>> {
        let config: ThingsBoardPluginConfig =
            serde_json::from_value(config).map_err(|e| NorthwardError::SerializationError {
                reason: e.to_string(),
            })?;
        config.validate()?;
        Ok(Arc::new(config))
    }

    fn validate_config_transition(
        &self,
        previous: &dyn PluginConfig,
        candidate: &dyn PluginConfig,
    ) -> NorthwardResult<()> {
        if previous.downcast_ref::<ThingsBoardPluginConfig>().is_none()
            || candidate
                .downcast_ref::<ThingsBoardPluginConfig>()
                .is_none()
        {
            return Err(NorthwardError::ConfigurationError {
                message: "ThingsBoard plugin config type changed".into(),
            });
        }
        Ok(())
    }
}
