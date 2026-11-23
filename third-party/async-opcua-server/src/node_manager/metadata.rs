//! External metadata requests and returned facts retain their actual original-domain owners.

use crate::node_manager::DynNodeManager;
use ng_gateway_runtime::admission::ByteBudget;
use opcua_nodes::{address_space::AddressSpace, DefaultTypeTree, NodeType};
use opcua_types::{
    admission::{cloning::AdmittedClone, DecodeScope, Decoded},
    BrowseDescriptionResultMask, EncodingResult, ExpandedNodeId, LocalizedText, NodeClass, NodeId,
    QualifiedName, ReferenceTypeId, StatusCode,
};

/// Complete facts required to construct a reference to a node owned by another manager.
#[derive(Debug)]
pub struct NodeMetadata {
    /// Exact node identity.
    pub node_id: ExpandedNodeId,
    /// Original type definition, when requested and available.
    pub type_definition: ExpandedNodeId,
    /// Original qualified browse name.
    pub browse_name: QualifiedName,
    /// Original localized display name.
    pub display_name: LocalizedText,
    /// Native node class.
    pub node_class: NodeClass,
}

impl NodeMetadata {
    /// Project actual resident facts, admitting copied backing before every field factory.
    pub(crate) fn from_node(
        address_space: &AddressSpace,
        type_tree: &DefaultTypeTree,
        target_node: &NodeType,
        result_mask: BrowseDescriptionResultMask,
        scope: DecodeScope,
    ) -> EncodingResult<Decoded<Self>> {
        let node = target_node.as_node();
        let node_id = node.node_id().try_clone(&scope)?;
        let type_definition =
            if result_mask.contains(BrowseDescriptionResultMask::RESULT_MASK_TYPE_DEFINITION) {
                match node.node_class() {
                    NodeClass::Object | NodeClass::Variable => {
                        let reference_type = NodeId::from(ReferenceTypeId::HasTypeDefinition);
                        let mut definitions = address_space.reference_graph().find_references(
                            node.node_id(),
                            Some((&reference_type, false)),
                            type_tree,
                            opcua_types::BrowseDirection::Forward,
                        );
                        match definitions.next() {
                            Some(reference) => {
                                ExpandedNodeId::new(reference.target_node.try_clone(&scope)?)
                            }
                            None => ExpandedNodeId::null(),
                        }
                    }
                    _ => ExpandedNodeId::null(),
                }
            } else {
                ExpandedNodeId::null()
            };
        let browse_name =
            if result_mask.contains(BrowseDescriptionResultMask::RESULT_MASK_BROWSE_NAME) {
                node.browse_name().try_clone(&scope)?
            } else {
                QualifiedName::null()
            };
        let display_name =
            if result_mask.contains(BrowseDescriptionResultMask::RESULT_MASK_DISPLAY_NAME) {
                node.display_name().try_clone(&scope)?
            } else {
                LocalizedText::null()
            };
        Ok(scope.finish(Self {
            node_id: ExpandedNodeId::new(node_id),
            type_definition,
            browse_name,
            display_name,
            node_class: node.node_class(),
        }))
    }
}

impl AdmittedClone for NodeMetadata {
    /// Copy every actual variable field only after admission into the caller's existing scope.
    fn try_clone(&self, scope: &DecodeScope) -> EncodingResult<Self> {
        Ok(Self {
            node_id: self.node_id.try_clone(scope)?,
            type_definition: self.type_definition.try_clone(scope)?,
            browse_name: self.browse_name.try_clone(scope)?,
            display_name: self.display_name.try_clone(scope)?,
            node_class: self.node_class,
        })
    }
}

/// One lookup owns its original admitted input and any accepted metadata until actual transfer.
#[derive(Debug)]
pub struct ExternalReferenceRequest {
    /// The real original lookup identity and its backing credit.
    node_id: Decoded<NodeId>,
    /// Requested metadata projection for this input.
    result_mask: BrowseDescriptionResultMask,
    /// The accepted intrinsic result owner, if a node was found.
    item: Option<Decoded<NodeMetadata>>,
}

impl ExternalReferenceRequest {
    /// Move the already admitted original input without making a second variable copy.
    pub fn new(node_id: Decoded<NodeId>, result_mask: BrowseDescriptionResultMask) -> Self {
        Self {
            node_id,
            result_mask,
            item: None,
        }
    }

