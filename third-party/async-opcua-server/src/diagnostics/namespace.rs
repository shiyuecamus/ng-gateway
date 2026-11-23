//! Namespace facts and visible snapshots retain the actual caller's original allocation domain.

use crate::node_manager::{NodeManagersRef, RequestContext};
use opcua_nodes::allocation::table::AdmittedTable;
use opcua_types::{
    admission::{cloning::AdmittedClone, DecodeScope, Decoded},
    numeric_range::NumericRange,
    AccessRestrictionType, DateTime, EncodingResult, IdType, RolePermissionType, StatusCode,
};
use std::{collections::hash_map::RandomState, hash::BuildHasher};

/// Provider configuration facts; runtime copies use the actual original-domain clone contract.
#[derive(Default, Clone, Debug)]
pub struct NamespaceMetadata {
    /// Default access restrictions on this namespace.
    pub default_access_restrictions: AccessRestrictionType,
    /// Default role permissions on this namespace.
    pub default_role_permissions: Option<Vec<RolePermissionType>>,
    /// Default user role permissions on this namespace.
    pub default_user_role_permissions: Option<Vec<RolePermissionType>>,
    /// Whether this namespace is a subset of the full namespace.
    pub is_namespace_subset: Option<bool>,
    /// Original publication time, when the provider supplies one.
    pub namespace_publication_date: Option<DateTime>,
    /// Exact namespace URI without normalization or aliasing.
    pub namespace_uri: String,
    /// Original provider version, when available.
    pub namespace_version: Option<String>,
    /// Static node identifier kinds in this namespace.
    pub static_node_id_types: Option<Vec<IdType>>,
    /// Static numeric identifier ranges.
    pub static_numeric_node_id_range: Option<Vec<NumericRange>>,
    /// Pattern applying to static string node identifiers.
    pub static_string_node_id_pattern: Option<String>,
    /// Original server wire index.
    pub namespace_index: u16,
}

impl AdmittedClone for NamespaceMetadata {
    /// Admit all actual variable fields before their copy factories run.
    fn try_clone(&self, scope: &DecodeScope) -> EncodingResult<Self> {
        Ok(Self {
            default_access_restrictions: self.default_access_restrictions,
            default_role_permissions: self.default_role_permissions.try_clone(scope)?,
            default_user_role_permissions: self.default_user_role_permissions.try_clone(scope)?,
            is_namespace_subset: self.is_namespace_subset,
            namespace_publication_date: self.namespace_publication_date,
            namespace_uri: self.namespace_uri.try_clone(scope)?,
            namespace_version: self.namespace_version.try_clone(scope)?,
            static_node_id_types: self.static_node_id_types.try_clone(scope)?,
            static_numeric_node_id_range: self.static_numeric_node_id_range.try_clone(scope)?,
            static_string_node_id_pattern: self.static_string_node_id_pattern.try_clone(scope)?,
            namespace_index: self.namespace_index,
        })
    }
}

/// An indexed row borrows its key from the intrinsically admitted metadata, without a second copy.
struct NamespaceEntry {
    /// Stable hash of the exact retained URI.
    hash: u64,
    /// Actual field and variable-backing owner.
    metadata: Decoded<NamespaceMetadata>,
}

/// One complete visible snapshot preserves last-provider precedence and exact retained backing.
pub(crate) struct VisibleNamespaces {
    /// Canonical exact-layout bucket storage in the original domain.
    entries: AdmittedTable<NamespaceEntry>,
    /// Inline hash authority with no separately copied string keys.
    hashes: RandomState,
}

impl VisibleNamespaces {
    /// Build the actual visible snapshot before any type-tree read lock is acquired by Browse.
    pub(crate) fn for_user(
        context: &RequestContext,
        managers: &NodeManagersRef,
    ) -> EncodingResult<Self> {
        let mut snapshot = Self {
            entries: AdmittedTable::new(&context.info.allocation_budget),
            hashes: RandomState::new(),
        };
        for manager in managers.iter() {
            for metadata in manager.namespaces_for_user(context)? {
                snapshot.insert(metadata)?;
            }
        }
        Ok(snapshot)
    }

