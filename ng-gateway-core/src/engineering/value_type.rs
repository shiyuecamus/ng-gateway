//! Context-free observed primitive conversion at the actual protocol/business boundary.

use ng_gateway_domain::error::engineering::EngineeringError;
use ng_gateway_models::value::data_type::DataType;
use ng_proto_iec61850::engineering::MmsScalar;

/// Native observed facts are converted without inventing declared CDC semantics.
pub(super) struct ObservedScalar(pub MmsScalar);
impl TryFrom<ObservedScalar> for DataType {
    type Error = EngineeringError;
    fn try_from(ObservedScalar(kind): ObservedScalar) -> Result<Self, Self::Error> {
        Ok(match kind {
            MmsScalar::Boolean => DataType::Boolean,
            MmsScalar::Signed(1..=8) => DataType::Int8,
            MmsScalar::Signed(9..=16) => DataType::Int16,
            MmsScalar::Signed(17..=32) => DataType::Int32,
            MmsScalar::Signed(33..=64) => DataType::Int64,
            MmsScalar::Signed(65..=128) => DataType::Int128,
            MmsScalar::Unsigned(1..=8) => DataType::UInt8,
            MmsScalar::Unsigned(9..=16) => DataType::UInt16,
            MmsScalar::Unsigned(17..=32) => DataType::UInt32,
            MmsScalar::Unsigned(33..=64) => DataType::UInt64,
            MmsScalar::FloatingPoint {
                format_width: 32,
                exponent_width: 8,
            } => DataType::Float32,
            MmsScalar::FloatingPoint {
                format_width: 64,
                exponent_width: 11,
            } => DataType::Float64,
            MmsScalar::VisibleString(_) | MmsScalar::MmsString(_) => DataType::String,
            MmsScalar::BitString(_) | MmsScalar::OctetString(_) | MmsScalar::BinaryTime { .. } => {
                DataType::Binary
            }
            MmsScalar::UtcTime => DataType::Timestamp,
            _ => {
                return Err(invalid(
                    "observed MMS primitive is not a supported gateway scalar",
                ))
            }
        })
    }
}
fn invalid(reason: &str) -> EngineeringError {
    EngineeringError::InvalidInput(reason.into())
}
