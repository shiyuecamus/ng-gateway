//! The nodes crate contains core types for generated address spaces.
//!
//! This includes types for each node class, some common enums for references,
//! core event types, and core types for node set import.

/// Native resident nodes, namespace snapshots and atomic graph publication.
pub mod address_space;

use bitflags::bitflags;

/// Concrete node allocation owners and their original Box admission.
pub mod allocation;
/// Event definitions and filtering at their canonical ownership paths.
pub mod events;
/// Fallible NodeSet import values and contracts.
pub mod import;
mod references;
mod type_tree;
mod value_shape;
/// XML NodeSet source loading and its fallible import implementation.
#[cfg(feature = "xml")]
pub mod xml;

pub use base::Base;
pub use data_type::{DataType, DataTypeBuilder};
pub use method::{Method, MethodBuilder};
pub use node::{HasNodeId, Node, NodeBase, NodeType};
pub use object::{Object, ObjectBuilder};
pub use object_type::{ObjectType, ObjectTypeBuilder};
pub use reference_type::{ReferenceType, ReferenceTypeBuilder};
pub use references::{ReferenceRef, References};
pub use type_tree::{
    DefaultTypeTree, TypeProperty, TypePropertyInverseRef, TypeTree, TypeTreeNode,
};
pub use variable::{Variable, VariableBuilder};
pub use variable_type::{VariableType, VariableTypeBuilder};
pub use view::{View, ViewBuilder};

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
/// Direction of a reference in the address space.
pub enum ReferenceDirection {
    /// Reference from the source node to the target.
    Forward,
    /// Reference from the target node to the source.
    Inverse,
}

/// Something a list of nodes can be inserted into. Implemented for
/// AddressSpace in the server crate.
pub trait NodeInsertTarget {
    /// Insert one complete admitted node and its admitted references atomically.
    fn insert(&mut self, item: import::ImportedItem) -> opcua_types::EncodingResult<bool>;
}

// A macro for creating builders. Builders can be used for more conveniently creating objects,
// variables etc.
macro_rules! node_builder_impl {
    ($builder:ident, $node:ident) => {
        use opcua_types::{LocalizedText, NodeId, ReferenceTypeId};
        use $crate::ReferenceDirection;

        /// A staged concrete node and references; construction never mutates an address space.
        pub struct $builder {
            node: $node,
            references:
                opcua_types::admission::buffer::StagedVec<$crate::import::ImportedReference>,
        }

        impl $builder {
            /// Stage complete original-domain properties and an explicit reference count bound.
            pub fn new(
                properties: $crate::Base,
                reference_limit: usize,
            ) -> opcua_types::EncodingResult<Self> {
                let node = <$node>::try_from(properties)?;
                let scope = opcua_types::admission::DecodeScope::new(node.allocation_budget());
                let references =
                    opcua_types::admission::buffer::StagedVec::new(&scope, reference_limit)?;
                Ok(Self { node, references })
            }

            /// Replace the actual admitted description without retaining retired backing credit.
            pub fn description(
                mut self,
                value: opcua_types::admission::Decoded<LocalizedText>,
            ) -> opcua_types::EncodingResult<Self> {
                self.node.set_description(value)?;
                Ok(self)
            }

            /// Admit the row slot before cloning either reference identifier.
            pub fn reference(
                mut self,
                target: &NodeId,
                reference_type: ReferenceTypeId,
                direction: ReferenceDirection,
            ) -> opcua_types::EncodingResult<Self> {
                let budget = self.node.allocation_budget();
                self.references.push_with(|| {
                    let target_scope = opcua_types::admission::DecodeScope::new(budget);
                    let target = target.try_clone(&target_scope)?;
                    let type_scope = opcua_types::admission::DecodeScope::new(budget);
                    let type_id = NodeId::from(reference_type);
                    Ok($crate::import::ImportedReference {
                        target_id: target_scope.finish(target),
                        type_id: type_scope.finish(type_id),
                        is_forward: matches!(direction, ReferenceDirection::Forward),
                    })
                })?;
                Ok(self)
            }

            /// Stage an Organizes relationship to another node.
            pub fn organizes(self, target: &NodeId) -> opcua_types::EncodingResult<Self> {
                self.reference(
                    target,
                    ReferenceTypeId::Organizes,
                    ReferenceDirection::Forward,
                )
            }

            /// Stage an inverse Organizes relationship.
            pub fn organized_by(self, target: &NodeId) -> opcua_types::EncodingResult<Self> {
                self.reference(
                    target,
                    ReferenceTypeId::Organizes,
                    ReferenceDirection::Inverse,
                )
            }
        }

        impl $crate::HasNodeId for $builder {
            fn node_id(&self) -> &NodeId {
                self.node.node_id()
            }
        }

        impl TryFrom<$builder> for $crate::import::ImportedItem {
            type Error = opcua_types::Error;
            fn try_from(builder: $builder) -> opcua_types::EncodingResult<Self> {
                let node = $crate::NodeType::try_from(builder.node)?;
                let references = builder.references.finish()?;
                Ok(Self { node, references })
            }
        }
    };
}

macro_rules! node_builder_impl_generates_event {
    ($builder:ident) => {
        impl $builder {
            /// Stage a GeneratesEvent relationship.
            pub fn generates_event(self, target: &NodeId) -> opcua_types::EncodingResult<Self> {
                self.reference(
                    target,
                    ReferenceTypeId::GeneratesEvent,
                    ReferenceDirection::Forward,
                )
            }
        }
    };
}

