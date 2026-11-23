//! Filter projections retain original bodies, derived ranges, metadata and diagnostics.

use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::{
    admission::{buffer::StagedVec, shared::SharedDecoded, DecodeScope, Decoded},
    extension_object::body::ExtensionBody,
    namespaces::NamespaceMap,
    numeric_range::NumericRange,
    AttributeId, AttributeOperand, ContentFilter, ContentFilterElementResult, ContentFilterResult,
    ElementOperand, EncodingResult, Error, EventFilter, EventFilterResult, FilterOperator,
    LiteralOperand, NodeClass, ObjectTypeId, Operand, SimpleAttributeOperand, StatusCode,
};

use crate::TypeTree;

#[derive(Debug)]
/// Validated attribute metadata borrows every source field through its original body owner.
pub struct ParsedAttributeOperand {
    pub(super) body: ExtensionBody<AttributeOperand>,
    pub(super) selector: ParsedSelector,
}

impl ParsedAttributeOperand {
    /// Borrow the exact original wire operand while its typed allocation owner remains live.
    pub fn source(&self) -> &AttributeOperand {
        self.body.as_ref()
    }
    /// Read the validated attribute identity without discarding the original body.
    pub fn attribute_id(&self) -> AttributeId {
        self.selector.attribute_id
    }
    /// Borrow parsed axes with their actual independent allocation owner.
    pub fn index_range(&self) -> &NumericRange {
        self.selector.index_range.as_ref()
    }
}

#[derive(Debug)]
/// A simple operand retains the original typed body and independently owned parsed range.
pub struct ParsedSimpleAttributeOperand {
    pub(super) body: ExtensionBody<SimpleAttributeOperand>,
    pub(super) selector: ParsedSelector,
}

#[derive(Debug)]
pub(super) struct ParsedSelector {
    pub(super) attribute_id: AttributeId,
    pub(super) index_range: Decoded<NumericRange>,
}

#[derive(Debug)]
/// Parsed operands retain dynamic body observers rather than moving naked payload fields.
pub enum ParsedOperand {
    /// Another element, retaining its original admitted operand body.
    ElementOperand(ExtensionBody<ElementOperand>),
    /// A literal value with its original backing and admission.
    LiteralOperand(ExtensionBody<LiteralOperand>),
    /// An attribute in another node.
    AttributeOperand(ParsedAttributeOperand),
    /// An attribute of a type.
    SimpleAttributeOperand(ParsedSimpleAttributeOperand),
}

impl ParsedOperand {
    fn parse(
        operand: Operand,
        count: usize,
        tree: &dyn TypeTree,
        allow_attributes: bool,
    ) -> Result<Self, StatusCode> {
        let budget = tree.namespaces().allocation_budget();
        let same = |other: &ByteBudget| {
            ng_gateway_runtime::admission::ByteBudget::is_same_domain(budget, other)
        };
        match operand {
            Operand::ElementOperand(body) => {
                if !same(body.allocation_budget()) {
                    return Err(StatusCode::BadInvalidArgument);
                }
                if body.index as usize >= count {
                    return Err(StatusCode::BadFilterElementInvalid);
                }
                Ok(Self::ElementOperand(body))
            }
            Operand::LiteralOperand(body) => {
                if !same(body.allocation_budget()) {
                    return Err(StatusCode::BadInvalidArgument);
                }
                Ok(Self::LiteralOperand(body))
            }
            Operand::AttributeOperand(body) => {
                if !same(body.allocation_budget()) {
                    return Err(StatusCode::BadInvalidArgument);
                }
                if !allow_attributes {
                    return Err(StatusCode::BadFilterOperandInvalid);
                }
                let attribute_id = AttributeId::from_u32(body.attribute_id)
                    .map_err(|_| StatusCode::BadAttributeIdInvalid)?;
                let scope = DecodeScope::new(budget);
                let range = NumericRange::parse_scoped(body.index_range.as_ref(), &scope)
                    .map_err(StatusCode::from)?;
                Ok(Self::AttributeOperand(ParsedAttributeOperand {
                    body,
                    selector: ParsedSelector {
                        attribute_id,
                        index_range: scope.finish(range),
                    },
                }))
            }
            Operand::SimpleAttributeOperand(body) => {
                if !same(body.allocation_budget()) {
                    return Err(StatusCode::BadInvalidArgument);
                }
                let selector = validate_select_clause(&body, tree)?;
                Ok(Self::SimpleAttributeOperand(ParsedSimpleAttributeOperand {
                    body,
                    selector,
                }))
            }
        }
    }
}

