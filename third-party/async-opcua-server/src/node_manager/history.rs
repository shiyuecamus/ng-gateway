use crate::session::{continuation_points::ContinuationPoint, instance::Session};
use ng_gateway_runtime::admission::ByteBudget;
use opcua_crypto::random;
use opcua_types::extension_object::{body::ExtensionBody, DynEncodable, ExtensionObject};
use opcua_types::numeric_range::NumericRange;
use opcua_types::{
    ByteString, DeleteAtTimeDetails, DeleteEventDetails, DeleteRawModifiedDetails, HistoryData,
    HistoryEvent, HistoryModifiedData, HistoryReadResult, HistoryReadValueId, HistoryUpdateResult,
    NodeId, ObjectId, QualifiedName, ReadAnnotationDataDetails, ReadAtTimeDetails,
    ReadEventDetails, ReadProcessedDetails, ReadRawModifiedDetails, StatusCode, UpdateDataDetails,
    UpdateEventDetails, UpdateStructureDataDetails,
};
use std::sync::Arc;

/// Container for a single node in a history read request.
pub struct HistoryNode {
    allocation_budget: ByteBudget,
    node_id: NodeId,
    index_range: NumericRange,
    data_encoding: QualifiedName,
    input_continuation_point: Option<ContinuationPoint>,
    next_continuation_point: Option<ContinuationPoint>,
    result: Option<ExtensionObject>,
    status: StatusCode,
}

pub(crate) enum HistoryReadDetails {
    RawModified(ExtensionBody<ReadRawModifiedDetails>),
    AtTime(ExtensionBody<ReadAtTimeDetails>),
    Processed(ExtensionBody<ReadProcessedDetails>),
    Events(ExtensionBody<ReadEventDetails>),
    Annotations(ExtensionBody<ReadAnnotationDataDetails>),
}

impl TryFrom<ExtensionObject> for HistoryReadDetails {
    type Error = StatusCode;
    fn try_from(obj: ExtensionObject) -> Result<Self, StatusCode> {
        if obj.inner_is::<ReadRawModifiedDetails>() {
            return ExtensionBody::try_from(obj)
                .map(Self::RawModified)
                .map_err(|_| StatusCode::BadHistoryOperationInvalid);
        }
        if obj.inner_is::<ReadAtTimeDetails>() {
            return ExtensionBody::try_from(obj)
                .map(Self::AtTime)
                .map_err(|_| StatusCode::BadHistoryOperationInvalid);
        }
        if obj.inner_is::<ReadProcessedDetails>() {
            return ExtensionBody::try_from(obj)
                .map(Self::Processed)
                .map_err(|_| StatusCode::BadHistoryOperationInvalid);
        }
        if obj.inner_is::<ReadEventDetails>() {
            return ExtensionBody::try_from(obj)
                .map(Self::Events)
                .map_err(|_| StatusCode::BadHistoryOperationInvalid);
        }
        if obj.inner_is::<ReadAnnotationDataDetails>() {
            return ExtensionBody::try_from(obj)
                .map(Self::Annotations)
                .map_err(|_| StatusCode::BadHistoryOperationInvalid);
        }
        Err(StatusCode::BadHistoryOperationInvalid)
    }
}

/// Details object for history updates.
#[derive(Debug, Clone)]
pub enum HistoryUpdateDetails {
    /// Update data values.
    UpdateData(ExtensionBody<UpdateDataDetails>),
    /// Update historical structure data.
    UpdateStructureData(ExtensionBody<UpdateStructureDataDetails>),
    /// Update historical events.
    UpdateEvent(ExtensionBody<UpdateEventDetails>),
    /// Delete raw/modified data values.
    DeleteRawModified(ExtensionBody<DeleteRawModifiedDetails>),
    /// Delete at a specific list of timestamps.
    DeleteAtTime(ExtensionBody<DeleteAtTimeDetails>),
    /// Delete historical events.
    DeleteEvent(ExtensionBody<DeleteEventDetails>),
}

impl TryFrom<ExtensionObject> for HistoryUpdateDetails {
    type Error = StatusCode;
    /// Try to create a `HistoryUpdateDetails` object from an extension object.
    fn try_from(obj: ExtensionObject) -> Result<Self, StatusCode> {
        if obj.inner_is::<UpdateDataDetails>() {
            return ExtensionBody::try_from(obj)
                .map(Self::UpdateData)
                .map_err(|_| StatusCode::BadHistoryOperationInvalid);
        }
        if obj.inner_is::<UpdateStructureDataDetails>() {
            return ExtensionBody::try_from(obj)
                .map(Self::UpdateStructureData)
                .map_err(|_| StatusCode::BadHistoryOperationInvalid);
        }
        if obj.inner_is::<UpdateEventDetails>() {
            return ExtensionBody::try_from(obj)
                .map(Self::UpdateEvent)
                .map_err(|_| StatusCode::BadHistoryOperationInvalid);
        }
        if obj.inner_is::<DeleteRawModifiedDetails>() {
            return ExtensionBody::try_from(obj)
                .map(Self::DeleteRawModified)
                .map_err(|_| StatusCode::BadHistoryOperationInvalid);
        }
        if obj.inner_is::<DeleteAtTimeDetails>() {
            return ExtensionBody::try_from(obj)
                .map(Self::DeleteAtTime)
                .map_err(|_| StatusCode::BadHistoryOperationInvalid);
        }
        if obj.inner_is::<DeleteEventDetails>() {
            return ExtensionBody::try_from(obj)
                .map(Self::DeleteEvent)
                .map_err(|_| StatusCode::BadHistoryOperationInvalid);
        }
        Err(StatusCode::BadHistoryOperationInvalid)
    }
}

