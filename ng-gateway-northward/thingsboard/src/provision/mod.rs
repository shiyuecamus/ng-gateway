pub(crate) mod attempt;
pub(crate) mod store;
use super::config::ProvisionMethod;
use ng_gateway_sdk::error::{NorthwardError, NorthwardResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Device provision request for ThingsBoard
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvisionRequest {
    /// Device name
    pub device_name: String,
    /// Provision device key
    pub provision_device_key: String,
    /// Provision device secret
    pub provision_device_secret: String,
    /// Credentials type
    pub credentials_type: ProvisionMethod,
    /// Is Gateway
    #[serde(default = "ProvisionRequest::default_gateway")]
    pub gateway: bool,
    /// Access token (for ACCESS_TOKEN type)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// Username (for MQTT_BASIC type)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Password (for MQTT_BASIC type)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// Client ID (for MQTT_BASIC type)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// Public certificate PEM in ThingsBoard's `hash` field (X509_CERTIFICATE).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hash: Option<String>,
}

impl ProvisionRequest {
    /// Create a new provision request
    pub fn new(
        device_name: String,
        provision_device_key: String,
        provision_device_secret: String,
        provision_method: ProvisionMethod,
    ) -> Self {
        Self {
            device_name,
            provision_device_key,
            provision_device_secret,
            credentials_type: provision_method,
            gateway: true,
            token: None,
            username: None,
            password: None,
            client_id: None,
            hash: None,
        }
    }

    /// Validate the provision request
    pub fn validate(&self) -> NorthwardResult<()> {
        if self.device_name.is_empty() {
            return Err(NorthwardError::ConfigurationError {
                message: "Device name cannot be empty".to_string(),
            });
        }

        if self.provision_device_key.is_empty() {
            return Err(NorthwardError::ConfigurationError {
                message: "Provision device key cannot be empty".to_string(),
            });
        }

        if self.provision_device_secret.is_empty() {
            return Err(NorthwardError::ConfigurationError {
                message: "Provision device secret cannot be empty".to_string(),
            });
        }

        Ok(())
    }

    fn default_gateway() -> bool {
        true
    }
}

/// Device provision response from ThingsBoard
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvisionResponse {
    /// Device ID (for X509_CERTIFICATE type)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    /// Credentials type (only present on success)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credentials_type: Option<ProvisionMethod>,
    /// Credentials value (only present on success, format depends on type)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credentials_value: Option<Value>,
    /// Status of the provision request
    pub status: ProvisionStatus,
    /// Error message (only present on failure)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_msg: Option<String>,
}

/// Provision status
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ProvisionStatus {
    Success,
    Failure,
    NotFound,
}

/// MQTT Basic credentials structure for provision response
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MqttBasicCredentials {
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub user_name: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
}

impl ProvisionResponse {
    /// Check if the provision was successful
    pub fn is_success(&self) -> bool {
        self.status == ProvisionStatus::Success
    }

    /// Extract credentials from the response
    pub fn extract_credentials(&self) -> NorthwardResult<ProvisionCredentials> {
        if !self.is_success() {
            let error_msg = self.error_msg.as_deref().unwrap_or("Unknown error");
            return Err(NorthwardError::ProvisionFailed {
                platform: "thingsboard".to_string(),
                reason: format!("Provision failed: {error_msg}"),
            });
        }

        let credentials_type =
            self.credentials_type
                .as_ref()
                .ok_or(NorthwardError::ProvisionFailed {
                    platform: "thingsboard".to_string(),
                    reason: "Missing credentials type in provision response".to_string(),
                })?;

        let credentials_value =
            self.credentials_value
                .as_ref()
                .ok_or(NorthwardError::ProvisionFailed {
                    platform: "thingsboard".to_string(),
                    reason: "Missing credentials value in provision response".to_string(),
                })?;

        match credentials_type {
            ProvisionMethod::AccessToken => {
                let token =
                    credentials_value
                        .as_str()
                        .ok_or(NorthwardError::DeserializationError {
                            reason: "Invalid access token in provision response".to_string(),
                        })?;

                Ok(ProvisionCredentials::AccessToken {
                    token: token.to_string(),
                })
            }
            ProvisionMethod::MqttBasic => {
                let creds: MqttBasicCredentials = serde_json::from_value(credentials_value.clone())
                    .map_err(|e| NorthwardError::DeserializationError {
                        reason: format!("Invalid MQTT basic credentials: {e}"),
                    })?;

                Ok(ProvisionCredentials::MqttBasic {
                    client_id: creds.client_id.unwrap_or_default(),
                    username: creds.user_name.unwrap_or_default(),
                    password: creds.password.unwrap_or_default(),
                })
            }
            ProvisionMethod::X509Certificate => {
                let certificate = credentials_value.as_str().ok_or_else(|| {
                    NorthwardError::DeserializationError {
                        reason: "X.509 provisioning must acknowledge a public certificate string"
                            .into(),
                    }
                })?;
                Ok(ProvisionCredentials::X509Certificate {
                    certificate: certificate.into(),
                })
            }
        }
    }
}

/// Extracted provision credentials (stored in extension manager)
/// Credentials for connecting to ThingsBoard
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProvisionCredentials {
    /// No authentication (insecure, for testing only)
    None,
    /// Access token authentication
    AccessToken { token: String },
    /// MQTT basic authentication (username/password)
    MqttBasic {
        /// Server-assigned identity in provision mode; direct configuration owns its identity.
        client_id: String,
        username: String,
        password: String,
    },
    /// X.509 certificate authentication
    X509Certificate { certificate: String },
}

impl ProvisionCredentials {
    /// Validate credential identity without exposing secret values in errors.
    pub(crate) fn validate_for(&self, method: &ProvisionMethod) -> NorthwardResult<()> {
        let text = |value: &str| value.len() <= usize::from(u16::MAX) && !value.contains('\0');
        let valid = match (self, method) {
            (Self::AccessToken { token }, ProvisionMethod::AccessToken) => {
                !token.is_empty() && text(token)
            }
            (
                Self::MqttBasic {
                    client_id,
                    username,
                    password,
                },
                ProvisionMethod::MqttBasic,
            ) => {
                text(client_id)
                    && text(username)
                    && password.len() <= usize::from(u16::MAX)
                    && (!client_id.is_empty() || !username.is_empty())
                    && (!username.is_empty() || password.is_empty())
            }
            (Self::X509Certificate { certificate }, ProvisionMethod::X509Certificate) => {
                !certificate.is_empty()
            }
            _ => false,
        };
        if valid {
            Ok(())
        } else {
            Err(NorthwardError::ConfigurationError {message:"provision credentials do not match the selected method or valid MQTT identity combinations".into()})
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ProvisionCredentials, ProvisionResponse};
    use crate::config::ProvisionMethod;
    use ng_gateway_sdk::error::NorthwardError;
    use std::error::Error as StdError;
    #[test]
    fn x509_accepts_only_public_certificate_and_refuses_remote_private_key_object(
    ) -> Result<(), Box<dyn StdError>> {
        let response: ProvisionResponse = serde_json::from_value(
            serde_json::json!({"status":"SUCCESS","credentialsType":"X509_CERTIFICATE","credentialsValue":"local-public-certificate"}),
        )?;
        assert!(
            matches!(response.extract_credentials()?,ProvisionCredentials::X509Certificate {certificate} if certificate=="local-public-certificate")
        );
        let response: ProvisionResponse = serde_json::from_value(
            serde_json::json!({"status":"SUCCESS","credentialsType":"X509_CERTIFICATE","credentialsValue":{"certificate":"remote","privateKey":"remote-key"}}),
        )?;
        assert!(matches!(
            response.extract_credentials(),
            Err(NorthwardError::DeserializationError { .. })
        ));
        Ok(())
    }

    #[test]
    fn basic_optional_wire_fields_preserve_valid_authentication_combinations(
    ) -> Result<(), Box<dyn StdError>> {
        for (wire, valid) in [
            (serde_json::json!({"clientId":"id"}), true),
            (
                serde_json::json!({"userName":"user","password":"secret"}),
                true,
            ),
            (serde_json::json!({"clientId":"id","userName":"user"}), true),
            (
                serde_json::json!({"clientId":"id","userName":null,"password":null}),
                true,
            ),
            (serde_json::json!({}), false),
            (serde_json::json!({"password":"secret"}), false),
            (
                serde_json::json!({"clientId":"id","password":"secret"}),
                false,
            ),
        ] {
            let response: ProvisionResponse = serde_json::from_value(
                serde_json::json!({"status":"SUCCESS","credentialsType":"MQTT_BASIC","credentialsValue":wire}),
            )?;
            let credential = response.extract_credentials()?;
            assert_eq!(
                credential.validate_for(&ProvisionMethod::MqttBasic).is_ok(),
                valid
            );
        }
        Ok(())
    }
}