#[derive(Debug, Clone)]
/// Immutable event filters share actual admitted state across monitored-item observers.
pub struct ParsedEventFilter {
    pub(super) data: SharedDecoded<ParsedEventFilterData>,
}

#[derive(Debug)]
pub(super) struct ParsedEventFilterData {
    pub(super) raw: ExtensionBody<EventFilter>,
    pub(super) content_filter: ParsedContentFilter,
    /// None preserves the null slot belonging to a rejected original select clause.
    pub(super) select_clauses: Decoded<Vec<Option<ParsedSelector>>>,
}

impl ParsedEventFilter {
    /// Preserve original body ownership; resource failures remain distinct from logical diagnostics.
    pub fn new(
        raw: ExtensionBody<EventFilter>,
        tree: &dyn TypeTree,
    ) -> EncodingResult<(Decoded<EventFilterResult>, Result<Self, StatusCode>)> {
        let budget = tree.namespaces().allocation_budget();
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            raw.allocation_budget(),
            budget,
        ) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Event filter belongs to another allocation domain",
            ));
        }
        let mut report = None;
        let filter = SharedDecoded::build(DecodeScope::new(budget), |_| {
            let clauses = raw.select_clauses.as_deref().unwrap_or_default();
            let scope = DecodeScope::new(budget);
            let mut statuses = StagedVec::new(&scope, clauses.len())?;
            let mut selections = StagedVec::new(&scope, clauses.len())?;
            statuses.reserve(clauses.len()).map_err(|status| {
                Error::new(status, "Select diagnostics exceed original admission")
            })?;
            selections.reserve(clauses.len()).map_err(|status| {
                Error::new(status, "Select metadata exceeds original admission")
            })?;
            let mut valid = 0;
            for clause in clauses {
                match validate_select_clause(clause, tree) {
                    Ok(selector) => {
                        valid += 1;
                        statuses.push_with(|| Ok(StatusCode::Good))?;
                        selections.push_with(|| Ok(Some(selector)))?;
                    }
                    Err(status) if resource_failure(status) => {
                        return Err(Error::new(
                            status,
                            "Select range exceeds original admission",
                        ))
                    }
                    Err(status) => {
                        statuses.push_with(|| Ok(status))?;
                        selections.push_with(|| Ok(None))?;
                    }
                }
            }
            let (where_report, content) = ParsedContentFilter::parse(
                &raw.where_clause,
                tree,
                false,
                &[FilterOperator::InView, FilterOperator::RelatedTo],
            )?;
            let statuses = statuses.finish()?;
            let diagnostic = statuses
                .merge(where_report, |statuses, where_clause_result| {
                    EventFilterResult {
                        select_clause_results: (!statuses.is_empty()).then_some(statuses),
                        select_clause_diagnostic_infos: None,
                        where_clause_result,
                    }
                })
                .map_err(|status| {
                    Error::new(status, "Cannot combine original filter diagnostic owners")
                })?;
            report = Some(diagnostic);
            if valid == 0 {
                return Err(Error::new(
                    StatusCode::BadEventFilterInvalid,
                    "Event filter requires a valid select clause",
                ));
            }
            let content_filter = content.map_err(|_| {
                Error::new(
                    StatusCode::BadEventFilterInvalid,
                    "Event where clause is invalid",
                )
            })?;
            Ok(ParsedEventFilterData {
                raw,
                content_filter,
                select_clauses: selections.finish()?,
            })
        });
        match (filter, report) {
            (Ok(data), Some(report)) => Ok((report, Ok(Self { data }))),
            (Err(error), Some(report)) if error.status() == StatusCode::BadEventFilterInvalid => {
                Ok((report, Err(error.status())))
            }
            (Err(error), _) => Err(error),
            (Ok(_), None) => Err(Error::new(
                StatusCode::BadInternalError,
                "Event filter diagnostics were not constructed",
            )),
        }
    }
}

#[derive(Debug, Clone)]
/// A parsed content filter retains immutable metadata and each original dynamic operand owner.
pub struct ParsedContentFilter {
    pub(super) data: SharedDecoded<ParsedContentFilterData>,
}

