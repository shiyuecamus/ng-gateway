use crate::session::{
    continuation_points::{ContinuationPoint, EmptyContinuationPoint},
    instance::Session,
};
use ng_gateway_runtime::admission::ByteBudget;
use opcua_crypto::random;
use opcua_nodes::events::validation::ParsedContentFilter;
use opcua_types::numeric_range::NumericRange;
use opcua_types::{
    admission::{cloning::AdmittedClone, DecodeScope, Decoded},
    EncodingResult, Error,
};
use opcua_types::{
    AttributeId, ByteString, ExpandedNodeId, NodeTypeDescription, ParsingResult,
    QueryDataDescription, QueryDataSet, RelativePath, StatusCode,
};
use std::sync::Arc;

pub(crate) struct QueryContinuationPoint {
    pub node_manager_index: usize,
    pub continuation_point: ContinuationPoint,

    node_types: Decoded<Vec<ParsedNodeTypeDescription>>,
    filter: ParsedContentFilter,
    max_data_sets_to_return: usize,
    max_references_to_return: usize,
}

#[derive(Debug)]
/// Parsed and validated version of the OPC-UA `QueryDataDescription`.
pub struct ParsedQueryDataDescription {
    /// The relative path to the node being referenced.
    pub relative_path: RelativePath,
    /// Attribute ID of the attribute being referenced.
    pub attribute_id: AttributeId,
    /// Index range for the read.
    pub index_range: NumericRange,
}

impl ParsedQueryDataDescription {
    fn parse(desc: &QueryDataDescription, scope: &DecodeScope) -> Result<Self, StatusCode> {
        let attribute_id = AttributeId::from_u32(desc.attribute_id)
            .map_err(|_| StatusCode::BadAttributeIdInvalid)?;
        let index_range = NumericRange::parse_scoped(desc.index_range.as_ref(), scope)
            .map_err(StatusCode::from)?;
        let relative_path = desc
            .relative_path
            .try_clone(scope)
            .map_err(StatusCode::from)?;
        Ok(Self {
            relative_path,
            attribute_id,
            index_range,
        })
    }
}

#[derive(Debug)]
/// Parsed and validated version of the OPC-UA `NodeTypeDescription`.
pub struct ParsedNodeTypeDescription {
    /// Type definition to query.
    pub type_definition_node: ExpandedNodeId,
    /// Whether to include sub types of the type definition.
    pub include_sub_types: bool,
    /// List of values to return.
    pub data_to_return: Vec<ParsedQueryDataDescription>,
}

/// Query parameters and logical diagnostics retain independent allocation owners.
pub(crate) struct ParsedNodeTypeOutcome {
    pub(crate) report: Decoded<ParsingResult>,
    pub(crate) parameters: Result<Decoded<ParsedNodeTypeDescription>, StatusCode>,
}

impl ParsedNodeTypeDescription {
    /// Keep successful parameters and failure diagnostics in independent actual allocation owners.
    pub(crate) fn parse(
        desc: &NodeTypeDescription,
        budget: &ByteBudget,
    ) -> EncodingResult<ParsedNodeTypeOutcome> {
        let children = desc.data_to_return.as_deref().unwrap_or_default();
        let parameter_scope = DecodeScope::new(budget);
        let diagnostic_scope = DecodeScope::new(budget);
        let mut parameters =
            parameter_scope.vector::<ParsedQueryDataDescription>(children.len())?;
        let mut statuses = diagnostic_scope.vector::<StatusCode>(children.len())?;
        for child in children {
            match ParsedQueryDataDescription::parse(child, &parameter_scope) {
                Ok(parsed) => {
                    statuses.push(StatusCode::Good);
                    parameters.push(parsed);
                }
                Err(status)
                    if matches!(
                        status,
                        StatusCode::BadEncodingLimitsExceeded
                            | StatusCode::BadOutOfMemory
                            | StatusCode::BadInternalError
                    ) =>
                {
                    return Err(Error::new(
                        status,
                        "Query description allocation admission failed",
                    ))
                }
                Err(status) => statuses.push(status),
            }
        }
        if parameters.len() != children.len() {
            drop(parameters);
            drop(parameter_scope);
            return Ok(ParsedNodeTypeOutcome {
                report: diagnostic_scope.finish(ParsingResult {
                    status_code: StatusCode::BadInvalidArgument,
                    data_status_codes: Some(statuses),
                    data_diagnostic_infos: None,
                }),
                parameters: Err(StatusCode::BadInvalidArgument),
            });
        }
        drop(statuses);
        drop(diagnostic_scope);
        let type_definition_node = desc.type_definition_node.try_clone(&parameter_scope)?;
        Ok(ParsedNodeTypeOutcome {
            report: DecodeScope::new(budget).finish(ParsingResult {
                status_code: StatusCode::Good,
                data_status_codes: None,
                data_diagnostic_infos: None,
            }),
            parameters: Ok(parameter_scope.finish(Self {
                type_definition_node,
                include_sub_types: desc.include_sub_types,
                data_to_return: parameters,
            })),
        })
    }
}

