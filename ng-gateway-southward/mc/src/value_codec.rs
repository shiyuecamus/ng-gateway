//! Gateway value adaptation over complete native MC bit or word observations.

use bytes::{Bytes, BytesMut};
use ng_gateway_models::value::{data_type::DataType, NGValue, NGValueCastError};
use ng_gateway_sdk::error::{DriverError, DriverResult};
use ng_proto_mc::device::{Address, Unit};
use std::{alloc::Layout, str as std_str, sync::Arc};

/// Exact gateway scalar representation; transforms are owned by Core for downlink values.
pub struct McCodec;

impl McCodec {
    /// Bound UTF-8 Arc construction before projection; native numeric values allocate no backing.
    pub fn projection_heap_bytes(data_type: DataType, payload_bytes: usize) -> DriverResult<usize> {
        if data_type != DataType::String {
            return Ok(0);
        }
        Layout::new::<[usize; 2]>()
            .extend(
                Layout::array::<u8>(payload_bytes)
                    .map_err(|_| invalid("String layout exceeds address space"))?,
            )
            .map(|(layout, _)| layout.pad_to_align().size())
            .map_err(|_| invalid("String Arc layout exceeds address space"))
    }

    /// Determine the complete native observation shape before planning.
    pub fn value_bytes(
        address: Address,
        data_type: DataType,
        string_len: Option<u16>,
    ) -> DriverResult<u16> {
        if address.device.unit() == Unit::Bit || address.bit.is_some() {
            if data_type != DataType::Boolean {
                return Err(invalid("bit observations require Boolean"));
            }
            return Ok(1);
        }
        let size = match data_type {
            DataType::Boolean
            | DataType::Int8
            | DataType::UInt8
            | DataType::Int16
            | DataType::UInt16 => 2,
            DataType::Int32 | DataType::UInt32 | DataType::Float32 => 4,
            DataType::Int64 | DataType::UInt64 | DataType::Float64 => 8,
            DataType::String => {
                let size = string_len
                    .filter(|size| *size > 0)
                    .ok_or_else(|| invalid("String requires a positive stringLenBytes"))?;
                size.checked_add(size % 2)
                    .ok_or_else(|| invalid("String word footprint exceeds u16"))?
            }
            DataType::Binary | DataType::Timestamp | DataType::Int128 => {
                return Err(invalid(
                    "data type has no configured MC wire representation",
                ))
            }
        };
        if address.device.unit() == Unit::DoubleWord && size != 4 {
            return Err(invalid("DWORD device requires one four-byte value"));
        }
        Ok(size)
    }

    /// Encode a whole memory value without numeric narrowing or partial word writes.
    pub fn encode(
        address: Address,
        data_type: DataType,
        string_len: Option<u16>,
        value: &NGValue,
    ) -> DriverResult<Bytes> {
        let size = Self::value_bytes(address, data_type, string_len)?;
        if data_type == DataType::Boolean {
            let value = Self::boolean(value)?;
            return Ok(if size == 1 {
                Bytes::copy_from_slice(&[u8::from(value)])
            } else {
                Bytes::copy_from_slice(&u16::from(value).to_le_bytes())
            });
        }
        if matches!(
            data_type,
            DataType::Int8
                | DataType::UInt8
                | DataType::Int16
                | DataType::UInt16
                | DataType::Int32
                | DataType::UInt32
                | DataType::Int64
                | DataType::UInt64
        ) {
            Self::require_integral(value)?;
        }
        let cast_error = |error: NGValueCastError| {
            invalid(&format!(
                "value is outside its wire representation: {error}"
            ))
        };
        let bytes = match data_type {
            DataType::Int8 => i16::from(i8::try_from(value).map_err(cast_error)?)
                .to_le_bytes()
                .to_vec(),
            DataType::UInt8 => u16::from(u8::try_from(value).map_err(cast_error)?)
                .to_le_bytes()
                .to_vec(),
            DataType::Int16 => i16::try_from(value)
                .map_err(cast_error)?
                .to_le_bytes()
                .to_vec(),
            DataType::UInt16 => u16::try_from(value)
                .map_err(cast_error)?
                .to_le_bytes()
                .to_vec(),
            DataType::Int32 => i32::try_from(value)
                .map_err(cast_error)?
                .to_le_bytes()
                .to_vec(),
            DataType::UInt32 => u32::try_from(value)
                .map_err(cast_error)?
                .to_le_bytes()
                .to_vec(),
            DataType::Int64 => i64::try_from(value)
                .map_err(cast_error)?
                .to_le_bytes()
                .to_vec(),
            DataType::UInt64 => u64::try_from(value)
                .map_err(cast_error)?
                .to_le_bytes()
                .to_vec(),
            DataType::Float32 => {
                let value = f32::try_from(value).map_err(cast_error)?;
                if !value.is_finite() {
                    return Err(invalid("Float32 requires a finite representable value"));
                }
                value.to_le_bytes().to_vec()
            }
            DataType::Float64 => {
                let value = f64::try_from(value).map_err(cast_error)?;
                if !value.is_finite() {
                    return Err(invalid("Float64 requires a finite value"));
                }
                value.to_le_bytes().to_vec()
            }
            DataType::String => {
                let NGValue::String(value) = value else {
                    return Err(invalid("String requires a string value"));
                };
                let capacity = string_len.ok_or_else(|| invalid("String length is absent"))?;
                if value.len() > usize::from(capacity) || value.as_bytes().contains(&0) {
                    return Err(invalid(
                        "String exceeds configured UTF-8 bytes or contains NUL",
                    ));
                }
                let mut bytes = BytesMut::zeroed(usize::from(size));
                bytes[..value.len()].copy_from_slice(value.as_bytes());
                return Ok(bytes.freeze());
            }
            _ => return Err(invalid("unsupported MC value shape")),
        };
        Ok(Bytes::from(bytes))
    }

