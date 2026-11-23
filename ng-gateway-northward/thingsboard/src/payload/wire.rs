//! Borrowed ThingsBoard wire views avoid cloned JSON trees before bounded encoding.

use ng_gateway_sdk::northward::model::ClientRpcResponse;
use serde::{ser::SerializeMap, Serialize, Serializer};

/// Gateway connect body borrowing the immutable host request.
#[derive(Serialize)]
pub(crate) struct Connected<'a> {
    /// Retained device identity.
    pub device: &'a str,
    /// Original device type, serialized under the ThingsBoard wire key.
    #[serde(rename = "type")]
    pub device_type: &'a str,
}

/// Gateway disconnect body borrowing the immutable host request.
#[derive(Serialize)]
pub(crate) struct Disconnected<'a> {
    /// Retained device identity.
    pub device: &'a str,
}

/// Platform reply framing borrows the original result/error without a JSON-tree clone.
pub(crate) enum Reply<'a> {
    /// Sub-device reply preserves the numeric platform correlation and business result.
    SubDevice {
        /// Actual target snapshot.
        device: &'a str,
        /// Parsed original platform correlation, never a new business identity.
        id: i64,
        /// Immutable host reply; success represents acceptance, not physical completion.
        response: &'a ClientRpcResponse,
    },
    /// Gateway replies preserve the existing top-level result representation.
    Gateway(&'a ClientRpcResponse),
}

/// Nested sub-device acceptance evidence borrows its canonical host reply.
struct AcceptedOperation<'a>(&'a ClientRpcResponse);

impl Serialize for AcceptedOperation<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("accepted", &self.0.is_success())?;
        if self.0.is_success() {
            map.serialize_entry("operation", &self.0.result)?;
        } else {
            map.serialize_entry("error", &self.0.error)?;
        }
        map.end()
    }
}

impl Serialize for Reply<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::SubDevice {
                device,
                id,
                response,
            } => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("device", device)?;
                map.serialize_entry("id", id)?;
                map.serialize_entry("data", &AcceptedOperation(response))?;
                map.end()
            }
            Self::Gateway(response) => {
                if response.is_success() {
                    if let Some(result) = &response.result {
                        return result.serialize(serializer);
                    }
                }
                let mut map =
                    serializer.serialize_map(Some(if response.is_success() { 1 } else { 2 }))?;
                map.serialize_entry("success", &response.is_success())?;
                if !response.is_success() {
                    map.serialize_entry("error", &response.error)?;
                }
                map.end()
            }
        }
    }
}