/// Container for a `Query` service call.
pub struct QueryRequest {
    node_types: Decoded<Vec<ParsedNodeTypeDescription>>,
    filter: ParsedContentFilter,
    max_data_sets_to_return: usize,
    max_references_to_return: usize,
    continuation_point: Option<ContinuationPoint>,
    next_continuation_point: Option<ContinuationPoint>,
    status: StatusCode,
    node_manager_index: usize,

    data_sets: Vec<QueryDataSet>,
}

impl QueryRequest {
    pub(crate) fn new(
        node_types: Decoded<Vec<ParsedNodeTypeDescription>>,
        filter: ParsedContentFilter,
        max_data_sets_to_return: usize,
        max_references_to_return: usize,
    ) -> Self {
        Self {
            node_types,
            filter,
            max_data_sets_to_return,
            max_references_to_return,
            continuation_point: None,
            next_continuation_point: None,
            data_sets: Vec::new(),
            status: StatusCode::Good,
            node_manager_index: 0,
        }
    }

    pub(crate) fn from_continuation_point(point: QueryContinuationPoint) -> Self {
        Self {
            node_types: point.node_types,
            filter: point.filter,
            max_data_sets_to_return: point.max_data_sets_to_return,
            max_references_to_return: point.max_references_to_return,
            continuation_point: Some(point.continuation_point),
            next_continuation_point: None,
            status: StatusCode::Good,
            data_sets: Vec::new(),
            node_manager_index: point.node_manager_index,
        }
    }

    /// Data sets to query.
    pub fn data_sets(&self) -> &[QueryDataSet] {
        &self.data_sets
    }

    /// Continuation point, if present.
    pub fn continuation_point(&self) -> Option<&ContinuationPoint> {
        self.continuation_point.as_ref()
    }

    /// Maximum number of references to return.
    pub fn max_references_to_return(&self) -> usize {
        self.max_references_to_return
    }

    /// Maximum number of data sets to return.
    pub fn max_data_sets_to_return(&self) -> usize {
        self.max_data_sets_to_return
    }

    /// Content filter that the results must match.
    pub fn filter(&self) -> &ParsedContentFilter {
        &self.filter
    }

    /// Node types to query.
    pub fn node_types(&self) -> &[ParsedNodeTypeDescription] {
        &self.node_types
    }

    /// Space for data sets left.
    pub fn remaining_data_sets(&self) -> usize {
        if self.data_sets.len() >= self.max_data_sets_to_return {
            0
        } else {
            self.max_data_sets_to_return - self.data_sets.len()
        }
    }

    /// Whether this query is completed.
    pub fn is_completed(&self) -> bool {
        self.remaining_data_sets() == 0 || self.next_continuation_point.is_some()
    }

    /// Current result status code.
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// Set the general result of this query.
    pub fn set_status(&mut self, status: StatusCode) {
        self.status = status;
    }

