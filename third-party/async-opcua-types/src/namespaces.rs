//! Utilities for working with namespaces.

use hashbrown::HashMap;

use crate::array::{values::Values, Array};
use crate::{ExpandedNodeId, NodeId, UAString};

/// Utility for handling assignment of namespaces on server startup.
#[derive(Debug, Default, Clone)]
pub struct NamespaceMap {
    known_namespaces: HashMap<String, u16>,
}

impl NamespaceMap {
    /// Create a new namespace map containing only the base namespace.
    pub fn new() -> Self {
        let mut known_namespaces = HashMap::new();
        known_namespaces.insert("http://opcfoundation.org/UA/".to_owned(), 0u16);

        Self { known_namespaces }
    }

    /// Create a new namespace map from the given list of namespaces.
    pub fn new_full(map: HashMap<String, u16>) -> Self {
        Self {
            known_namespaces: map,
        }
    }

    /// Add a new namespace, returning its index in the namespace map.
    /// If the namespace is already added, its old index is returned.
    pub fn add_namespace(&mut self, namespace: &str) -> u16 {
        if let Some(ns) = self.known_namespaces.get(namespace) {
            return *ns;
        }
        let max = self
            .known_namespaces
            .iter()
            .map(|kv| *kv.1)
            .max()
            .unwrap_or_default();
        self.known_namespaces.insert(namespace.to_owned(), max + 1);

        max + 1
    }

    /// Return the inner namespace map.
    pub fn known_namespaces(&self) -> &HashMap<String, u16> {
        &self.known_namespaces
    }

    /// Get the index of the given namespace.
    pub fn get_index(&self, ns: &str) -> Option<u16> {
        self.known_namespaces.get(ns).copied()
    }

    /// Try to resolve an expanded node ID to a NodeId.
    pub fn resolve_node_id<'b>(
        &self,
        id: &'b ExpandedNodeId,
    ) -> Option<std::borrow::Cow<'b, NodeId>> {
        id.try_resolve(self)
    }
}

/// Utility handling namespaces when loading node sets.
pub struct NodeSetNamespaceMapper<'a> {
    namespaces: &'a mut NamespaceMap,
    index_map: HashMap<u16, u16>,
}

#[derive(Debug)]
/// Error returned when trying to get an index that is not initialized.
pub struct UninitializedIndex(pub u16);

impl<'a> NodeSetNamespaceMapper<'a> {
    /// Create a new namespace mapper from the given namespace map.
    pub fn new(namespaces: &'a mut NamespaceMap) -> Self {
        Self {
            namespaces,
            index_map: HashMap::new(),
        }
    }

    /// Add a namespace. `index_in_node_set` is the index in the NodeSet2 file being loaded.
    pub fn add_namespace(&mut self, namespace: &str, index_in_node_set: u16) {
        let index = self.namespaces.add_namespace(namespace);
        self.index_map.insert(index_in_node_set, index);
    }

    /// Get the index of a namespace given its index in a NodeSet2 file.
    pub fn get_index(&self, index_in_node_set: u16) -> Result<u16, UninitializedIndex> {
        if index_in_node_set == 0 {
            return Ok(0);
        }
        let Some(idx) = self.index_map.get(&index_in_node_set) else {
            return Err(UninitializedIndex(index_in_node_set));
        };
        Ok(*idx)
    }

    /// Return the inner namespace map.
    pub fn namespaces(&'a self) -> &'a NamespaceMap {
        &*self.namespaces
    }

    /// Return the inner index map.
    pub fn index_map(&self) -> &HashMap<u16, u16> {
        &self.index_map
    }
}

impl TryFrom<&Array> for NamespaceMap {
    type Error = crate::Error;
    fn try_from(array: &Array) -> Result<Self, Self::Error> {
        if array.dimensions().is_some() {
            return Err(crate::Error::decoding(
                "NamespaceArray must be one-dimensional",
            ));
        }
        let Values::String(values) = array.values() else {
            return Err(crate::Error::decoding(
                "NamespaceArray is not a String array",
            ));
        };
        Self::try_from(values.as_slice())
    }
}

impl TryFrom<&[UAString]> for NamespaceMap {
    type Error = crate::Error;
    fn try_from(values: &[UAString]) -> Result<Self, Self::Error> {
        if values.is_empty() || values.len() > usize::from(u16::MAX) + 1 {
            return Err(crate::Error::decoding(
                "NamespaceArray cardinality is outside UInt16 indexes",
            ));
        }
        let mut namespaces = HashMap::with_capacity(values.len());
        for (index, value) in values.iter().enumerate() {
            let uri = value.as_ref();
            if value.is_null()
                || uri.is_empty()
                || (index == 0 && uri != "http://opcfoundation.org/UA/")
            {
                return Err(crate::Error::decoding(
                    "NamespaceArray contains a null/empty URI or an invalid namespace zero",
                ));
            }
            let index = u16::try_from(index).map_err(crate::Error::decoding)?;
            if namespaces.insert(uri.to_owned(), index).is_some() {
                return Err(crate::Error::decoding(
                    "NamespaceArray contains duplicate URIs",
                ));
            }
        }
        Ok(Self {
            known_namespaces: namespaces,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespace_array_validation_owns_native_type_rank_and_identity() -> crate::EncodingResult<()>
    {
        let uris = vec![
            UAString::from("http://opcfoundation.org/UA/"),
            UAString::from("urn:factory"),
        ];
        let valid = Array::from(uris.clone());
        let map = NamespaceMap::try_from(&valid)?;
        assert_eq!(map.get_index("urn:factory"), Some(1));
        let invalid = [
            Array::from(Vec::<UAString>::new()),
            Array::from(vec![1_u32]),
            Array::from(vec![UAString::null()]),
            Array::from(vec![UAString::from("")]),
            Array::from(vec![UAString::from("urn:wrong-zero")]),
            Array::from(vec![uris[0].clone(), uris[0].clone()]),
            Array::try_from((Values::from(uris), vec![1, 2])).map_err(crate::Error::encoding)?,
        ];
        for array in invalid {
            assert!(NamespaceMap::try_from(&array).is_err());
        }
        let maximum = std::iter::once(UAString::from("http://opcfoundation.org/UA/"))
            .chain((1..=u16::MAX).map(|index| UAString::from(format!("urn:namespace:{index}"))))
            .collect::<Vec<_>>();
        let map = NamespaceMap::try_from(maximum.as_slice())?;
        assert_eq!(map.get_index("urn:namespace:65535"), Some(u16::MAX));
        let mut excessive = maximum;
        excessive.push(UAString::from("urn:namespace:65536"));
        assert!(NamespaceMap::try_from(excessive.as_slice()).is_err());
        Ok(())
    }
}