    /// Decode only a complete native observation; malformed values never become zero success.
    pub fn decode(
        address: Address,
        data_type: DataType,
        string_len: Option<u16>,
        payload: &[u8],
    ) -> DriverResult<NGValue> {
        let size = Self::value_bytes(address, data_type, string_len)?;
        if payload.len() != usize::from(size) {
            return Err(invalid("response has an incorrect native scalar footprint"));
        }
        let value = match data_type {
            DataType::Boolean => {
                let value = if size == 1 {
                    u16::from(payload[0])
                } else {
                    u16::from_le_bytes([payload[0], payload[1]])
                };
                if value > 1 {
                    return Err(invalid("Boolean observation is not exactly 0/1"));
                }
                NGValue::Boolean(value == 1)
            }
            DataType::Int8 => NGValue::Int8(
                i8::try_from(i16::from_le_bytes(array(payload)?))
                    .map_err(|_| invalid("whole word is outside Int8"))?,
            ),
            DataType::UInt8 => NGValue::UInt8(
                u8::try_from(u16::from_le_bytes(array(payload)?))
                    .map_err(|_| invalid("whole word is outside UInt8"))?,
            ),
            DataType::Int16 => NGValue::Int16(i16::from_le_bytes(array(payload)?)),
            DataType::UInt16 => NGValue::UInt16(u16::from_le_bytes(array(payload)?)),
            DataType::Int32 => NGValue::Int32(i32::from_le_bytes(array(payload)?)),
            DataType::UInt32 => NGValue::UInt32(u32::from_le_bytes(array(payload)?)),
            DataType::Int64 => NGValue::Int64(i64::from_le_bytes(array(payload)?)),
            DataType::UInt64 => NGValue::UInt64(u64::from_le_bytes(array(payload)?)),
            DataType::Float32 => {
                let value = f32::from_le_bytes(array(payload)?);
                if !value.is_finite() {
                    return Err(invalid("nonfinite Float32 observation"));
                }
                NGValue::Float32(value)
            }
            DataType::Float64 => {
                let value = f64::from_le_bytes(array(payload)?);
                if !value.is_finite() {
                    return Err(invalid("nonfinite Float64 observation"));
                }
                NGValue::Float64(value)
            }
            DataType::String => {
                let capacity =
                    usize::from(string_len.ok_or_else(|| invalid("String length is absent"))?);
                if payload[capacity..].iter().any(|byte| *byte != 0) {
                    return Err(invalid("nonzero String word padding"));
                }
                let end = payload[..capacity]
                    .iter()
                    .position(|byte| *byte == 0)
                    .unwrap_or(capacity);
                if payload[end..].iter().any(|byte| *byte != 0) {
                    return Err(invalid("nonzero bytes after String terminator"));
                }
                NGValue::String(Arc::from(
                    std_str::from_utf8(&payload[..end])
                        .map_err(|_| invalid("String is not valid UTF-8"))?,
                ))
            }
            _ => return Err(invalid("unsupported MC value shape")),
        };
        Ok(value)
    }

    /// Prevent SDK casts from rounding a fractional or out-of-range integer request.
    fn require_integral(value: &NGValue) -> DriverResult<()> {
        let number = match value {
            NGValue::Float32(value) => Some(f64::from(*value)),
            NGValue::Float64(value) => Some(*value),
            NGValue::String(value) => {
                if value.parse::<i128>().is_err() && value.parse::<u128>().is_err() {
                    return Err(invalid("integer string requires exact integer syntax"));
                }
                None
            }
            _ => None,
        };
        if number.is_some_and(|number| !number.is_finite() || number.fract() != 0.0) {
            return Err(invalid("integer wire value must be finite and integral"));
        }
        Ok(())
    }

    /// Accept an explicit Boolean or an exact native zero/one value.
    fn boolean(value: &NGValue) -> DriverResult<bool> {
        match value {
            NGValue::Boolean(value) => Ok(*value),
            NGValue::String(value) if value.eq_ignore_ascii_case("true") => Ok(true),
            NGValue::String(value) if value.eq_ignore_ascii_case("false") => Ok(false),
            _ => {
                let number =
                    f64::try_from(value).map_err(|_| invalid("Boolean requires bool or 0/1"))?;
                if number != 0.0 && number != 1.0 {
                    return Err(invalid("Boolean requires exactly 0/1"));
                }
                Ok(number == 1.0)
            }
        }
    }
}

/// Convert an already footprint-qualified scalar into its fixed native array.
fn array<const N: usize>(payload: &[u8]) -> DriverResult<[u8; N]> {
    payload
        .try_into()
        .map_err(|_| invalid("incorrect native scalar width"))
}

/// Adapter validation is reported before governed physical dispatch.
fn invalid(message: &str) -> DriverError {
    DriverError::ValidationError(format!("MC value: {message}"))
}