#[derive(Debug)]
pub(super) struct ParsedContentFilterData {
    pub(super) namespaces: NamespaceMap,
    pub(super) elements: Decoded<Vec<ParsedContentFilterElement>>,
    /// Reachable dependency order supports bounded, nonrecursive, once-per-element evaluation.
    pub(super) postorder: Decoded<Vec<usize>>,
}

impl ParsedContentFilter {
    /// Validate every retained filter owner before a runtime publishes cross-request state.
    pub fn is_admitted_by(&self, budget: &ng_gateway_runtime::admission::ByteBudget) -> bool {
        self.data.is_admitted_by(budget)
            && ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                self.data.namespaces.allocation_budget(),
                budget,
            )
            && ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                self.data.elements.allocation_budget(),
                budget,
            )
            && ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                self.data.postorder.allocation_budget(),
                budget,
            )
    }

    /// Bind a true empty filter to the caller's actual domain, including shared metadata admission.
    pub fn empty(namespaces: &NamespaceMap) -> EncodingResult<Self> {
        let budget = namespaces.allocation_budget();
        let data = SharedDecoded::build(DecodeScope::new(budget), |_| {
            Ok(ParsedContentFilterData {
                namespaces: namespaces.clone(),
                elements: DecodeScope::new(budget).finish(Vec::new()),
                postorder: DecodeScope::new(budget).finish(Vec::new()),
            })
        })?;
        Ok(Self { data })
    }

    /// Parse borrowed input while retaining actual operand owners and admitted diagnostic rows.
    pub fn parse(
        filter: &ContentFilter,
        tree: &dyn TypeTree,
        allow_attributes: bool,
        banned: &[FilterOperator],
    ) -> EncodingResult<(Decoded<ContentFilterResult>, Result<Self, StatusCode>)> {
        let mut report = None;
        let parsed = SharedDecoded::build(
            DecodeScope::new(tree.namespaces().allocation_budget()),
            |_| {
                let (diagnostics, outcome) =
                    validate_where_clause(filter, tree, allow_attributes, banned)?;
                report = Some(diagnostics);
                outcome.map_err(|status| Error::new(status, "Content filter is invalid"))
            },
        );
        match (parsed, report) {
            (Ok(data), Some(report)) => Ok((report, Ok(Self { data }))),
            (Err(error), Some(report)) if error.status() == StatusCode::BadContentFilterInvalid => {
                Ok((report, Err(error.status())))
            }
            (Err(error), _) => Err(error),
            (Ok(_), None) => Err(Error::new(
                StatusCode::BadInternalError,
                "Content filter diagnostics were not constructed",
            )),
        }
    }
}

#[derive(Debug)]
/// Element metadata retains the separately admitted operand vector.
pub struct ParsedContentFilterElement {
    pub(super) operator: FilterOperator,
    pub(super) operands: Decoded<Vec<ParsedOperand>>,
}

fn resource_failure(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::BadEncodingLimitsExceeded
            | StatusCode::BadOutOfMemory
            | StatusCode::BadInternalError
            | StatusCode::BadInvalidArgument
    )
}

fn validate_select_clause(
    clause: &SimpleAttributeOperand,
    tree: &dyn TypeTree,
) -> Result<ParsedSelector, StatusCode> {
    let path = clause.browse_path.as_deref().unwrap_or_default();
    let attribute_id = AttributeId::from_u32(clause.attribute_id)
        .map_err(|_| StatusCode::BadAttributeIdInvalid)?;
    if !tree
        .namespaces()
        .contains_index(clause.type_definition_id.namespace)
    {
        return Err(StatusCode::BadTypeDefinitionInvalid);
    }
    if path
        .iter()
        .any(|name| name.is_null() || name.name.is_empty())
    {
        return Err(StatusCode::BadBrowseNameInvalid);
    }
    if path
        .iter()
        .any(|name| !tree.namespaces().contains_index(name.namespace_index))
    {
        return Err(StatusCode::BadNodeIdUnknown);
    }
    let base = clause.type_definition_id == ObjectTypeId::BaseEventType;
    if !base
        && !tree.is_subtype_of(
            &clause.type_definition_id,
            &ObjectTypeId::BaseEventType.into(),
        )
    {
        return Err(StatusCode::BadTypeDefinitionInvalid);
    }
    let valid_attribute = if path.is_empty() {
        attribute_id == AttributeId::NodeId
    } else if base {
        matches!(attribute_id, AttributeId::NodeId | AttributeId::Value)
    } else {
        let property = tree
            .find_type_prop_by_browse_path(&clause.type_definition_id, path)
            .ok_or(StatusCode::BadNodeIdUnknown)?;
        matches!(
            (property.node_class, attribute_id),
            (NodeClass::Object, AttributeId::NodeId) | (NodeClass::Variable, AttributeId::Value)
        )
    };
    if !valid_attribute {
        return Err(StatusCode::BadAttributeIdInvalid);
    }
    let scope = DecodeScope::new(tree.namespaces().allocation_budget());
    let range = NumericRange::parse_scoped(clause.index_range.as_ref(), &scope)
        .map_err(StatusCode::from)?;
    Ok(ParsedSelector {
        attribute_id,
        index_range: scope.finish(range),
    })
}