    /// Borrow the original lookup identity while retaining its concrete backing.
    pub fn node_id(&self) -> &NodeId {
        self.node_id.as_ref()
    }

    /// Borrow the actual allocation domain supplied by the request's owner.
    pub fn allocation_budget(&self) -> &ByteBudget {
        self.node_id.allocation_budget()
    }

    /// Refuse a foreign owner before changing a previously accepted metadata result.
    pub fn set(&mut self, metadata: Decoded<NodeMetadata>) -> EncodingResult<()> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            metadata.allocation_budget(),
            self.allocation_budget(),
        ) {
            return Err(StatusCode::BadInvalidArgument.into());
        }
        self.item = Some(metadata);
        Ok(())
    }

    /// Fields requested by this actual lookup, independent of other callers' result masks.
    pub fn result_mask(&self) -> BrowseDescriptionResultMask {
        self.result_mask
    }

    /// Transfer the actual returned owner; a missing node remains an explicit absent result.
    pub fn into_inner(self) -> Option<Decoded<NodeMetadata>> {
        self.item
    }
}

/// A concrete borrowed selector preserves the manager association without an allocating view.
pub(crate) struct OwnedMetadataInputs<'input, 'manager> {
    /// Original mutable request storage, owned by the enclosing admitted dispatcher.
    inputs: std::slice::IterMut<'input, ExternalReferenceRequest>,
    /// The exact manager allowed to see each selected identity.
    manager: &'manager DynNodeManager,
}

impl<'input, 'manager> OwnedMetadataInputs<'input, 'manager> {
    /// Bind the real request slice and ownership authority without a predicate closure.
    pub(crate) fn new(
        inputs: &'input mut [ExternalReferenceRequest],
        manager: &'manager DynNodeManager,
    ) -> Self {
        Self {
            inputs: inputs.iter_mut(),
            manager,
        }
    }
}

impl<'input> Iterator for OwnedMetadataInputs<'input, '_> {
    type Item = &'input mut ExternalReferenceRequest;
    /// Never yield another manager's input across the borrowed asynchronous hook.
    fn next(&mut self) -> Option<Self::Item> {
        self.inputs
            .by_ref()
            .find(|input| self.manager.owns_node(input.node_id()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Moving a variable lookup input cannot clone its backing or release its original credit.
    #[test]
    fn metadata_request_moves_original_input_credit_until_actual_retirement(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(32 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let original = NodeId::new(3, "x".repeat(8192));
        let input = Decoded::cloned(&original, DecodeScope::new(&budget))?;
        let retained = budget.used_bytes();
        let request = ExternalReferenceRequest::new(input, BrowseDescriptionResultMask::all());
        assert_eq!(request.node_id(), &original);
        assert_eq!(budget.used_bytes(), retained);
        assert!(retained >= 8192);
        drop(request);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// A foreign replacement leaves the healthy returned owner and its existing facts intact.
    #[test]
    fn metadata_foreign_replacement_preserves_original_result_and_last_owner(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(32 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let foreign = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(32 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let input = DecodeScope::new(&budget).finish(NodeId::new(0, 85_u32));
        let mut request = ExternalReferenceRequest::new(input, BrowseDescriptionResultMask::all());
        let value = NodeMetadata {
            node_id: ExpandedNodeId::new(NodeId::new(0, 85_u32)),
            type_definition: ExpandedNodeId::null(),
            browse_name: QualifiedName::new(0, "healthy"),
            display_name: LocalizedText::new("", "healthy"),
            node_class: NodeClass::Object,
        };
        request.set(Decoded::cloned(&value, DecodeScope::new(&budget))?)?;
        let retained = budget.used_bytes();
        let error = request
            .set(Decoded::cloned(&value, DecodeScope::new(&foreign))?)
            .err()
            .ok_or("foreign metadata replaced the original result")?;
        assert_eq!(error.status(), StatusCode::BadInvalidArgument);
        assert_eq!(
            foreign.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(budget.used_bytes(), retained);
        let result = request.into_inner().ok_or("healthy metadata disappeared")?;
        assert_eq!(result.browse_name, value.browse_name);
        assert_eq!(budget.used_bytes(), retained);
        drop(result);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