impl HistoryUpdateDetails {
    /// Get the node ID of the details object, independent of type.
    pub fn node_id(&self) -> &NodeId {
        match self {
            HistoryUpdateDetails::UpdateData(d) => &d.node_id,
            HistoryUpdateDetails::UpdateStructureData(d) => &d.node_id,
            HistoryUpdateDetails::UpdateEvent(d) => &d.node_id,
            HistoryUpdateDetails::DeleteRawModified(d) => &d.node_id,
            HistoryUpdateDetails::DeleteAtTime(d) => &d.node_id,
            HistoryUpdateDetails::DeleteEvent(d) => &d.node_id,
        }
    }
}

/// Trait for values storable as history data.
pub trait HistoryResult: DynEncodable + Sized {}

impl HistoryResult for HistoryData {}
impl HistoryResult for HistoryModifiedData {}
impl HistoryResult for HistoryEvent {}
// impl HistoryResult for HistoryModifiedEvent {}

impl HistoryNode {
    pub(crate) fn new(
        node: HistoryReadValueId,
        is_events: bool,
        cp: Option<ContinuationPoint>,
        allocation_budget: ByteBudget,
    ) -> opcua_types::EncodingResult<Self> {
        if cp.as_ref().is_some_and(|point| {
            !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                point.allocation_budget(),
                &allocation_budget,
            )
        }) {
            return Err(StatusCode::BadInvalidArgument.into());
        }
        let scope = opcua_types::admission::DecodeScope::new(&allocation_budget);
        let mut status = StatusCode::BadNodeIdUnknown;

        let index_range = match NumericRange::parse_scoped(node.index_range.as_ref(), &scope) {
            Ok(range) => range,
            Err(error) => {
                status = StatusCode::from(error);
                if matches!(
                    status,
                    StatusCode::BadEncodingLimitsExceeded
                        | StatusCode::BadOutOfMemory
                        | StatusCode::BadInternalError
                ) {
                    return Err(status.into());
                }
                NumericRange::default()
            }
        };
        if !index_range.is_none() && is_events {
            status = StatusCode::BadIndexRangeDataMismatch;
        }

        Ok(Self {
            allocation_budget,
            node_id: node.node_id,
            index_range,
            data_encoding: node.data_encoding,
            input_continuation_point: cp,
            next_continuation_point: None,
            result: None,
            status,
        })
    }

    /// Get the node ID to read history from.
    pub fn node_id(&self) -> &NodeId {
        &self.node_id
    }

    /// Get the index range to read.
    pub fn index_range(&self) -> &NumericRange {
        &self.index_range
    }

    /// Get the specified data encoding to read.
    pub fn data_encoding(&self) -> &QualifiedName {
        &self.data_encoding
    }

    /// Get the current continuation point.
    pub fn continuation_point(&self) -> Option<&ContinuationPoint> {
        self.input_continuation_point.as_ref()
    }

    /// Get the next continuation point.
    pub fn next_continuation_point(&self) -> Option<&ContinuationPoint> {
        self.next_continuation_point.as_ref()
    }

    /// Set the next continuation point.
    pub fn set_next_continuation_point(
        &mut self,
        continuation_point: Option<ContinuationPoint>,
    ) -> opcua_types::EncodingResult<()> {
        if continuation_point.as_ref().is_some_and(|point| {
            !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
                point.allocation_budget(),
                &self.allocation_budget,
            )
        }) {
            return Err(StatusCode::BadInvalidArgument.into());
        }
        self.next_continuation_point = continuation_point;
        Ok(())
    }

    /// Set the result to some history data object.
    pub fn set_result<T: HistoryResult>(
        &mut self,
        result: ExtensionBody<T>,
    ) -> Result<(), StatusCode> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            result.allocation_budget(),
            &self.allocation_budget,
        ) {
            return Err(StatusCode::BadInvalidArgument);
        }
        self.result = Some(result.into());
        Ok(())
    }

    /// Set the result status.
    pub fn set_status(&mut self, status: StatusCode) {
        self.status = status;
    }

    /// Get the current result status.
    pub fn status(&self) -> StatusCode {
        self.status
    }
}

/// History update details for one node.
pub struct HistoryUpdateNode {
    details: Option<HistoryUpdateDetails>,
    status: StatusCode,
    operation_results: Option<Vec<StatusCode>>,
}