fn operand_count_valid(operator: FilterOperator, count: usize) -> bool {
    match operator {
        FilterOperator::IsNull
        | FilterOperator::Not
        | FilterOperator::InView
        | FilterOperator::OfType => count == 1,
        FilterOperator::Between => count == 3,
        FilterOperator::RelatedTo => count == 6,
        FilterOperator::InList => count >= 2,
        _ => count == 2,
    }
}

fn validate_where_clause(
    filter: &ContentFilter,
    tree: &dyn TypeTree,
    allow_attributes: bool,
    banned: &[FilterOperator],
) -> EncodingResult<(
    Decoded<ContentFilterResult>,
    Result<ParsedContentFilterData, StatusCode>,
)> {
    let budget = tree.namespaces().allocation_budget();
    let elements = filter.elements.as_deref().unwrap_or_default();
    let scope = DecodeScope::new(budget);
    scope.reserve_array::<ContentFilterElementResult>(elements.len())?;
    let mut rows = Vec::new();
    rows.try_reserve_exact(elements.len()).map_err(|_| {
        Error::new(
            StatusCode::BadOutOfMemory,
            "Cannot allocate admitted filter diagnostics",
        )
    })?;
    if rows.capacity() != elements.len() {
        return Err(Error::new(
            StatusCode::BadInternalError,
            "Filter diagnostic backing differs from admission",
        ));
    }
    let mut rows = scope.finish(rows);
    let scope = DecodeScope::new(budget);
    let mut parsed = StagedVec::new(&scope, elements.len())?;
    parsed.reserve(elements.len()).map_err(|status| {
        Error::new(status, "Filter element metadata exceeds original admission")
    })?;
    let mut valid = true;
    for element in elements {
        let inputs = element.filter_operands.as_deref().unwrap_or_default();
        let scope = DecodeScope::new(budget);
        let mut operands = StagedVec::new(&scope, inputs.len())?;
        let mut statuses = StagedVec::new(&scope, inputs.len())?;
        let unsupported = banned.contains(&element.filter_operator);
        if !unsupported {
            operands.reserve(inputs.len()).map_err(|status| {
                Error::new(status, "Filter operand metadata exceeds original admission")
            })?;
            statuses.reserve(inputs.len()).map_err(|status| {
                Error::new(
                    status,
                    "Filter operand diagnostics exceed original admission",
                )
            })?;
            for object in inputs {
                match Operand::try_from(object.clone()).and_then(|operand| {
                    ParsedOperand::parse(operand, elements.len(), tree, allow_attributes)
                }) {
                    Ok(operand) => {
                        operands.push_with(|| Ok(operand))?;
                        statuses.push_with(|| Ok(StatusCode::Good))?;
                    }
                    Err(status) if resource_failure(status) => {
                        return Err(Error::new(
                            status,
                            "Filter operand exceeds original allocation domain",
                        ))
                    }
                    Err(status) => statuses.push_with(|| Ok(status))?,
                }
            }
        }
        let status_code = if unsupported {
            StatusCode::BadFilterOperatorUnsupported
        } else if !operand_count_valid(element.filter_operator, inputs.len()) {
            StatusCode::BadFilterOperandCountMismatch
        } else if operands.as_slice().len() != inputs.len() {
            StatusCode::BadFilterOperandInvalid
        } else {
            StatusCode::Good
        };
        let diagnostic = statuses
            .finish()?
            .map(|statuses| ContentFilterElementResult {
                status_code,
                operand_status_codes: (!unsupported && element.filter_operands.is_some())
                    .then_some(statuses),
                operand_diagnostic_infos: None,
            });
        rows = rows
            .merge(diagnostic, |mut rows, row| {
                rows.push(row);
                rows
            })
            .map_err(|status| {
                Error::new(status, "Cannot combine original operand diagnostic owners")
            })?;
        if status_code.is_good() {
            parsed.push_with(|| {
                Ok(ParsedContentFilterElement {
                    operator: element.filter_operator,
                    operands: operands.finish()?,
                })
            })?;
        } else {
            valid = false;
        }
    }
    let elements = parsed.finish()?;
    let mut postorder = None;
    if valid {
        match graph_postorder(&elements, budget)? {
            EvaluationOrder::Ready(order) => postorder = Some(order),
            EvaluationOrder::Cycle { element, operand } => {
                valid = false;
                rows = rows.map(|mut rows| {
                    if let Some(row) = rows.get_mut(element) {
                        row.status_code = StatusCode::BadFilterOperandInvalid;
                        if let Some(code) = row
                            .operand_status_codes
                            .as_mut()
                            .and_then(|codes| codes.get_mut(operand))
                        {
                            *code = StatusCode::BadFilterElementInvalid;
                        }
                    }
                    rows
                });
            }
        }
    }
    let report = rows.map(|rows| ContentFilterResult {
        element_results: filter.elements.as_ref().map(|_| rows),
        element_diagnostic_infos: None,
    });
    let outcome = if valid {
        let order = postorder.ok_or_else(|| {
            Error::new(
                StatusCode::BadInternalError,
                "Valid filter has no evaluation order",
            )
        })?;
        Ok(ParsedContentFilterData {
            namespaces: tree.namespaces().clone(),
            elements,
            postorder: order,
        })
    } else {
        Err(StatusCode::BadContentFilterInvalid)
    };
    Ok((report, outcome))
}

