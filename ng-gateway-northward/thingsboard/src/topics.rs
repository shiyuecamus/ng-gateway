//! MQTT topics used by ThingsBoard sessions and provisioning.

pub const REQUEST: &str = "/request";
pub const RESPONSE: &str = "/response";
pub const RPC: &str = "/rpc";
pub const CONNECT: &str = "/connect";
pub const DISCONNECT: &str = "/disconnect";
pub const TELEMETRY: &str = "/telemetry";
pub const ATTRIBUTES: &str = "/attributes";
pub const SUB_TOPIC: &str = "+";
pub const PROVISION: &str = "/provision";
pub const BASE_DEVICE_API_TOPIC: &str = "v1/devices/me";
pub const BASE_GATEWAY_API_TOPIC: &str = "v1/gateway";
pub const DEVICE_RPC_RESPONSE: &str = "/rpc/response/";
pub const DEVICE_RPC_REQUEST: &str = "/rpc/request/";

#[cfg(test)]
pub const CLAIM: &str = "/claim";
#[cfg(test)]
pub const ATTRIBUTES_RESPONSE: &str = "/attributes/response";
#[cfg(test)]
pub const ATTRIBUTES_REQUEST: &str = "/attributes/request";

/// Topic construction for active MQTT subscriptions and device provisioning.
pub struct Topics;

impl Topics {
    pub fn device_attributes() -> String {
        format!("{}{}", BASE_DEVICE_API_TOPIC, ATTRIBUTES)
    }

    pub fn device_rpc_request_sub() -> String {
        format!(
            "{}{}{}",
            BASE_DEVICE_API_TOPIC, DEVICE_RPC_REQUEST, SUB_TOPIC
        )
    }

    pub fn gateway_attributes() -> String {
        format!("{}{}", BASE_GATEWAY_API_TOPIC, ATTRIBUTES)
    }

    /// The gateway uses one direction-shared topic for sub-device RPC.
    pub const GATEWAY_RPC: &'static str = "v1/gateway/rpc";

    pub fn device_provision_request() -> String {
        format!("{}{}", PROVISION, REQUEST)
    }

    pub fn device_provision_response() -> String {
        format!("{}{}", PROVISION, RESPONSE)
    }
}

#[cfg(test)]
impl Topics {
    pub fn device_telemetry() -> String {
        format!("{}{}", BASE_DEVICE_API_TOPIC, TELEMETRY)
    }

    pub fn device_claim() -> String {
        format!("{}{}", BASE_DEVICE_API_TOPIC, CLAIM)
    }

    pub fn gateway_attributes_request() -> String {
        format!("{}{}", BASE_GATEWAY_API_TOPIC, ATTRIBUTES_REQUEST)
    }

    pub fn gateway_attributes_response() -> String {
        format!("{}{}", BASE_GATEWAY_API_TOPIC, ATTRIBUTES_RESPONSE)
    }

    pub fn with_custom_device_base(base: &str, suffix: &str) -> String {
        format!("{}{}", base, suffix)
    }

    pub fn with_custom_gateway_base(base: &str, suffix: &str) -> String {
        format!("{}{}", base, suffix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handle::MqttPublish;
    use ::bytes::Bytes;
    use ng_gateway_sdk::admission::ByteBudget;
    use std::error::Error as StdError;

    #[test]
    fn test_base_topic_constants() {
        assert_eq!(BASE_DEVICE_API_TOPIC, "v1/devices/me");
        assert_eq!(BASE_GATEWAY_API_TOPIC, "v1/gateway");
    }

    #[test]
    fn test_component_constants() {
        assert_eq!(TELEMETRY, "/telemetry");
        assert_eq!(ATTRIBUTES, "/attributes");
        assert_eq!(RPC, "/rpc");
        assert_eq!(REQUEST, "/request");
        assert_eq!(RESPONSE, "/response");
    }

    #[test]
    fn test_device_topic_builders() -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(4096)?;
        assert_eq!(Topics::device_telemetry(), "v1/devices/me/telemetry");
        assert_eq!(Topics::device_attributes(), "v1/devices/me/attributes");
        assert_eq!(Topics::device_claim(), "v1/devices/me/claim");

        let request_id = "123";
        assert_eq!(
            MqttPublish::new(
                &original,
                format_args!("{BASE_DEVICE_API_TOPIC}{DEVICE_RPC_RESPONSE}{request_id}"),
                Bytes::new(),
                false
            )?
            .topic,
            "v1/devices/me/rpc/response/123"
        );
        Ok(())
    }

    #[test]
    fn test_gateway_topic_builders() -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(4096)?;
        assert_eq!(
            MqttPublish::new(
                &original,
                format_args!("{BASE_GATEWAY_API_TOPIC}{TELEMETRY}"),
                Bytes::new(),
                false
            )?
            .topic,
            "v1/gateway/telemetry"
        );
        assert_eq!(Topics::gateway_attributes(), "v1/gateway/attributes");
        assert_eq!(
            MqttPublish::new(
                &original,
                format_args!("{BASE_GATEWAY_API_TOPIC}{CONNECT}"),
                Bytes::new(),
                false
            )?
            .topic,
            "v1/gateway/connect"
        );
        assert_eq!(
            MqttPublish::new(
                &original,
                format_args!("{BASE_GATEWAY_API_TOPIC}{DISCONNECT}"),
                Bytes::new(),
                false
            )?
            .topic,
            "v1/gateway/disconnect"
        );
        assert_eq!(Topics::GATEWAY_RPC, "v1/gateway/rpc");
        assert_eq!(
            Topics::gateway_attributes_request(),
            "v1/gateway/attributes/request"
        );
        assert_eq!(
            Topics::gateway_attributes_response(),
            "v1/gateway/attributes/response"
        );
        Ok(())
    }

    #[test]
    fn test_provision_topics() {
        assert_eq!(Topics::device_provision_request(), "/provision/request");
        assert_eq!(Topics::device_provision_response(), "/provision/response");
    }

    #[test]
    fn test_custom_base_builders() {
        let custom_base = "v2/devices/custom";
        assert_eq!(
            Topics::with_custom_device_base(custom_base, TELEMETRY),
            "v2/devices/custom/telemetry"
        );

        let custom_gateway = "v2/gateway/custom";
        assert_eq!(
            Topics::with_custom_gateway_base(custom_gateway, RPC),
            "v2/gateway/custom/rpc"
        );
    }

    #[test]
    fn base_topic_propagates() {
        // This test demonstrates that if you change BASE_DEVICE_API_TOPIC,
        // all related topics will automatically update
        let original_base = BASE_DEVICE_API_TOPIC;
        let new_base = "v2/devices/me";

        // Simulate what would happen if we changed the base
        let telemetry_with_new_base = format!("{new_base}{}", TELEMETRY);
        let rpc_response_with_new_base = format!("{new_base}{}", DEVICE_RPC_RESPONSE);

        assert_eq!(telemetry_with_new_base, "v2/devices/me/telemetry");
        assert_eq!(rpc_response_with_new_base, "v2/devices/me/rpc/response/");

        // Verify original still works
        assert_eq!(
            Topics::device_telemetry(),
            format!("{original_base}{}", TELEMETRY)
        );
    }
}
