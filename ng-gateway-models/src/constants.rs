// Constants for the ng modules
// This file contains global constants used across the application

/// The default configuration file name for the application.
/// This constant is used to specify the default configuration file
/// that the application will attempt to load at startup.
pub const DEFAULT_CONFIG_FILE_NAME: &str = "gateway.toml";

/// HTTP bearer authentication scheme.
pub const BEARER_TOKEN: &str = "Bearer";

pub const SYSTEM_ADMIN_ROLE_CODE: &str = "SYSTEM_ADMIN";
pub const SYSTEM_ADMIN_ROLE_NAME: &str = "系统管理员";

pub const LOG_DIR: &str = "./logs";
pub const DATA_DIR: &str = "./data";
pub const CERT_DIR: &str = "./certs";
pub const PKI_DIR: &str = "./pki";
pub const DRIVER_DIR: &str = "./drivers";
pub const PLUGIN_DIR: &str = "./plugins";
pub const BUILTIN_DIR: &str = "builtin";
pub const CUSTOM_DIR: &str = "custom";

/// Environment variable prefix for config overrides (used by `config::Environment`).
///
/// Example:
/// - `NG__GENERAL__COLLECTOR__COLLECTION_TIMEOUT_MS=10000`
pub const ENV_PREFIX: &str = "NG";

/// Environment variable segment separator for config overrides.
///
/// Must match `config::Environment::separator(...)` used in settings loading.
pub const ENV_SEPARATOR: &str = "__";