impl HistoryUpdateNode {
    pub(crate) fn new(details: HistoryUpdateDetails) -> Self {
        Self {
            details: Some(details),
            status: StatusCode::BadNodeIdUnknown,
            operation_results: None,
        }
    }

    pub(crate) fn rejected(status: StatusCode) -> Self {
        Self {
            details: None,
            status,
            operation_results: None,
        }
    }

    /// Set the result status of this history operation.
    pub fn set_status(&mut self, status: StatusCode) {
        self.status = status;
    }

    /// Get the current status.
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// Set the operation results. If present the length must match
    /// the length of the entries in the history update details.
    pub fn set_operation_results(&mut self, operation_results: Option<Vec<StatusCode>>) {
        self.operation_results = operation_results;
    }

    pub(crate) fn into_result(mut self) -> HistoryUpdateResult {
        // Special case reads on the server node, to return a proper error if no node manager supports it...
        if self
            .details
            .as_ref()
            .is_some_and(|details| details.node_id() == &ObjectId::Server)
            && matches!(self.status, StatusCode::BadNodeIdUnknown)
        {
            self.status = StatusCode::BadHistoryOperationUnsupported;
        }
        if self.details.is_none() {
            if self.status.is_good() {
                self.status = StatusCode::BadHistoryOperationInvalid;
            }
            self.operation_results = None;
        }
        HistoryUpdateResult {
            diagnostic_infos: None,
            status_code: self.status,
            operation_results: self.operation_results,
        }
    }

    /// Get a reference to the history update details describing the history update
    /// to execute.
    pub fn details(&self) -> Option<&HistoryUpdateDetails> {
        self.details.as_ref()
    }
}

pub(crate) struct PreparedHistoryResult {
    result: opcua_types::admission::Decoded<HistoryReadResult>,
    point: Option<ContinuationPoint>,
    retired_input: Option<ContinuationPoint>,
}

impl PreparedHistoryResult {
    pub(crate) fn register(
        self,
        session: &Arc<parking_lot::RwLock<Session>>,
        rollback: &mut crate::session::continuation_rollback::ContinuationRollback,
    ) -> opcua_types::EncodingResult<opcua_types::admission::Decoded<HistoryReadResult>> {
        let Self {
            mut result,
            point,
            retired_input,
        } = self;
        if let Some(point) = point {
            let outcome = {
                session
                    .write()
                    .history_continuation_points
                    .insert(&result.continuation_point, point)
            };
            match outcome {
                Ok(()) => rollback.remember(
                    crate::session::continuation_rollback::ContinuationKind::History,
                    &result.continuation_point,
                )?,
                Err(rejected) => {
                    let status = rejected.status;
                    drop(rejected.value);
                    if status == StatusCode::BadInvalidArgument {
                        return Err(opcua_types::Error::new(
                            status,
                            "History continuation changed allocation domain",
                        ));
                    }
                    result = result.map(|mut value| {
                        value.status_code = StatusCode::BadNoContinuationPoints;
                        value.continuation_point = ByteString::null();
                        value
                    });
                }
            }
        }
        drop(retired_input);
        Ok(result)
    }
}

// This block replaces HistoryNode::into_result inside the canonical HistoryNode impl.
// It is kept as a separate impl in the prepared input so the source edit is deterministic.
impl HistoryNode {
    pub(crate) fn prepare_result(self) -> opcua_types::EncodingResult<PreparedHistoryResult> {
        let scope = opcua_types::admission::DecodeScope::new(&self.allocation_budget);
        let id = if self.next_continuation_point.is_some() {
            let mut bytes = scope.vector::<u8>(6)?;
            bytes.resize(6, 0);
            random::bytes(&mut bytes);
            ByteString::from(bytes)
        } else {
            ByteString::null()
        };
        Ok(PreparedHistoryResult {
            result: scope.finish(HistoryReadResult {
                status_code: self.status,
                continuation_point: id,
                history_data: self.result.unwrap_or_else(ExtensionObject::null),
            }),
            point: self.next_continuation_point,
            retired_input: self.input_continuation_point,
        })
    }
}

#[cfg(test)]
mod rejected_update_tests {
    use super::*;

    #[test]
    fn rejected_history_update_never_fabricates_an_operation_or_success() {
        for status in [
            StatusCode::BadHistoryOperationInvalid,
            StatusCode::BadEncodingLimitsExceeded,
        ] {
            let mut node = HistoryUpdateNode::rejected(status);
            assert!(node.details().is_none());
            node.set_operation_results(Some(vec![StatusCode::Good]));
            let result = node.into_result();
            assert_eq!(result.status_code, status);
            assert!(result.operation_results.is_none());
        }
        let mut node = HistoryUpdateNode::rejected(StatusCode::BadHistoryOperationInvalid);
        node.set_status(StatusCode::Good);
        assert_eq!(
            node.into_result().status_code,
            StatusCode::BadHistoryOperationInvalid
        );
    }
}
