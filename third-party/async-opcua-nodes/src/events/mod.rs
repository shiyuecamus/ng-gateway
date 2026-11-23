#[macro_use]
/// Canonical event representation and namespace-bound field selection.
pub mod event;
mod evaluate;
mod like;
/// Validated event filter and operand definitions.
pub mod validation;

#[cfg(test)]
pub(super) mod test_support {
    use crate::TypeTree;
    use opcua_types::{
        admission::{cloning::AdmittedClone, DecodeScope},
        extension_object::{body::ExtensionBody, DynEncodable, ExtensionObject},
        numeric_range::NumericRange,
        AttributeId, ContentFilterElement, ContextOwned, DecodingOptions, ElementOperand,
        LiteralOperand, NodeId, Operand, SimpleAttributeOperand, UAString, Variant,
    };

    pub(super) fn body<T: DynEncodable + AdmittedClone>(
        tree: &dyn TypeTree,
        prototype: T,
    ) -> ExtensionBody<T> {
        let object = ExtensionObject::build(
            DecodeScope::new(tree.namespaces().allocation_budget()),
            |scope| prototype.try_clone(scope),
        )
        .expect("admitted native event/filter fixture body");
        ExtensionBody::try_from(object).expect("fixture body keeps its concrete native type")
    }

    pub(super) fn literal(tree: &dyn TypeTree, value: impl Into<Variant>) -> Operand {
        Operand::LiteralOperand(body(
            tree,
            LiteralOperand {
                value: value.into(),
            },
        ))
    }

    pub(super) fn element_operand(tree: &dyn TypeTree, index: u32) -> Operand {
        Operand::ElementOperand(body(tree, ElementOperand { index }))
    }

    pub(super) fn attribute(tree: &dyn TypeTree, prototype: SimpleAttributeOperand) -> Operand {
        Operand::SimpleAttributeOperand(body(tree, prototype))
    }

    pub(super) fn simple_attribute(
        tree: &dyn TypeTree,
        type_id: impl Into<NodeId>,
        name: &str,
        attribute_id: AttributeId,
        range: NumericRange,
    ) -> Operand {
        attribute(
            tree,
            SimpleAttributeOperand {
                type_definition_id: type_id.into(),
                browse_path: Some(vec![name.into()]),
                attribute_id: attribute_id as u32,
                index_range: UAString::from(&range),
            },
        )
    }

    pub(super) fn filter_element(
        operator: opcua_types::FilterOperator,
        operands: Vec<Operand>,
    ) -> ContentFilterElement {
        ContentFilterElement {
            filter_operator: operator,
            filter_operands: Some(operands.into_iter().map(ExtensionObject::from).collect()),
        }
    }

    pub(super) fn context(tree: &dyn TypeTree) -> ContextOwned {
        ContextOwned::new_default(tree.namespaces().clone(), DecodingOptions::default())
    }
}
