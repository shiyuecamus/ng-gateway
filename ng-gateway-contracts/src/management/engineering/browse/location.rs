//! Select one native location and a bounded window within it.

use serde::{Deserialize, Serialize};

/// One native component with ordered array indices.
#[derive(Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct BrowseComponent<Text, Indices> {
    /// Exact declaration name.
    pub name: Text,
    /// Outer-to-inner indices for the selected array prefix.
    #[cfg_attr(test, schemars(length(max = 64)))]
    pub indices: Indices,
}

/// Typed location in one digest-bound engineering graph.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BrowseLocation<Text, Components> {
    /// Native data-set directory under an exact LN owner.
    DataSets {
        server: usize,
        domain: Text,
        logical_node: Text,
    },
    /// Declared RCB instances under one exact logical node.
    ReportControls {
        server: usize,
        domain: Text,
        logical_node: Text,
    },
    /// Native ordered membership of one exact declared data set, including repetitions.
    DataSetMembers {
        server: usize,
        domain: Text,
        logical_node: Text,
        data_set: Text,
    },
    /// List APs that share one declared server owner.
    AccessPoints { server: usize },
    /// List ConnectedAP addresses for an exact AP, preserving subnetwork order.
    NetworkAddresses { server: usize, access_point: Text },
    /// List exact P type/value pairs from one ConnectedAP address.
    AddressParameters {
        server: usize,
        access_point: Text,
        network: usize,
    },
    /// List logical devices in one server, preserving declared order.
    LogicalDevices { server: usize },
    /// List logical nodes in the exact effective MMS domain.
    LogicalNodes { server: usize, domain: Text },
    /// List objects, structure children or the elements of one compact array.
    Data {
        server: usize,
        domain: Text,
        logical_node: Text,
        path: Components,
    },
    /// List enum ordinal/label pairs for one scalar or concrete array element.
    EnumerationValues {
        server: usize,
        domain: Text,
        logical_node: Text,
        path: Components,
    },
}

/// Read-only browse input with independent path and result-page limits.
#[derive(Deserialize)]
#[cfg_attr(test, derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct BrowseRequest<Location> {
    /// Exact location in the immutable source graph.
    pub location: Location,
    /// Offset within the location's native declaration order.
    pub offset: usize,
    /// Count limit checked by the service before any response allocation.
    pub limit: usize,
}
