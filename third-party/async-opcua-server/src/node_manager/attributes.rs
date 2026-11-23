use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::numeric_range::NumericRange;
use opcua_types::{
    admission::{cloning::AdmittedClone, DecodeScope, Decoded},
    EncodingResult, Error,
};
use opcua_types::{
    AttributeId, DataEncoding, DataValue, DateTime, DiagnosticBits, DiagnosticInfo, NodeId,
    ReadValueId, StatusCode, WriteValue,
};

use super::IntoResult;

#[derive(Debug)]
/// Parsed and validated version of a raw ReadValueId from OPC-UA.
pub struct ParsedReadValueId {
    /// ID of the node to read from.
    pub node_id: NodeId,
    /// Attribute ID to read.
    pub attribute_id: AttributeId,
    /// Index range to read.
    pub index_range: NumericRange,
    /// Requested data encoding.
    pub data_encoding: DataEncoding,
}

impl ParsedReadValueId {
    /// Parse request range metadata in the scope retained by the actual work owner.
    pub(crate) fn parse(val: &ReadValueId, scope: &DecodeScope) -> Result<Self, StatusCode> {
        let attribute_id = AttributeId::from_u32(val.attribute_id)
            .map_err(|_| StatusCode::BadAttributeIdInvalid)?;

        Ok(Self {
            node_id: val.node_id.try_clone(scope).map_err(StatusCode::from)?,
            attribute_id,
            index_range: NumericRange::parse_scoped(val.index_range.as_ref(), scope)
                .map_err(StatusCode::from)?,
            data_encoding: DataEncoding::try_from((&val.data_encoding, scope))
                .map_err(StatusCode::from)?,
        })
    }
}

impl ParsedReadValueId {
    /// Check whether this `ParsedReadValueId` is null.
    pub fn is_null(&self) -> bool {
        self.node_id.is_null()
    }
}

impl AdmittedClone for ParsedReadValueId {
    fn try_clone(&self, scope: &DecodeScope) -> EncodingResult<Self> {
        Ok(Self {
            node_id: self.node_id.try_clone(scope)?,
            attribute_id: self.attribute_id,
            index_range: self.index_range.try_clone(scope)?,
            data_encoding: self.data_encoding.try_clone(scope)?,
        })
    }
}

impl Default for ParsedReadValueId {
    fn default() -> Self {
        Self {
            node_id: NodeId::null(),
            attribute_id: AttributeId::NodeId,
            index_range: NumericRange::default(),
            data_encoding: DataEncoding::Binary,
        }
    }
}

#[derive(Debug)]
/// Container for a single item in a `Read` service call.
pub struct ReadNode {
    node: ParsedReadValueId,
    pub(crate) result: Decoded<DataValue>,
    diagnostic_bits: DiagnosticBits,

    diagnostic_info: Option<Decoded<DiagnosticInfo>>,
}

impl ReadNode {
    /// Create a `ReadNode` from a `ReadValueId`.
    pub(crate) fn new(
        node: &ReadValueId,
        diagnostic_bits: DiagnosticBits,
        budget: &ByteBudget,
    ) -> EncodingResult<Decoded<Self>> {
        let scope = DecodeScope::new(budget);
        let mut status = StatusCode::BadNodeIdUnknown;

        let node = match ParsedReadValueId::parse(node, &scope) {
            Ok(r) => r,
            Err(e) => {
                if matches!(
                    e,
                    StatusCode::BadEncodingLimitsExceeded
                        | StatusCode::BadOutOfMemory
                        | StatusCode::BadInternalError
                ) {
                    return Err(Error::new(e, "Read request metadata admission failed"));
                }
                status = e;
                ParsedReadValueId::default()
            }
        };

        Ok(scope.finish(Self {
            node,
            result: DecodeScope::new(budget).finish(DataValue {
                status: Some(status),
                server_timestamp: Some(DateTime::now()),
                ..Default::default()
            }),
            diagnostic_bits,
            diagnostic_info: None,
        }))
    }

    /// Get the current result status code.
    pub fn status(&self) -> StatusCode {
        self.result.status()
    }

    /// Get the node/attribute pair to read.
    pub fn node(&self) -> &ParsedReadValueId {
        &self.node
    }

    /// Set the result of this read operation.
    pub fn set_result(&mut self, result: Decoded<DataValue>) -> Result<(), StatusCode> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            result.allocation_budget(),
            self.result.allocation_budget(),
        ) {
            return Err(StatusCode::BadInvalidArgument);
        }
        self.result = result;
        Ok(())
    }

    /// Set the result of this read operation to an error with no value or
    /// timestamp. Use this not if the value is an error, but if the read
    /// failed.
    pub fn set_error(&mut self, status: StatusCode) {
        self.result = DecodeScope::new(self.result.allocation_budget()).finish(DataValue {
            status: Some(status),
            server_timestamp: Some(DateTime::now()),
            ..Default::default()
        });
    }

    /// Header diagnostic bits for requesting operation-level diagnostics.
    pub fn diagnostic_bits(&self) -> DiagnosticBits {
        self.diagnostic_bits
    }

    /// Set diagnostic infos, you don't need to do this if
    /// `diagnostic_bits` are not set.
    pub fn set_diagnostic_info(
        &mut self,
        diagnostic_info: Decoded<DiagnosticInfo>,
    ) -> Result<(), StatusCode> {
        if !ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            diagnostic_info.allocation_budget(),
            self.result.allocation_budget(),
        ) {
            return Err(StatusCode::BadInvalidArgument);
        }
        self.diagnostic_info = Some(diagnostic_info);
        Ok(())
    }

    /// Transfer actual operation output owners into the admitted typed response.
    pub(crate) fn into_result(self) -> (Decoded<DataValue>, Option<Decoded<DiagnosticInfo>>) {
        let diagnostic = if self.diagnostic_bits.is_empty() {
            None
        } else {
            Some(
                self.diagnostic_info
                    .unwrap_or_else(|| {
                        DecodeScope::new(self.result.allocation_budget())
                            .finish(DiagnosticInfo::default())
                    })
                    .map(|mut info| {
                        super::utils::result::filter_diagnostic_info(
                            self.diagnostic_bits,
                            &mut info,
                        );
                        info
                    }),
            )
        };
        (self.result, diagnostic)
    }
}