enum EvaluationOrder {
    Ready(Decoded<Vec<usize>>),
    Cycle { element: usize, operand: usize },
}

fn graph_postorder(
    elements: &[ParsedContentFilterElement],
    budget: &ByteBudget,
) -> EncodingResult<EvaluationOrder> {
    let scope = DecodeScope::new(budget);
    let mut order = StagedVec::new(&scope, elements.len())?;
    order
        .reserve(elements.len())
        .map_err(|status| Error::new(status, "Filter order exceeds original admission"))?;
    if elements.is_empty() {
        return Ok(EvaluationOrder::Ready(order.finish()?));
    }
    // These mutable fixed-size scratch vectors retire before their original lexical scope.
    let scratch = DecodeScope::new(budget);
    scratch.reserve_array::<u8>(elements.len())?;
    scratch.reserve_array::<(usize, usize)>(elements.len())?;
    let mut colors = Vec::new();
    colors.try_reserve_exact(elements.len()).map_err(|_| {
        Error::new(
            StatusCode::BadOutOfMemory,
            "Cannot allocate admitted graph colors",
        )
    })?;
    colors.resize(elements.len(), 0u8);
    let mut stack = Vec::new();
    stack.try_reserve_exact(elements.len()).map_err(|_| {
        Error::new(
            StatusCode::BadOutOfMemory,
            "Cannot allocate admitted graph stack",
        )
    })?;
    if colors.capacity() != elements.len() || stack.capacity() != elements.len() {
        return Err(Error::new(
            StatusCode::BadInternalError,
            "Graph scratch backing differs from admission",
        ));
    }
    stack.push((0usize, 0usize));
    colors[0] = 1;
    while let Some((index, next)) = stack.last().copied() {
        let element = elements.get(index).ok_or_else(|| {
            Error::new(
                StatusCode::BadInternalError,
                "Validated filter element disappeared",
            )
        })?;
        if let Some(operand) = element.operands.get(next) {
            let frame = stack.last_mut().ok_or_else(|| {
                Error::new(StatusCode::BadInternalError, "Graph stack disappeared")
            })?;
            frame.1 += 1;
            if let ParsedOperand::ElementOperand(child) = operand {
                let child_index = child.index as usize;
                let color = *colors.get(child_index).ok_or_else(|| {
                    Error::new(
                        StatusCode::BadInternalError,
                        "Validated filter edge is outside graph",
                    )
                })?;
                if color == 1 {
                    return Ok(EvaluationOrder::Cycle {
                        element: index,
                        operand: next,
                    });
                }
                if color == 0 {
                    if stack.len() == stack.capacity() {
                        return Err(Error::new(
                            StatusCode::BadInternalError,
                            "Graph stack exceeds admitted vertex count",
                        ));
                    }
                    colors[child_index] = 1;
                    stack.push((child_index, 0));
                }
            }
        } else {
            let _ = stack.pop();
            colors[index] = 2;
            order.push_with(|| Ok(index))?;
        }
    }
    Ok(EvaluationOrder::Ready(order.finish()?))
}