macro_rules! node_builder_impl_subtype {
    ($builder:ident) => {
        impl $builder {
            /// Stage an inverse HasSubtype relationship.
            pub fn subtype_of(self, target: &NodeId) -> opcua_types::EncodingResult<Self> {
                self.reference(
                    target,
                    ReferenceTypeId::HasSubtype,
                    ReferenceDirection::Inverse,
                )
            }
            /// Stage a HasSubtype relationship.
            pub fn has_subtype(self, target: &NodeId) -> opcua_types::EncodingResult<Self> {
                self.reference(
                    target,
                    ReferenceTypeId::HasSubtype,
                    ReferenceDirection::Forward,
                )
            }
        }
    };
}

macro_rules! node_builder_impl_component_of {
    ($builder:ident) => {
        impl $builder {
            /// Stage an inverse HasComponent relationship.
            pub fn component_of(self, target: &NodeId) -> opcua_types::EncodingResult<Self> {
                self.reference(
                    target,
                    ReferenceTypeId::HasComponent,
                    ReferenceDirection::Inverse,
                )
            }
            /// Stage a HasComponent relationship.
            pub fn has_component(self, target: &NodeId) -> opcua_types::EncodingResult<Self> {
                self.reference(
                    target,
                    ReferenceTypeId::HasComponent,
                    ReferenceDirection::Forward,
                )
            }
        }
    };
}

macro_rules! node_builder_impl_property_of {
    ($builder:ident) => {
        impl $builder {
            /// Stage an inverse HasProperty relationship.
            pub fn property_of(self, target: &NodeId) -> opcua_types::EncodingResult<Self> {
                self.reference(
                    target,
                    ReferenceTypeId::HasProperty,
                    ReferenceDirection::Inverse,
                )
            }
            /// Stage a HasProperty relationship.
            pub fn has_property(self, target: &NodeId) -> opcua_types::EncodingResult<Self> {
                self.reference(
                    target,
                    ReferenceTypeId::HasProperty,
                    ReferenceDirection::Forward,
                )
            }
        }
    };
}

/// This is a sanity saving macro that implements the NodeBase trait for nodes. It assumes the
/// node has a base: Base
macro_rules! node_base_impl {
    ( $node_struct:ident ) => {
        use crate::NodeType;
        use opcua_types::{NodeClass, WriteMask};

        impl TryFrom<$node_struct> for NodeType {
            type Error = opcua_types::Error;

            fn try_from(value: $node_struct) -> opcua_types::EncodingResult<Self> {
                if !value.is_valid() || value.node_class() != NodeClass::$node_struct {
                    return Err(opcua_types::Error::new(
                        opcua_types::StatusCode::BadNodeAttributesInvalid,
                        "Concrete node properties are incomplete or have a different class",
                    ));
                }
                Ok(Self::$node_struct($crate::allocation::NodeAllocation::new(
                    value,
                )?))
            }
        }

        impl crate::NodeBase for $node_struct {
            fn allocation_budget(&self) -> &ng_gateway_runtime::admission::ByteBudget {
                self.base.allocation_budget()
            }
            fn node_class(&self) -> NodeClass {
                self.base.node_class()
            }

            fn node_id(&self) -> &NodeId {
                self.base.node_id()
            }

            fn browse_name(&self) -> &opcua_types::QualifiedName {
                self.base.browse_name()
            }

            fn display_name(&self) -> &LocalizedText {
                self.base.display_name()
            }

            fn set_display_name(
                &mut self,
                display_name: opcua_types::admission::Decoded<LocalizedText>,
            ) -> opcua_types::EncodingResult<()> {
                self.base.set_display_name(display_name)
            }

            fn description(&self) -> Option<&LocalizedText> {
                self.base.description()
            }

            fn set_description(
                &mut self,
                description: opcua_types::admission::Decoded<LocalizedText>,
            ) -> opcua_types::EncodingResult<()> {
                self.base.set_description(description)
            }

            fn write_mask(&self) -> Option<WriteMask> {
                self.base.write_mask()
            }

            fn set_write_mask(&mut self, write_mask: WriteMask) {
                self.base.set_write_mask(write_mask);
            }

            fn user_write_mask(&self) -> Option<WriteMask> {
                self.base.user_write_mask()
            }

            fn set_user_write_mask(&mut self, user_write_mask: WriteMask) {
                self.base.set_user_write_mask(user_write_mask)
            }
        }
    };
}

mod base;
mod data_type;
// mod generated;
mod method;
mod node;
mod object;
mod object_type;
mod reference_type;
/// Guarded variable state, initialization and atomic value replacement.
pub mod variable;
mod variable_type;
mod view;

bitflags! {
    #[derive(Debug, Clone, Copy, Default)]
    /// Variable access level.
    pub struct AccessLevel: u8 {
        /// Read the current value of the node.
        const CURRENT_READ = 1;
        /// Write the current value of the node.
        const CURRENT_WRITE = 2;
        /// Read historical values of the node.
        const HISTORY_READ = 4;
        /// Write historical values of the node.
        const HISTORY_WRITE = 8;
        /// Allow changing properties that define semantics of the parent node.
        const SEMANTIC_CHANGE = 16;
        /// Write the status code of the current value.
        const STATUS_WRITE = 32;
        /// Write the timestamp of the current value.
        const TIMESTAMP_WRITE = 64;
    }
}

bitflags! {
    #[derive(Debug, Clone, Copy, Default)]
    /// Node event notifier.
    pub struct EventNotifier: u8 {
        /// Allow subscribing to events.
        const SUBSCRIBE_TO_EVENTS = 1;
        /// Allow reading historical events.
        const HISTORY_READ = 4;
        /// Allow writing historical events.
        const HISTORY_WRITE = 8;
    }
}