#[derive(Debug, Clone)]
/// Parsed and validated version of the raw OPC-UA `WriteValue`.
pub struct ParsedWriteValue {
    /// ID of node to write to.
    pub node_id: NodeId,
    /// Attribute to write.
    pub attribute_id: AttributeId,
    /// Index range of value to write.
    pub index_range: NumericRange,
    /// Value to write.
    pub value: DataValue,
}

impl TryFrom<WriteValue> for ParsedWriteValue {
    type Error = StatusCode;
    /// Try to parse from a `WriteValue`.
    fn try_from(val: WriteValue) -> Result<Self, Self::Error> {
        let attribute_id = AttributeId::from_u32(val.attribute_id)
            .map_err(|_| StatusCode::BadAttributeIdInvalid)?;

        Ok(Self {
            node_id: val.node_id,
            attribute_id,
            index_range: val
                .index_range
                .as_ref()
                .parse::<NumericRange>()
                .map_err(StatusCode::from)?,
            value: val.value,
        })
    }
}

impl ParsedWriteValue {
    /// Check if this `ParsedWriteValue` is null.
    pub fn is_null(&self) -> bool {
        self.node_id.is_null()
    }
}

impl Default for ParsedWriteValue {
    fn default() -> Self {
        Self {
            node_id: NodeId::null(),
            attribute_id: AttributeId::NodeId,
            index_range: NumericRange::default(),
            value: DataValue::null(),
        }
    }
}

/// Container for a single item in a `Write` service call.
#[derive(Debug)]
pub struct WriteNode {
    value: ParsedWriteValue,
    diagnostic_bits: DiagnosticBits,

    status: StatusCode,
    diagnostic_info: Option<DiagnosticInfo>,
}

impl WriteNode {
    /// Create a `WriteNode` from a raw OPC-UA `WriteValue`.
    pub(crate) fn new(value: WriteValue, diagnostic_bits: DiagnosticBits) -> Self {
        let mut status = StatusCode::BadNodeIdUnknown;

        let value = match ParsedWriteValue::try_from(value) {
            Ok(r) => r,
            Err(e) => {
                status = e;
                ParsedWriteValue::default()
            }
        };

        Self {
            value,
            status,
            diagnostic_bits,
            diagnostic_info: None,
        }
    }

    /// Get the current status.
    pub fn status(&self) -> StatusCode {
        self.status
    }

    /// Set the status code result of this operation.
    pub fn set_status(&mut self, status: StatusCode) {
        self.status = status;
    }

    /// Get the value to write.
    pub fn value(&self) -> &ParsedWriteValue {
        &self.value
    }

    /// Header diagnostic bits for requesting operation-level diagnostics.
    pub fn diagnostic_bits(&self) -> DiagnosticBits {
        self.diagnostic_bits
    }

    /// Set diagnostic infos, you don't need to do this if
    /// `diagnostic_bits` are not set.
    pub fn set_diagnostic_info(&mut self, diagnostic_info: DiagnosticInfo) {
        self.diagnostic_info = Some(diagnostic_info);
    }
}

impl IntoResult for WriteNode {
    type Result = StatusCode;

    fn into_result(self) -> (Self::Result, Option<DiagnosticInfo>) {
        (self.status(), self.diagnostic_info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opcua_types::Variant;

    #[test]
    fn invalid_ranges_remain_operation_errors_for_reads_and_writes() {
        for input in ["3:2", "1:1", "+1", "0,,1"] {
            let raw = ReadValueId {
                node_id: NodeId::new(1, 42),
                attribute_id: AttributeId::Value as u32,
                index_range: input.into(),
                ..Default::default()
            };
            let budget = {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                    .expect("test budget admission")
            };
            let read = ReadNode::new(&raw, DiagnosticBits::empty(), &budget)
                .expect("read operation fixture");
            assert_eq!(read.status(), StatusCode::BadIndexRangeInvalid);
            assert!(read.node().is_null());
            let raw = WriteValue {
                node_id: NodeId::new(1, 42),
                attribute_id: AttributeId::Value as u32,
                index_range: input.into(),
                value: DataValue::value_only(Variant::Int32(7)),
            };
            let write = WriteNode::new(raw, DiagnosticBits::empty());
            assert_eq!(write.status(), StatusCode::BadIndexRangeInvalid);
        }
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(4096).expect("test quota total"))
                .expect("test budget admission")
        };
        let scope = DecodeScope::new(&budget);
        let parsed = ParsedReadValueId::parse(
            &ReadValueId {
                node_id: NodeId::new(1, 42),
                attribute_id: AttributeId::Value as u32,
                index_range: "1:2,0:1".into(),
                ..Default::default()
            },
            &scope,
        )
        .expect("valid range parameter fixture");
        assert_eq!(parsed.index_range.to_string(), "1:2,0:1");
    }
}