    /// Reject foreign owners before mutation; the last actual provider retains duplicate precedence.
    fn insert(&mut self, metadata: Decoded<NamespaceMetadata>) -> EncodingResult<()> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            metadata.allocation_budget(),
            self.entries.allocation_budget(),
        ) {
            return Err(StatusCode::BadInvalidArgument.into());
        }
        let hash = self.hashes.hash_one(metadata.namespace_uri.as_str());
        if let Some(entry) = self.entries.find_mut(hash, |entry| {
            entry.metadata.namespace_uri == metadata.namespace_uri
        }) {
            let retired = std::mem::replace(&mut entry.metadata, metadata);
            drop(retired);
        } else {
            self.entries.insert_with(
                hash,
                |entry| entry.hash,
                || Ok(NamespaceEntry { hash, metadata }),
            )?;
        }
        Ok(())
    }

    /// Borrow the complete original provider facts by exact URI.
    pub(crate) fn get(&self, namespace: &str) -> Option<&NamespaceMetadata> {
        self.entries
            .find(self.hashes.hash_one(namespace), |entry| {
                entry.metadata.namespace_uri == namespace
            })
            .map(|entry| entry.metadata.as_ref())
    }

    /// Admit the actual temporary reference vector and preserve the previous lexical wire order.
    pub(crate) fn ordered(&self) -> EncodingResult<Decoded<Vec<&NamespaceMetadata>>> {
        let scope = DecodeScope::new(self.entries.allocation_budget());
        let mut rows = scope.vector::<&NamespaceMetadata>(self.entries.len())?;
        rows.extend(self.entries.iter().map(|entry| entry.metadata.as_ref()));
        rows.sort_unstable_by(|left, right| left.namespace_uri.cmp(&right.namespace_uri));
        Ok(scope.finish(rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_runtime::admission::ByteBudget;

    /// Duplicate visible URIs preserve the last provider, original index and variable facts.
    #[test]
    fn visible_namespace_precedence_order_and_backing_retire_in_original_domain(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(64 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut snapshot = VisibleNamespaces {
            entries: AdmittedTable::new(&budget),
            hashes: RandomState::new(),
        };
        for (uri, index, version) in [
            ("urn:z", 2, "original"),
            ("urn:a", 1, "a"),
            ("urn:z", 3, "replacement"),
        ] {
            let value = NamespaceMetadata {
                namespace_uri: uri.into(),
                namespace_index: index,
                namespace_version: Some(version.into()),
                ..Default::default()
            };
            snapshot.insert(Decoded::cloned(&value, DecodeScope::new(&budget))?)?;
        }
        let metadata = snapshot.get("urn:z").ok_or("visible namespace missing")?;
        assert_eq!(metadata.namespace_index, 3);
        assert_eq!(metadata.namespace_version.as_deref(), Some("replacement"));
        let retained = budget.used_bytes();
        let rows = snapshot.ordered()?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].namespace_uri, "urn:a");
        assert_eq!(rows[1].namespace_uri, "urn:z");
        assert!(budget.used_bytes() > retained);
        drop(rows);
        assert_eq!(budget.used_bytes(), retained);
        drop(snapshot);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// A foreign replacement cannot change a healthy visible namespace or release its credit.
    #[test]
    fn visible_namespace_foreign_owner_refusal_preserves_existing_original_facts(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(64 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let foreign = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(64 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let mut snapshot = VisibleNamespaces {
            entries: AdmittedTable::new(&budget),
            hashes: RandomState::new(),
        };
        let value = NamespaceMetadata {
            namespace_uri: "urn:owned".into(),
            namespace_index: 7,
            ..Default::default()
        };
        snapshot.insert(Decoded::cloned(&value, DecodeScope::new(&budget))?)?;
        let retained = budget.used_bytes();
        let error = snapshot
            .insert(Decoded::cloned(&value, DecodeScope::new(&foreign))?)
            .err()
            .ok_or("foreign namespace was accepted")?;
        assert_eq!(error.status(), StatusCode::BadInvalidArgument);
        assert_eq!(
            snapshot.get("urn:owned").map(|value| value.namespace_index),
            Some(7)
        );
        assert_eq!(budget.used_bytes(), retained);
        assert_eq!(
            foreign.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        drop(snapshot);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
