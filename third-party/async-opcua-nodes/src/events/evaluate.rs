//! Event evaluation retains each actual source/output owner and computes reachable elements once.

use super::{
    event::Event,
    validation::{
        ParsedContentFilter, ParsedContentFilterElement, ParsedEventFilter, ParsedOperand,
    },
};
use crate::TypeTree;
use opcua_types::{
    admission::Decoded, array::values::Values, Context, EncodingResult, Error, EventFieldList,
    FilterOperator, StatusCode, Variant, VariantScalarTypeId, VariantTypeId,
};
use std::cmp::Ordering;

impl ParsedEventFilter {
    /// Evaluate one event into an actually admitted notification row in original select order.
    pub fn evaluate(
        &self,
        event: &dyn Event,
        client_handle: u32,
        tree: &dyn TypeTree,
        ctx: &Context<'_>,
    ) -> EncodingResult<Option<Decoded<EventFieldList>>> {
        if !tree
            .namespaces()
            .contains_index(event.event_type_id().namespace)
        {
            return Ok(None);
        }
        if !self.data.content_filter.evaluate(event, tree, ctx)? {
            return Ok(None);
        }
        let clauses = self.data.raw.select_clauses.as_deref().unwrap_or_default();
        if clauses.len() != self.data.select_clauses.len() {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Parsed select clause cardinality changed",
            ));
        }
        let scope = ctx.allocation_scope()?;
        let marker = scope.finish(());
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            marker.allocation_budget(),
            tree.namespaces().allocation_budget(),
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Event evaluation belongs to another domain",
            ));
        }
        drop(marker);
        let scope = ctx.allocation_scope()?;
        scope.reserve_array::<Variant>(clauses.len())?;
        let mut fields = Vec::new();
        fields.try_reserve_exact(clauses.len()).map_err(|_| {
            Error::new(
                StatusCode::BadOutOfMemory,
                "Cannot allocate admitted event fields",
            )
        })?;
        if fields.capacity() != clauses.len() {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Event field backing differs from admission",
            ));
        }
        let mut fields = scope.finish(fields);
        for (clause, selector) in clauses.iter().zip(self.data.select_clauses.iter()) {
            let value = if let Some(selector) = selector {
                event.select_field(
                    tree,
                    &clause.type_definition_id,
                    selector.attribute_id,
                    &selector.index_range,
                    clause.browse_path.as_deref().unwrap_or_default(),
                )?
            } else {
                ctx.allocation_scope()?.finish(Variant::Empty)
            };
            fields
                .append(value, |fields, value| fields.push(value))
                .map_err(|status| {
                    Error::new(status, "Cannot transfer the actual event field owner")
                })?;
        }
        Ok(Some(fields.map(|fields| EventFieldList {
            client_handle,
            event_fields: Some(fields),
        })))
    }
}

enum Value<'a> {
    Borrowed(&'a Variant),
    Owned(Decoded<Variant>),
}
impl AsRef<Variant> for Value<'_> {
    fn as_ref(&self) -> &Variant {
        match self {
            Self::Borrowed(value) => value,
            Self::Owned(value) => value.as_ref(),
        }
    }
}