#[cfg(test)]
mod tests {
    use crate::{
        events::{
            test_support::{attribute, element_operand, filter_element, literal},
            validation::validate_where_clause,
        },
        DefaultTypeTree,
    };

    use opcua_types::{
        AttributeId, ContentFilter, ContentFilterResult, FilterOperator, NodeClass, NodeId,
        ObjectTypeId, SimpleAttributeOperand, StatusCode,
    };

    #[test]
    fn test_validate_empty_where_clause() {
        let type_tree = DefaultTypeTree::new(
            opcua_types::namespaces::NamespaceMap::try_default()
                .expect("test namespace root admission"),
        );
        // check for at least one filter operand
        let where_clause = ContentFilter { elements: None };
        let (result, filter) = validate_where_clause(&where_clause, &type_tree, false, &[])
            .expect("admitted native filter diagnostic fixture");
        assert_eq!(
            result.as_ref(),
            &ContentFilterResult {
                element_results: None,
                element_diagnostic_infos: None,
            }
        );
        assert!(filter.is_ok());
    }

    #[test]
    fn test_validate_operator_len() {
        let type_tree = DefaultTypeTree::new(
            opcua_types::namespaces::NamespaceMap::try_default()
                .expect("test namespace root admission"),
        );

        // Make a where clause where every single operator is included but each has the wrong number of operands.
        // We should expect them all to be in error
        let where_clause = ContentFilter {
            elements: Some(vec![
                filter_element(FilterOperator::Equals, vec![literal(&type_tree, 10)]),
                filter_element(FilterOperator::IsNull, vec![]),
                filter_element(FilterOperator::GreaterThan, vec![literal(&type_tree, 10)]),
                filter_element(FilterOperator::LessThan, vec![literal(&type_tree, 10)]),
                filter_element(
                    FilterOperator::GreaterThanOrEqual,
                    vec![literal(&type_tree, 10)],
                ),
                filter_element(
                    FilterOperator::LessThanOrEqual,
                    vec![literal(&type_tree, 10)],
                ),
                filter_element(FilterOperator::Like, vec![literal(&type_tree, 10)]),
                filter_element(FilterOperator::Not, vec![]),
                filter_element(
                    FilterOperator::Between,
                    vec![literal(&type_tree, 10), literal(&type_tree, 20)],
                ),
                filter_element(FilterOperator::InList, vec![literal(&type_tree, 10)]),
                filter_element(FilterOperator::And, vec![literal(&type_tree, 10)]),
                filter_element(FilterOperator::Or, vec![literal(&type_tree, 10)]),
                filter_element(FilterOperator::Cast, vec![literal(&type_tree, 10)]),
                filter_element(FilterOperator::BitwiseAnd, vec![literal(&type_tree, 10)]),
                filter_element(FilterOperator::BitwiseOr, vec![literal(&type_tree, 10)]),
                filter_element(FilterOperator::Like, vec![literal(&type_tree, 10)]),
            ]),
        };
        // Check for less than required number of operands
        let (result, filter) = validate_where_clause(&where_clause, &type_tree, false, &[])
            .expect("admitted native filter diagnostic fixture");
        result
            .element_results
            .as_ref()
            .expect("filter element diagnostic rows")
            .iter()
            .for_each(|e| assert_eq!(e.status_code, StatusCode::BadFilterOperandCountMismatch));
        assert_eq!(filter.unwrap_err(), StatusCode::BadContentFilterInvalid);
    }

