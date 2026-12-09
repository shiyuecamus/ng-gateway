//! Pure descriptors for protocol-negotiated session capabilities and collection plan cache keys.

use crate::generation::{ActivationGeneration, CapabilityVersion, SessionGeneration};
use serde::{Deserialize, Serialize};

/// Protocol-negotiated session capabilities published by a connected driver session.
///
/// Drivers MUST return `None` before handshake or capability discovery finishes so
/// collectors never reuse a stale compiled plan against unknown peer limits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionCapabilities {
    /// Monotonic capability revision incremented whenever any field changes in-session.
    pub version: CapabilityVersion,
    /// Negotiated PDU byte ceiling when protocol-defined (zero when not applicable).
    pub pdu_bytes: u32,
    /// Namespace or address-space mapping version (e.g., OPC UA NamespaceArray epoch).
    pub namespace_version: u64,
    /// Effective items or nodes per request ceiling (e.g., OPC UA MaxNodesPerRead).
    pub max_items_per_request: u32,
    /// Maximum concurrent in-flight requests allowed by the negotiated session.
    pub max_in_flight_requests: u16,
}

impl SessionCapabilities {
    /// Construct static session capabilities for protocols without dynamic peer negotiation.
    pub const fn static_default() -> Self {
        Self {
            version: CapabilityVersion::initial(),
            pdu_bytes: 0,
            namespace_version: 0,
            max_items_per_request: 0,
            max_in_flight_requests: 1,
        }
    }
}

/// Complete invalidation key governing compiled collection plan reuse within a channel.
///
/// Any change to configuration activation, transport session, negotiated protocol
/// capabilities, or concurrency profile forces deterministic recompilation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CollectionPlanCacheKey {
    /// Configuration activation owning the channel's point and slot layout.
    pub activation_generation: ActivationGeneration,
    /// Active driver transport session generation.
    pub session_generation: SessionGeneration,
    /// Negotiated protocol capabilities for the active session.
    pub capabilities: SessionCapabilities,
    /// Effective maximum concurrent group executions for the channel.
    pub concurrency_profile: u16,
}

#[cfg(test)]
mod tests {
    use super::{CollectionPlanCacheKey, SessionCapabilities};
    use crate::generation::{ActivationGeneration, CapabilityVersion, SessionGeneration};

    #[test]
    fn capability_change_alters_cache_key() {
        let base = CollectionPlanCacheKey {
            activation_generation: ActivationGeneration::initial(),
            session_generation: SessionGeneration::initial(),
            capabilities: SessionCapabilities {
                version: CapabilityVersion::initial(),
                pdu_bytes: 240,
                namespace_version: 1,
                max_items_per_request: 64,
                max_in_flight_requests: 2,
            },
            concurrency_profile: 4,
        };
        let Some(next_ver) = base.capabilities.version.checked_next() else {
            panic!("next capability version");
        };
        let updated = CollectionPlanCacheKey {
            capabilities: SessionCapabilities {
                version: next_ver,
                pdu_bytes: 480,
                ..base.capabilities
            },
            ..base
        };
        assert_ne!(base, updated);
    }
}