impl ParsedContentFilter {
    /// Evaluate a bounded reachable graph without recursive traversal or repeated subexpressions.
    pub fn evaluate(
        &self,
        event: &dyn Event,
        tree: &dyn TypeTree,
        ctx: &Context<'_>,
    ) -> EncodingResult<bool> {
        if !tree
            .namespaces()
            .preserves_indices_of(&self.data.namespaces)
            || !ctx.namespaces().preserves_indices_of(&self.data.namespaces)
            || !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                self.data.namespaces.allocation_budget(),
                ctx.namespaces().allocation_budget(),
            )
        {
            return Err(Error::new(
                StatusCode::BadInvalidState,
                "Filter namespace meaning changed before evaluation",
            ));
        }
        if self.data.elements.is_empty() {
            return Ok(true);
        }
        let scratch = ctx.allocation_scope()?;
        scratch.reserve_array::<Option<Decoded<Variant>>>(self.data.elements.len())?;
        let mut values = Vec::new();
        values
            .try_reserve_exact(self.data.elements.len())
            .map_err(|_| {
                Error::new(
                    StatusCode::BadOutOfMemory,
                    "Cannot allocate admitted filter evaluation slots",
                )
            })?;
        values.resize_with(self.data.elements.len(), || None);
        if values.capacity() != self.data.elements.len() {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Filter evaluation backing differs from admission",
            ));
        }
        for &index in self.data.postorder.iter() {
            let element = self.data.elements.get(index).ok_or_else(|| {
                Error::new(
                    StatusCode::BadInternalError,
                    "Parsed filter element disappeared",
                )
            })?;
            let value = self.element(element, &values, event, tree, ctx)?;
            let slot = values.get_mut(index).ok_or_else(|| {
                Error::new(
                    StatusCode::BadInternalError,
                    "Filter output slot disappeared",
                )
            })?;
            if slot.is_some() {
                return Err(Error::new(
                    StatusCode::BadInternalError,
                    "Filter dependency order repeats an element",
                ));
            }
            *slot = Some(value);
        }
        let root = values.first().and_then(Option::as_ref).ok_or_else(|| {
            Error::new(
                StatusCode::BadInternalError,
                "Filter root was not evaluated",
            )
        })?;
        Ok(matches!(root.as_ref(), Variant::Boolean(true)))
    }

    fn operand<'a>(
        &'a self,
        operand: &'a ParsedOperand,
        values: &'a [Option<Decoded<Variant>>],
        event: &dyn Event,
        tree: &dyn TypeTree,
    ) -> EncodingResult<Value<'a>> {
        match operand {
            ParsedOperand::ElementOperand(operand) => values
                .get(operand.index as usize)
                .and_then(Option::as_ref)
                .map(|value| Value::Borrowed(value.as_ref()))
                .ok_or_else(|| {
                    Error::new(
                        StatusCode::BadInternalError,
                        "Filter operand was evaluated before its dependency",
                    )
                }),
            ParsedOperand::LiteralOperand(operand) => Ok(Value::Borrowed(&operand.value)),
            ParsedOperand::AttributeOperand(_) => Ok(Value::Borrowed(&Variant::Empty)),
            ParsedOperand::SimpleAttributeOperand(operand) => event
                .select_field(
                    tree,
                    &operand.body.type_definition_id,
                    operand.selector.attribute_id,
                    &operand.selector.index_range,
                    operand.body.browse_path.as_deref().unwrap_or_default(),
                )
                .map(Value::Owned),
        }
    }

    fn element(
        &self,
        element: &ParsedContentFilterElement,
        values: &[Option<Decoded<Variant>>],
        event: &dyn Event,
        tree: &dyn TypeTree,
        ctx: &Context<'_>,
    ) -> EncodingResult<Decoded<Variant>> {
        let operand = |index| -> EncodingResult<Value<'_>> {
            let operand = element.operands.get(index).ok_or_else(|| {
                Error::new(
                    StatusCode::BadInternalError,
                    "Validated filter operand count changed",
                )
            })?;
            self.operand(operand, values, event, tree)
        };
        let fixed = |value| ctx.allocation_scope().map(|scope| scope.finish(value));
        if matches!(
            element.operator,
            FilterOperator::InView | FilterOperator::RelatedTo
        ) {
            return fixed(Variant::Empty);
        }
        let lhs = operand(0)?;
        let lhs = lhs.as_ref();
        if element.operator == FilterOperator::IsNull {
            return fixed(Variant::Boolean(matches!(lhs, Variant::Empty)));
        }
        if element.operator == FilterOperator::Not {
            return fixed(
                boolean(lhs, ctx)?.map_or(Variant::Empty, |value| Variant::Boolean(!value)),
            );
        }
        if element.operator == FilterOperator::OfType {
            if matches!(lhs, Variant::Empty) {
                return fixed(Variant::Empty);
            }
            let value = converted(lhs, VariantScalarTypeId::NodeId, ctx)?;
            return fixed(match value.as_ref() {
                Variant::NodeId(id) => {
                    Variant::Boolean(tree.is_subtype_of(event.event_type_id(), id))
                }
                _ => Variant::Boolean(false),
            });
        }
        let rhs = operand(1)?;
        let rhs = rhs.as_ref();
        if matches!(element.operator, FilterOperator::And | FilterOperator::Or) {
            let lhs = boolean(lhs, ctx)?;
            let rhs = boolean(rhs, ctx)?;
            let result = match (element.operator, lhs, rhs) {
                (FilterOperator::And, Some(false), _) | (FilterOperator::And, _, Some(false)) => {
                    Some(false)
                }
                (FilterOperator::And, Some(true), Some(true)) => Some(true),
                (FilterOperator::Or, Some(true), _) | (FilterOperator::Or, _, Some(true)) => {
                    Some(true)
                }
                (FilterOperator::Or, Some(false), Some(false)) => Some(false),
                _ => None,
            };
            return fixed(result.map_or(Variant::Empty, Variant::Boolean));
        }
        if matches!(lhs, Variant::Empty)
            || (element.operator != FilterOperator::InList && matches!(rhs, Variant::Empty))
        {
            return fixed(Variant::Empty);
        }
        match element.operator {
            FilterOperator::Equals => fixed(Variant::Boolean(equal(lhs, rhs, ctx)?)),
            FilterOperator::GreaterThan
            | FilterOperator::LessThan
            | FilterOperator::GreaterThanOrEqual
            | FilterOperator::LessThanOrEqual => {
                let ordering = compare(lhs, rhs, ctx)?;
                let accepted = match element.operator {
                    FilterOperator::GreaterThan => ordering == Some(Ordering::Greater),
                    FilterOperator::LessThan => ordering == Some(Ordering::Less),
                    FilterOperator::GreaterThanOrEqual => {
                        matches!(ordering, Some(Ordering::Greater | Ordering::Equal))
                    }
                    FilterOperator::LessThanOrEqual => {
                        matches!(ordering, Some(Ordering::Less | Ordering::Equal))
                    }
                    _ => false,
                };
                fixed(Variant::Boolean(accepted))
            }
            FilterOperator::Between => {
                let upper = operand(2)?;
                if matches!(upper.as_ref(), Variant::Empty) {
                    return fixed(Variant::Empty);
                }
                let lower = compare(lhs, rhs, ctx)?;
                let upper = compare(lhs, upper.as_ref(), ctx)?;
                fixed(Variant::Boolean(
                    matches!(lower, Some(Ordering::Greater | Ordering::Equal))
                        && matches!(upper, Some(Ordering::Less | Ordering::Equal)),
                ))
            }
            FilterOperator::InList => {
                let mut missing = false;
                for input in element.operands.iter().skip(1) {
                    let value = self.operand(input, values, event, tree)?;
                    if matches!(value.as_ref(), Variant::Empty) {
                        missing = true;
                        continue;
                    }
                    if equal(lhs, value.as_ref(), ctx)? {
                        return fixed(Variant::Boolean(true));
                    }
                }
                fixed(if missing {
                    Variant::Empty
                } else {
                    Variant::Boolean(false)
                })
            }
            FilterOperator::Like => {
                let lhs = converted(lhs, VariantScalarTypeId::String, ctx)?;
                let rhs = converted(rhs, VariantScalarTypeId::String, ctx)?;
                let result = match (lhs.as_ref(), rhs.as_ref()) {
                    (Variant::String(lhs), Variant::String(rhs)) => {
                        super::like::matches(lhs.as_ref(), rhs.as_ref(), ctx)?
                    }
                    _ => false,
                };
                fixed(Variant::Boolean(result))
            }
            FilterOperator::Cast => {
                let target = match rhs {
                    Variant::NodeId(id) => VariantTypeId::try_from(id.as_ref()).ok(),
                    Variant::ExpandedNodeId(id)
                        if id.server_index == 0 && id.namespace_uri.is_empty() =>
                    {
                        VariantTypeId::try_from(&id.node_id).ok()
                    }
                    _ => None,
                };
                match target {
                    Some(VariantTypeId::Scalar(target)) => {
                        Decoded::<Variant>::cast_scalar(lhs, target, ctx)
                    }
                    _ => fixed(Variant::Empty),
                }
            }
            FilterOperator::BitwiseAnd | FilterOperator::BitwiseOr => {
                let (lhs, rhs) = coerce(lhs, rhs, ctx)?;
                fixed(bitwise(lhs.as_ref(), rhs.as_ref(), element.operator))
            }
            _ => fixed(Variant::Empty),
        }
    }
}