    #[test]
    fn test_validate_bad_filter_operand() {
        let type_tree = DefaultTypeTree::new(
            opcua_types::namespaces::NamespaceMap::try_default()
                .expect("test namespace root admission"),
        );

        // check for filter operator invalid, by giving it a bogus extension object for an element
        use opcua_types::extension_object::ExtensionObject;
        use opcua_types::ContentFilterElement;
        let bad_operator = ExtensionObject::null();
        let where_clause = ContentFilter {
            elements: Some(vec![ContentFilterElement {
                filter_operator: FilterOperator::IsNull,
                filter_operands: Some(vec![bad_operator]),
            }]),
        };
        let (result, filter) = validate_where_clause(&where_clause, &type_tree, false, &[])
            .expect("admitted native filter diagnostic fixture");
        let element_results = result
            .element_results
            .as_ref()
            .expect("filter element diagnostic rows");
        assert_eq!(element_results.len(), 1);
        assert_eq!(
            element_results[0].status_code,
            StatusCode::BadFilterOperandInvalid
        );
        let err = filter.unwrap_err();
        assert_eq!(err, StatusCode::BadContentFilterInvalid);
    }

    #[test]
    fn test_validate_select_operands() {
        let mut namespaces = opcua_types::namespaces::NamespaceMap::try_default()
            .expect("test namespace root admission");
        namespaces
            .add_namespace("urn:event:filter:fixture")
            .expect("registered event filter namespace");
        let mut type_tree = DefaultTypeTree::new(namespaces);

        type_tree.add_type_node(
            &NodeId::new(1, "event"),
            &ObjectTypeId::BaseEventType.into(),
            NodeClass::ObjectType,
        );
        type_tree.add_type_property(
            &NodeId::new(1, "prop"),
            &NodeId::new(1, "event"),
            &[&"Prop".into()],
            NodeClass::Variable,
        );

        // One attribute that exists, one that doesn't.
        let where_clause = ContentFilter {
            elements: Some(vec![
                filter_element(
                    FilterOperator::IsNull,
                    vec![attribute(
                        &type_tree,
                        SimpleAttributeOperand {
                            type_definition_id: NodeId::new(1, "event"),
                            browse_path: Some(vec!["Prop".into()]),
                            attribute_id: AttributeId::Value as u32,
                            index_range: Default::default(),
                        },
                    )],
                ),
                filter_element(
                    FilterOperator::IsNull,
                    vec![attribute(
                        &type_tree,
                        SimpleAttributeOperand {
                            type_definition_id: NodeId::new(1, "event"),
                            browse_path: Some(vec!["Prop2".into()]),
                            attribute_id: AttributeId::Value as u32,
                            index_range: Default::default(),
                        },
                    )],
                ),
            ]),
        };

        let (result, filter) = validate_where_clause(&where_clause, &type_tree, false, &[])
            .expect("admitted native filter diagnostic fixture");
        let element_results = result
            .element_results
            .as_ref()
            .expect("filter element diagnostic rows");
        assert_eq!(element_results.len(), 2);
        assert_eq!(element_results[0].status_code, StatusCode::Good);
        assert_eq!(
            element_results[1].status_code,
            StatusCode::BadFilterOperandInvalid
        );
        let status_codes = element_results[1].operand_status_codes.as_ref().unwrap();
        assert_eq!(status_codes.len(), 1);
        assert_eq!(status_codes[0], StatusCode::BadNodeIdUnknown);
        assert_eq!(filter.unwrap_err(), StatusCode::BadContentFilterInvalid);
    }

    #[test]
    fn test_validate_circular_filter() {
        let type_tree = DefaultTypeTree::new(
            opcua_types::namespaces::NamespaceMap::try_default()
                .expect("test namespace root admission"),
        );

        let where_clause = ContentFilter {
            elements: Some(vec![
                filter_element(
                    FilterOperator::And,
                    vec![
                        element_operand(&type_tree, 1),
                        element_operand(&type_tree, 2),
                    ],
                ),
                filter_element(FilterOperator::IsNull, vec![literal(&type_tree, 10)]),
                filter_element(
                    FilterOperator::Or,
                    vec![
                        element_operand(&type_tree, 1),
                        element_operand(&type_tree, 3),
                    ],
                ),
                filter_element(FilterOperator::Not, vec![element_operand(&type_tree, 0)]),
            ]),
        };

        let (_result, filter) = validate_where_clause(&where_clause, &type_tree, false, &[])
            .expect("admitted native filter diagnostic fixture");
        assert_eq!(filter.unwrap_err(), StatusCode::BadContentFilterInvalid);
    }
}