    /// Set the next continuation point for this query.
    pub fn set_next_continuation_point(
        &mut self,
        next_continuation_point: Option<ContinuationPoint>,
    ) -> EncodingResult<()> {
        if next_continuation_point.as_ref().is_some_and(|point| {
            !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                point.allocation_budget(),
                self.node_types.allocation_budget(),
            )
        }) {
            return Err(StatusCode::BadInvalidArgument.into());
        }
        self.next_continuation_point = next_continuation_point;
        Ok(())
    }

    pub(crate) fn node_manager_index(&self) -> usize {
        self.node_manager_index
    }
}

pub(crate) struct PreparedQueryFields {
    pub data_sets: Vec<QueryDataSet>,
    pub continuation_point: ByteString,
    pub status: StatusCode,
}

pub(crate) struct PreparedQueryResult {
    fields: Decoded<PreparedQueryFields>,
    point: Option<QueryContinuationPoint>,
    retired_input: Option<ContinuationPoint>,
}

impl PreparedQueryResult {
    pub(crate) fn register(
        self,
        session: &Arc<parking_lot::RwLock<Session>>,
        rollback: &mut crate::session::continuation_rollback::ContinuationRollback,
    ) -> EncodingResult<Decoded<PreparedQueryFields>> {
        let Self {
            mut fields,
            point,
            retired_input,
        } = self;
        if let Some(point) = point {
            let result = {
                session
                    .write()
                    .query_continuation_points
                    .insert(&fields.continuation_point, point)
            };
            match result {
                Ok(()) => rollback.remember(
                    crate::session::continuation_rollback::ContinuationKind::Query,
                    &fields.continuation_point,
                )?,
                Err(rejected) => {
                    let status = rejected.status;
                    drop(rejected.value);
                    if status == StatusCode::BadInvalidArgument {
                        return Err(Error::new(
                            status,
                            "Query continuation changed allocation domain",
                        ));
                    }
                    fields = fields.map(|mut fields| {
                        fields.status = StatusCode::BadNoContinuationPoints;
                        fields.continuation_point = ByteString::null();
                        fields
                    });
                }
            }
        }
        drop(retired_input);
        Ok(fields)
    }
}

impl crate::session::continuation_points::ContinuationValue for QueryContinuationPoint {
    fn is_admitted_by(&self, budget: &ByteBudget) -> bool {
        ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            self.node_types.allocation_budget(),
            budget,
        ) && self.filter.is_admitted_by(budget)
            && ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                self.continuation_point.allocation_budget(),
                budget,
            )
    }
}

impl QueryRequest {
    pub(crate) fn prepare_result(
        self,
        node_manager_index: usize,
        node_manager_count: usize,
    ) -> EncodingResult<PreparedQueryResult> {
        let budget = self.node_types.allocation_budget().clone();
        let scope = DecodeScope::new(&budget);
        if self.status.is_bad() {
            return Ok(PreparedQueryResult {
                fields: scope.finish(PreparedQueryFields {
                    data_sets: Vec::new(),
                    continuation_point: ByteString::null(),
                    status: self.status,
                }),
                point: None,
                retired_input: self.continuation_point,
            });
        }
        let data_sets = self.data_sets.try_clone(&scope)?;
        let next = match self.next_continuation_point {
            Some(point) => Some((point, node_manager_index)),
            None if node_manager_index + 1 < node_manager_count => {
                let marker = DecodeScope::new(&budget).finish(EmptyContinuationPoint);
                Some((ContinuationPoint::try_from(marker)?, node_manager_index + 1))
            }
            None => None,
        };
        let mut continuation_point = ByteString::null();
        let point = match next {
            Some((point, index)) => {
                let mut bytes = scope.vector::<u8>(6)?;
                bytes.resize(6, 0);
                random::bytes(&mut bytes);
                continuation_point = ByteString::from(bytes);
                Some(QueryContinuationPoint {
                    node_manager_index: index,
                    continuation_point: point,
                    node_types: self.node_types,
                    filter: self.filter,
                    max_data_sets_to_return: self.max_data_sets_to_return,
                    max_references_to_return: self.max_references_to_return,
                })
            }
            None => None,
        };
        Ok(PreparedQueryResult {
            fields: scope.finish(PreparedQueryFields {
                data_sets,
                continuation_point,
                status: self.status,
            }),
            point,
            retired_input: self.continuation_point,
        })
    }
}