fn converted<'a>(
    value: &'a Variant,
    target: VariantScalarTypeId,
    ctx: &Context<'_>,
) -> EncodingResult<Value<'a>> {
    if value.type_id() == VariantTypeId::Scalar(target) {
        return Ok(Value::Borrowed(value));
    }
    Decoded::<Variant>::convert_scalar(value, target, ctx).map(Value::Owned)
}

fn boolean(value: &Variant, ctx: &Context<'_>) -> EncodingResult<Option<bool>> {
    let value = converted(value, VariantScalarTypeId::Boolean, ctx)?;
    Ok(match value.as_ref() {
        Variant::Boolean(value) => Some(*value),
        _ => None,
    })
}

fn coerce<'a>(
    lhs: &'a Variant,
    rhs: &'a Variant,
    ctx: &Context<'_>,
) -> EncodingResult<(Value<'a>, Value<'a>)> {
    if lhs.type_id() == rhs.type_id() {
        return Ok((Value::Borrowed(lhs), Value::Borrowed(rhs)));
    }
    let target = if lhs.type_id().precedence() < rhs.type_id().precedence() {
        lhs.type_id()
    } else {
        rhs.type_id()
    };
    let VariantTypeId::Scalar(target) = target else {
        return Ok((Value::Borrowed(lhs), Value::Borrowed(rhs)));
    };
    Ok((converted(lhs, target, ctx)?, converted(rhs, target, ctx)?))
}

fn equal(lhs: &Variant, rhs: &Variant, ctx: &Context<'_>) -> EncodingResult<bool> {
    let (lhs, rhs) = coerce(lhs, rhs, ctx)?;
    Ok(match (lhs.as_ref(), rhs.as_ref()) {
        (Variant::String(lhs), Variant::String(rhs)) => lhs.as_ref() == rhs.as_ref(),
        (Variant::ByteString(lhs), Variant::ByteString(rhs)) => lhs.as_ref() == rhs.as_ref(),
        (Variant::Array(lhs), Variant::Array(rhs)) => {
            if lhs.dimensions() != rhs.dimensions() {
                false
            } else {
                match (lhs.values(), rhs.values()) {
                    (Values::String(lhs), Values::String(rhs)) => {
                        lhs.len() == rhs.len()
                            && lhs
                                .iter()
                                .zip(rhs)
                                .all(|(lhs, rhs)| lhs.as_ref() == rhs.as_ref())
                    }
                    (Values::ByteString(lhs), Values::ByteString(rhs)) => {
                        lhs.len() == rhs.len()
                            && lhs
                                .iter()
                                .zip(rhs)
                                .all(|(lhs, rhs)| lhs.as_ref() == rhs.as_ref())
                    }
                    (lhs, rhs) => lhs == rhs,
                }
            }
        }
        (Variant::Empty, _) | (_, Variant::Empty) => false,
        (lhs, rhs) => lhs == rhs,
    })
}

fn compare(lhs: &Variant, rhs: &Variant, ctx: &Context<'_>) -> EncodingResult<Option<Ordering>> {
    let (lhs, rhs) = coerce(lhs, rhs, ctx)?;
    Ok(match (lhs.as_ref(), rhs.as_ref()) {
        (Variant::SByte(lhs), Variant::SByte(rhs)) => Some(lhs.cmp(rhs)),
        (Variant::Byte(lhs), Variant::Byte(rhs)) => Some(lhs.cmp(rhs)),
        (Variant::Int16(lhs), Variant::Int16(rhs)) => Some(lhs.cmp(rhs)),
        (Variant::UInt16(lhs), Variant::UInt16(rhs)) => Some(lhs.cmp(rhs)),
        (Variant::Int32(lhs), Variant::Int32(rhs)) => Some(lhs.cmp(rhs)),
        (Variant::UInt32(lhs), Variant::UInt32(rhs)) => Some(lhs.cmp(rhs)),
        (Variant::Int64(lhs), Variant::Int64(rhs)) => Some(lhs.cmp(rhs)),
        (Variant::UInt64(lhs), Variant::UInt64(rhs)) => Some(lhs.cmp(rhs)),
        (Variant::Float(lhs), Variant::Float(rhs)) => lhs.partial_cmp(rhs),
        (Variant::Double(lhs), Variant::Double(rhs)) => lhs.partial_cmp(rhs),
        (Variant::DateTime(lhs), Variant::DateTime(rhs)) => lhs.partial_cmp(rhs),
        _ => None,
    })
}

fn bitwise(lhs: &Variant, rhs: &Variant, operator: FilterOperator) -> Variant {
    let and = operator == FilterOperator::BitwiseAnd;
    match (lhs, rhs) {
        (Variant::SByte(lhs), Variant::SByte(rhs)) => {
            Variant::SByte(if and { lhs & rhs } else { lhs | rhs })
        }
        (Variant::Byte(lhs), Variant::Byte(rhs)) => {
            Variant::Byte(if and { lhs & rhs } else { lhs | rhs })
        }
        (Variant::Int16(lhs), Variant::Int16(rhs)) => {
            Variant::Int16(if and { lhs & rhs } else { lhs | rhs })
        }
        (Variant::UInt16(lhs), Variant::UInt16(rhs)) => {
            Variant::UInt16(if and { lhs & rhs } else { lhs | rhs })
        }
        (Variant::Int32(lhs), Variant::Int32(rhs)) => {
            Variant::Int32(if and { lhs & rhs } else { lhs | rhs })
        }
        (Variant::UInt32(lhs), Variant::UInt32(rhs)) => {
            Variant::UInt32(if and { lhs & rhs } else { lhs | rhs })
        }
        (Variant::Int64(lhs), Variant::Int64(rhs)) => {
            Variant::Int64(if and { lhs & rhs } else { lhs | rhs })
        }
        (Variant::UInt64(lhs), Variant::UInt64(rhs)) => {
            Variant::UInt64(if and { lhs & rhs } else { lhs | rhs })
        }
        _ => Variant::Empty,
    }
}

#[cfg(test)]
mod tests {
    use opcua_types::numeric_range::NumericRange;

    use crate::events::event::{BaseEventType, Event};
    use crate::{
        events::{
            test_support::{context, element_operand, literal, simple_attribute},
            validation::ParsedContentFilter,
        },
        DefaultTypeTree,
    };

    use opcua_types::{
        AttributeId, ByteString, ContentFilter, ContentFilterElement, DateTime, FilterOperator,
        LocalizedText, NodeClass, NodeId, ObjectTypeId, Operand, StatusCode,
    };

    #[test]
    fn like_pattern_tests() -> Result<(), Box<dyn std::error::Error>> {
        let owner = opcua_types::ContextOwned::new_default(
            opcua_types::namespaces::NamespaceMap::try_default()
                .expect("test namespace root admission"),
            opcua_types::DecodingOptions::default(),
        );
        let ctx = owner.context();
        for (pattern, matching, rejected) in [
            ("", "", "x"),
            ("^$", "^$", "x"),
            ("%", "anything", ""),
            ("[%]", "%", "x"),
            ("[_]", "_", "x"),
            (r"[\]]", "]", "x"),
            ("[$().+*?]", "$", "a"),
            ("_", "水", "水二"),
            ("[a-z]", "c", "C"),
            ("[abc]", "b", "d"),
            (r"\[\]", "[]", "x"),
            ("[^0-9]", "x", "5"),
        ] {
            assert!(
                crate::events::like::matches(matching, pattern, &ctx)?,
                "pattern={pattern}"
            );
            if pattern != "%" {
                assert!(
                    !crate::events::like::matches(rejected, pattern, &ctx)?,
                    "pattern={pattern}"
                );
            }
        }
        for text in ["That is fine", "This is fine", "That as one"] {
            assert!(crate::events::like::matches(text, "Th[ia][ts]%", &ctx)?);
        }
        assert!(!crate::events::like::matches(
            "Then at any",
            "Th[ia][ts]%",
            &ctx
        )?);
        for text in ["entail", "green", "content"] {
            assert!(crate::events::like::matches(text, "%en%", &ctx)?);
        }
        for number in ['1', '3', '4', '5', '6', '8'] {
            assert!(crate::events::like::matches(
                &format!("abc{number}"),
                "abc[13-68]",
                &ctx
            )?);
        }
        for number in ['2', '7'] {
            assert!(!crate::events::like::matches(
                &format!("abc{number}"),
                "abc[13-68]",
                &ctx
            )?);
        }
        for number in ['1', '3', '4', '5'] {
            assert!(!crate::events::like::matches(
                &format!("ABC{number}"),
                "ABC[^13-5]",
                &ctx
            )?);
        }
        assert!(crate::events::like::matches("ABC2", "ABC[^13-5]", &ctx)?);
        Ok(())
    }

    #[derive(opcua_macros::Event)]
    #[opcua(identifier = "i=123", namespace = "my:namespace:uri",nodes=crate)]
    struct TestEvent {
        base: BaseEventType,

        field: i32,
    }

    impl TestEvent {
        pub(super) fn new(
            type_id: impl Into<NodeId>,
            event_id: ByteString,
            message: impl Into<LocalizedText>,
            time: DateTime,
            field: i32,
        ) -> Self {
            Self {
                base: BaseEventType::new(type_id, event_id, message, time),
                field,
            }
        }
    }

    fn type_tree() -> DefaultTypeTree {
        let mut namespaces = opcua_types::namespaces::NamespaceMap::try_default()
            .expect("test namespace root admission");
        namespaces
            .add_namespace("my:namespace:uri")
            .expect("valid event filter namespace fixture");
        let mut type_tree = DefaultTypeTree::new(namespaces);

        let event_type_id = NodeId::new(1, 123);
        type_tree.add_type_node(
            &event_type_id,
            &ObjectTypeId::BaseEventType.into(),
            NodeClass::ObjectType,
        );
        type_tree.add_type_property(
            &NodeId::new(1, "field"),
            &event_type_id,
            &[&"Field".into()],
            NodeClass::Variable,
        );

        type_tree
    }

    fn filter(
        elements: Vec<ContentFilterElement>,
        type_tree: &DefaultTypeTree,
    ) -> ParsedContentFilter {
        let prototype = ContentFilter {
            elements: Some(elements),
        };
        let (_, filter) = ParsedContentFilter::parse(
            &prototype,
            type_tree,
            false,
            &[FilterOperator::InView, FilterOperator::RelatedTo],
        )
        .expect("admitted native filter fixture");
        filter.expect("valid native filter fixture")
    }

    fn filter_elem(operands: &[Operand], op: FilterOperator) -> ContentFilterElement {
        ContentFilterElement {
            filter_operator: op,
            filter_operands: Some(operands.iter().map(|o| o.into()).collect()),
        }
    }

    fn event(field: i32) -> TestEvent {
        TestEvent::new(
            NodeId::new(1, 123),
            ByteString::null(),
            "message",
            DateTime::now(),
            field,
        )
    }

    #[test]
    fn test_equality_filter() {
        let type_tree = type_tree();
        let encoding = context(&type_tree);
        let f = filter(
            vec![filter_elem(
                &[literal(&type_tree, 10), literal(&type_tree, 9)],
                FilterOperator::Equals,
            )],
            &type_tree,
        );
        let event = event(2);
        assert!(!f
            .evaluate(&event as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
        let f = filter(
            vec![filter_elem(
                &[
                    literal(&type_tree, 2),
                    simple_attribute(
                        &type_tree,
                        ObjectTypeId::BaseEventType,
                        "Field",
                        AttributeId::Value,
                        NumericRange::default(),
                    ),
                ],
                FilterOperator::Equals,
            )],
            &type_tree,
        );
        assert!(f
            .evaluate(&event as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
    }

    #[test]
    fn test_lt_filter() {
        let type_tree = type_tree();
        let encoding = context(&type_tree);
        let f = filter(
            vec![filter_elem(
                &[literal(&type_tree, 10), literal(&type_tree, 9)],
                FilterOperator::LessThan,
            )],
            &type_tree,
        );
        let event = event(2);
        assert!(!f
            .evaluate(&event as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
        let f = filter(
            vec![filter_elem(
                &[
                    literal(&type_tree, 1),
                    simple_attribute(
                        &type_tree,
                        ObjectTypeId::BaseEventType,
                        "Field",
                        AttributeId::Value,
                        NumericRange::default(),
                    ),
                ],
                FilterOperator::LessThan,
            )],
            &type_tree,
        );
        assert!(f
            .evaluate(&event as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
        let f = filter(
            vec![filter_elem(
                &[
                    literal(&type_tree, 2),
                    simple_attribute(
                        &type_tree,
                        ObjectTypeId::BaseEventType,
                        "Field",
                        AttributeId::Value,
                        NumericRange::default(),
                    ),
                ],
                FilterOperator::LessThan,
            )],
            &type_tree,
        );
        assert!(!f
            .evaluate(&event as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
    }

    #[test]
    fn test_lte_filter() {
        let type_tree = type_tree();
        let encoding = context(&type_tree);
        let f = filter(
            vec![filter_elem(
                &[literal(&type_tree, 10), literal(&type_tree, 9)],
                FilterOperator::LessThanOrEqual,
            )],
            &type_tree,
        );
        let event = event(2);
        assert!(!f
            .evaluate(&event as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
        let f = filter(
            vec![filter_elem(
                &[
                    literal(&type_tree, 1),
                    simple_attribute(
                        &type_tree,
                        ObjectTypeId::BaseEventType,
                        "Field",
                        AttributeId::Value,
                        NumericRange::default(),
                    ),
                ],
                FilterOperator::LessThanOrEqual,
            )],
            &type_tree,
        );
        assert!(f
            .evaluate(&event as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
        let f = filter(
            vec![filter_elem(
                &[
                    literal(&type_tree, 2),
                    simple_attribute(
                        &type_tree,
                        ObjectTypeId::BaseEventType,
                        "Field",
                        AttributeId::Value,
                        NumericRange::default(),
                    ),
                ],
                FilterOperator::LessThanOrEqual,
            )],
            &type_tree,
        );
        assert!(f
            .evaluate(&event as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
    }

    #[test]
    fn test_gt_filter() {
        let type_tree = type_tree();
        let encoding = context(&type_tree);
        let f = filter(
            vec![filter_elem(
                &[literal(&type_tree, 10), literal(&type_tree, 9)],
                FilterOperator::GreaterThan,
            )],
            &type_tree,
        );
        let event = event(2);
        assert!(f
            .evaluate(&event as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
        let f = filter(
            vec![filter_elem(
                &[
                    literal(&type_tree, 3),
                    simple_attribute(
                        &type_tree,
                        ObjectTypeId::BaseEventType,
                        "Field",
                        AttributeId::Value,
                        NumericRange::default(),
                    ),
                ],
                FilterOperator::GreaterThan,
            )],
            &type_tree,
        );
        assert!(f
            .evaluate(&event as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
        let f = filter(
            vec![filter_elem(
                &[
                    literal(&type_tree, 2),
                    simple_attribute(
                        &type_tree,
                        ObjectTypeId::BaseEventType,
                        "Field",
                        AttributeId::Value,
                        NumericRange::default(),
                    ),
                ],
                FilterOperator::GreaterThan,
            )],
            &type_tree,
        );
        assert!(!f
            .evaluate(&event as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
    }

    #[test]
    fn test_gte_filter() {
        let type_tree = type_tree();
        let encoding = context(&type_tree);
        let f = filter(
            vec![filter_elem(
                &[literal(&type_tree, 10), literal(&type_tree, 9)],
                FilterOperator::GreaterThanOrEqual,
            )],
            &type_tree,
        );
        let event = event(2);
        assert!(f
            .evaluate(&event as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
        let f = filter(
            vec![filter_elem(
                &[
                    literal(&type_tree, 3),
                    simple_attribute(
                        &type_tree,
                        ObjectTypeId::BaseEventType,
                        "Field",
                        AttributeId::Value,
                        NumericRange::default(),
                    ),
                ],
                FilterOperator::GreaterThanOrEqual,
            )],
            &type_tree,
        );
        assert!(f
            .evaluate(&event as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
        let f = filter(
            vec![filter_elem(
                &[
                    literal(&type_tree, 2),
                    simple_attribute(
                        &type_tree,
                        ObjectTypeId::BaseEventType,
                        "Field",
                        AttributeId::Value,
                        NumericRange::default(),
                    ),
                ],
                FilterOperator::GreaterThanOrEqual,
            )],
            &type_tree,
        );
        assert!(f
            .evaluate(&event as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
    }

    #[test]
    fn test_not_filter() {
        let type_tree = type_tree();
        let encoding = context(&type_tree);
        let f = filter(
            vec![filter_elem(
                &[literal(&type_tree, false)],
                FilterOperator::Not,
            )],
            &type_tree,
        );
        let evt = event(2);
        assert!(f
            .evaluate(&evt as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));

        let f = filter(
            vec![
                filter_elem(&[element_operand(&type_tree, 1)], FilterOperator::Not),
                filter_elem(
                    &[
                        simple_attribute(
                            &type_tree,
                            ObjectTypeId::BaseEventType,
                            "Field",
                            AttributeId::Value,
                            NumericRange::default(),
                        ),
                        literal(&type_tree, 3),
                    ],
                    FilterOperator::Equals,
                ),
            ],
            &type_tree,
        );
        assert!(f
            .evaluate(&evt as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
        let evt = event(3);
        assert!(!f
            .evaluate(&evt as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
    }

    #[test]
    fn test_between_filter() {
        let type_tree = type_tree();
        let encoding = context(&type_tree);
        let f = filter(
            vec![filter_elem(
                &[
                    literal(&type_tree, 9),
                    literal(&type_tree, 8),
                    literal(&type_tree, 10),
                ],
                FilterOperator::Between,
            )],
            &type_tree,
        );
        let evt = event(2);
        assert!(f
            .evaluate(&evt as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
        let f = filter(
            vec![filter_elem(
                &[
                    simple_attribute(
                        &type_tree,
                        ObjectTypeId::BaseEventType,
                        "Field",
                        AttributeId::Value,
                        NumericRange::default(),
                    ),
                    literal(&type_tree, 8),
                    literal(&type_tree, 10),
                ],
                FilterOperator::Between,
            )],
            &type_tree,
        );
        assert!(!f
            .evaluate(&evt as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
        let evt = event(9);
        assert!(f
            .evaluate(&evt as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
        let evt = event(10);
        assert!(f
            .evaluate(&evt as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
        let evt = event(8);
        assert!(f
            .evaluate(&evt as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
        let evt = event(11);
        assert!(!f
            .evaluate(&evt as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
    }

    #[test]
    fn test_and_filter() {
        let type_tree = type_tree();
        let encoding = context(&type_tree);
        let f = filter(
            vec![filter_elem(
                &[literal(&type_tree, true), literal(&type_tree, false)],
                FilterOperator::And,
            )],
            &type_tree,
        );
        let evt = event(2);
        assert!(!f
            .evaluate(&evt as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
        let f = filter(
            vec![
                filter_elem(
                    &[
                        element_operand(&type_tree, 1),
                        element_operand(&type_tree, 2),
                    ],
                    FilterOperator::And,
                ),
                filter_elem(
                    &[
                        simple_attribute(
                            &type_tree,
                            ObjectTypeId::BaseEventType,
                            "Field",
                            AttributeId::Value,
                            NumericRange::default(),
                        ),
                        literal(&type_tree, 3),
                    ],
                    FilterOperator::Equals,
                ),
                filter_elem(
                    &[literal(&type_tree, 3), literal(&type_tree, 3)],
                    FilterOperator::Equals,
                ),
            ],
            &type_tree,
        );

        assert!(!f
            .evaluate(&evt as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
        let evt = event(3);
        assert!(f
            .evaluate(&evt as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
    }

    #[test]
    fn test_or_filter() {
        let type_tree = type_tree();
        let encoding = context(&type_tree);
        let f = filter(
            vec![filter_elem(
                &[literal(&type_tree, true), literal(&type_tree, false)],
                FilterOperator::Or,
            )],
            &type_tree,
        );
        let evt = event(2);
        assert!(f
            .evaluate(&evt as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
        let f = filter(
            vec![
                filter_elem(
                    &[
                        element_operand(&type_tree, 1),
                        element_operand(&type_tree, 2),
                    ],
                    FilterOperator::Or,
                ),
                filter_elem(
                    &[
                        simple_attribute(
                            &type_tree,
                            ObjectTypeId::BaseEventType,
                            "Field",
                            AttributeId::Value,
                            NumericRange::default(),
                        ),
                        literal(&type_tree, 3),
                    ],
                    FilterOperator::Equals,
                ),
                filter_elem(
                    &[literal(&type_tree, 3), literal(&type_tree, 2)],
                    FilterOperator::Equals,
                ),
            ],
            &type_tree,
        );

        assert!(!f
            .evaluate(&evt as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
        let evt = event(3);
        assert!(f
            .evaluate(&evt as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
    }

    #[test]
    fn test_in_list() {
        let type_tree = type_tree();
        let encoding = context(&type_tree);
        let f = filter(
            vec![filter_elem(
                &[
                    literal(&type_tree, 1),
                    literal(&type_tree, 2),
                    literal(&type_tree, 3),
                    literal(&type_tree, 1),
                ],
                FilterOperator::InList,
            )],
            &type_tree,
        );
        let evt = event(2);
        assert!(f
            .evaluate(&evt as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
        let f = filter(
            vec![filter_elem(
                &[
                    simple_attribute(
                        &type_tree,
                        ObjectTypeId::BaseEventType,
                        "Field",
                        AttributeId::Value,
                        NumericRange::default(),
                    ),
                    literal(&type_tree, 1),
                    literal(&type_tree, 2),
                    literal(&type_tree, 3),
                ],
                FilterOperator::InList,
            )],
            &type_tree,
        );
        assert!(f
            .evaluate(&evt as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
        let evt = event(4);
        assert!(!f
            .evaluate(&evt as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
    }

    #[test]
    fn test_of_type() {
        let type_tree = type_tree();
        let encoding = context(&type_tree);
        let f = filter(
            vec![filter_elem(
                &[literal(&type_tree, NodeId::new(1, 123))],
                FilterOperator::OfType,
            )],
            &type_tree,
        );
        let evt = event(2);
        assert!(f
            .evaluate(&evt as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));

        // Test a non-match as well...
        let f = filter(
            vec![filter_elem(
                &[literal(&type_tree, NodeId::new(1, 456))],
                FilterOperator::OfType,
            )],
            &type_tree,
        );
        let evt = event(2);
        assert!(!f
            .evaluate(&evt as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));

        // And with the super-type
        let f = filter(
            vec![filter_elem(
                &[literal(
                    &type_tree,
                    NodeId::from(ObjectTypeId::BaseEventType),
                )],
                FilterOperator::OfType,
            )],
            &type_tree,
        );
        let evt = event(2);
        assert!(f
            .evaluate(&evt as &dyn Event, &type_tree, &encoding.context())
            .expect("admitted native filter evaluation"));
    }
    struct CountedEvent {
        base: BaseEventType,
        reads: std::sync::atomic::AtomicUsize,
    }

    impl opcua_types::event_field::EventField for CountedEvent {
        fn select_value(
            &self,
            namespaces: &opcua_types::namespaces::NamespaceMap,
            attribute: AttributeId,
            range: &NumericRange,
            path: &[opcua_types::QualifiedName],
        ) -> opcua_types::EncodingResult<opcua_types::admission::Decoded<opcua_types::Variant>>
        {
            if attribute == AttributeId::Value
                && path.len() == 1
                && path[0].namespace_index == 0
                && path[0].name.as_ref() == "Field"
            {
                self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Ok(opcua_types::admission::DecodeScope::new(
                    namespaces.allocation_budget(),
                )
                .finish(opcua_types::Variant::Int32(10)));
            }
            opcua_types::event_field::EventField::select_value(
                &self.base, namespaces, attribute, range, path,
            )
        }
    }

    impl Event for CountedEvent {
        fn time(&self) -> &DateTime {
            &self.base.time
        }
        fn event_type_id(&self) -> &NodeId {
            &self.base.event_type
        }
    }

    fn counted_event() -> CountedEvent {
        CountedEvent {
            base: BaseEventType::new(
                NodeId::new(1, 123),
                ByteString::null(),
                "event",
                DateTime::now(),
            ),
            reads: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    #[test]
    fn shared_filter_dependency_is_evaluated_once_and_quota_refusal_precedes_field_factory(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tree = type_tree();
        let encoding = context(&tree);
        let filter = filter(
            vec![
                filter_elem(
                    &[element_operand(&tree, 1), element_operand(&tree, 1)],
                    FilterOperator::And,
                ),
                filter_elem(
                    &[
                        simple_attribute(
                            &tree,
                            ObjectTypeId::BaseEventType,
                            "Field",
                            AttributeId::Value,
                            NumericRange::default(),
                        ),
                        literal(&tree, 10i32),
                    ],
                    FilterOperator::Equals,
                ),
            ],
            &tree,
        );
        let event = counted_event();
        let budget = encoding.allocation_budget();
        let baseline = budget.used_bytes();
        let mut pressure = ng_gateway_runtime::admission::ByteLease::new(budget.clone());
        assert!(pressure.grow(budget.limit() - baseline));
        let result = filter.evaluate(&event, &tree, &encoding.context());
        assert!(
            matches!(result, Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(event.reads.load(std::sync::atomic::Ordering::SeqCst), 0);
        drop(pressure);
        assert!(filter.evaluate(&event, &tree, &encoding.context())?);
        assert_eq!(event.reads.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn invalid_select_clause_keeps_its_original_null_slot_and_diagnostic_index(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tree = type_tree();
        let encoding = context(&tree);
        let selector = |name: &str, attribute: AttributeId| opcua_types::SimpleAttributeOperand {
            type_definition_id: ObjectTypeId::BaseEventType.into(),
            browse_path: Some(vec![name.into()]),
            attribute_id: attribute as u32,
            index_range: opcua_types::UAString::null(),
        };
        let raw = opcua_types::EventFilter {
            select_clauses: Some(vec![
                selector("Field", AttributeId::Value),
                selector("Field", AttributeId::NodeClass),
                selector("Severity", AttributeId::Value),
            ]),
            where_clause: ContentFilter { elements: None },
        };
        let typed = crate::events::test_support::body(&tree, raw);
        let (report, filter) = crate::events::validation::ParsedEventFilter::new(typed, &tree)?;
        assert_eq!(
            report.select_clause_results.as_deref(),
            Some(
                [
                    opcua_types::StatusCode::Good,
                    opcua_types::StatusCode::BadAttributeIdInvalid,
                    opcua_types::StatusCode::Good
                ]
                .as_slice()
            )
        );
        let filter = filter.map_err(|status| format!("unexpected filter rejection: {status}"))?;
        let event = counted_event();
        let row = filter
            .evaluate(&event, 77, &tree, &encoding.context())?
            .ok_or("valid event rejected")?;
        assert_eq!(row.client_handle, 77);
        assert_eq!(
            row.event_fields.as_deref(),
            Some(
                [
                    opcua_types::Variant::Int32(10),
                    opcua_types::Variant::Empty,
                    opcua_types::Variant::UInt16(0)
                ]
                .as_slice()
            )
        );
        Ok(())
    }

    #[test]
    fn filter_null_truth_tables_do_not_turn_missing_comparisons_into_positive_notifications(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tree = type_tree();
        let encoding = context(&tree);
        let event = counted_event();
        for (operator, right, expected_after_not) in [
            (FilterOperator::And, false, true),
            (FilterOperator::And, true, false),
            (FilterOperator::Or, false, false),
            (FilterOperator::Or, true, false),
        ] {
            let filter = filter(
                vec![
                    filter_elem(&[element_operand(&tree, 1)], FilterOperator::Not),
                    filter_elem(
                        &[
                            literal(&tree, opcua_types::Variant::Empty),
                            literal(&tree, right),
                        ],
                        operator,
                    ),
                ],
                &tree,
            );
            assert_eq!(
                filter.evaluate(&event, &tree, &encoding.context())?,
                expected_after_not
            );
        }
        let missing = filter(
            vec![
                filter_elem(&[element_operand(&tree, 1)], FilterOperator::Not),
                filter_elem(
                    &[
                        literal(&tree, opcua_types::Variant::Empty),
                        literal(&tree, 42i32),
                    ],
                    FilterOperator::Equals,
                ),
            ],
            &tree,
        );
        assert!(!missing.evaluate(&event, &tree, &encoding.context())?);
        let in_list = filter(
            vec![filter_elem(
                &[
                    literal(&tree, 42i32),
                    literal(&tree, opcua_types::Variant::Empty),
                    literal(&tree, 42i32),
                ],
                FilterOperator::InList,
            )],
            &tree,
        );
        assert!(in_list.evaluate(&event, &tree, &encoding.context())?);
        Ok(())
    }
}
