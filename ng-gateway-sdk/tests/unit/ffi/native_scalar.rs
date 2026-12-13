//! Native values retain their exact discriminant, bits and receiving allowance.

use super::NgScalarValue;
use crate::{
    admission::ByteBudget,
    ffi::abi::{
        NG_SCALAR_BINARY, NG_SCALAR_BOOLEAN, NG_SCALAR_F32, NG_SCALAR_F64, NG_SCALAR_I128,
        NG_SCALAR_I16, NG_SCALAR_I32, NG_SCALAR_I64, NG_SCALAR_I8, NG_SCALAR_TEXT,
        NG_SCALAR_TIMESTAMP, NG_SCALAR_U16, NG_SCALAR_U32, NG_SCALAR_U64, NG_SCALAR_U8,
        NG_STATUS_INVALID_BUFFER, NG_STATUS_RESOURCE_LIMIT,
    },
};

use ng_gateway_models::value::{binary::BinaryValue, NGValue};
use std::{error::Error as StdError, sync::Arc};

#[test]
fn native_scalar_receives_exact_bits_and_returns_original_credit() -> Result<(), Box<dyn StdError>>
{
    let original = ByteBudget::try_new(64 * 1024)?;
    let base = original.used_bytes();
    for (value, tag) in [
        (NGValue::Boolean(true), NG_SCALAR_BOOLEAN),
        (NGValue::Int8(i8::MIN), NG_SCALAR_I8),
        (NGValue::UInt8(u8::MAX), NG_SCALAR_U8),
        (NGValue::Int16(i16::MIN), NG_SCALAR_I16),
        (NGValue::UInt16(u16::MAX), NG_SCALAR_U16),
        (NGValue::Int32(i32::MIN), NG_SCALAR_I32),
        (NGValue::UInt32(u32::MAX), NG_SCALAR_U32),
        (NGValue::Int64(i64::MIN), NG_SCALAR_I64),
        (NGValue::UInt64(u64::MAX), NG_SCALAR_U64),
        (NGValue::Int128(i128::MIN), NG_SCALAR_I128),
        (NGValue::Timestamp(-1), NG_SCALAR_TIMESTAMP),
        (NGValue::Float32(f32::from_bits(0x7fc0_2345)), NG_SCALAR_F32),
        (
            NGValue::Float64(f64::from_bits(0x20fd_5db4_3a77_6693)),
            NG_SCALAR_F64,
        ),
        (NGValue::Float64(-0.0), NG_SCALAR_F64),
        (
            NGValue::Float64(f64::from_bits(0x7ff8_0000_0023_4567)),
            NG_SCALAR_F64,
        ),
        (NGValue::String(Arc::from("点位\0⚡")), NG_SCALAR_TEXT),
        (NGValue::String(Arc::from("")), NG_SCALAR_TEXT),
        (
            NGValue::Binary(BinaryValue::from(&[0, 127, 255])),
            NG_SCALAR_BINARY,
        ),
        (NGValue::Binary(BinaryValue::default()), NG_SCALAR_BINARY),
    ] {
        let raw = NgScalarValue::borrow(&value);
        assert_eq!(raw.data_type, tag);
        // SAFETY: The original value remains live and immutable through this synchronous copy.
        let received = unsafe { raw.receive(&original) }
            .map_err(|status| format!("scalar receive status {status}"))?;
        let round_trip = NgScalarValue::borrow(&received);
        assert_eq!(round_trip.inline_bytes, raw.inline_bytes);
        assert_eq!(round_trip.data_type, tag);
        if !raw.dynamic.is_absent() {
            assert_eq!(&*received, &value);
        }
        assert_eq!(
            original.used_bytes() - base,
            value
                .retained_heap_bytes()
                .ok_or("unrepresentable value size")?
        );
        drop(received);
        assert_eq!(original.used_bytes(), base);
    }
    Ok(())
}

#[test]
fn native_scalar_refuses_noncanonical_values_and_unadmitted_dynamic_copy(
) -> Result<(), Box<dyn StdError>> {
    let original = ByteBudget::try_new(8192)?;
    let base = original.used_bytes();
    let mut raw = NgScalarValue::borrow(&NGValue::Boolean(false));
    raw.inline_bytes[0] = 2;
    // SAFETY: Inline values do not borrow any raw backing.
    assert!(matches!(
        // SAFETY: The fixture retains the scalar payload for the duration of the validation.
        unsafe { raw.receive(&original) },
        Err(NG_STATUS_INVALID_BUFFER)
    ));
    raw.inline_bytes[0] = 0;
    raw.inline_bytes[15] = 1;
    // SAFETY: Inline values do not borrow any raw backing.
    assert!(matches!(
        // SAFETY: The descriptor uses live fixture storage even on this invalid tag path.
        unsafe { raw.receive(&original) },
        Err(NG_STATUS_INVALID_BUFFER)
    ));
    let value = NGValue::Binary(BinaryValue::from(&[0, 1, 2]));
    let raw = NgScalarValue::borrow(&value);
    let pressure = original
        .reserve(original.limit() - base)
        .ok_or("missing pressure fixture")?;
    // SAFETY: The original bytes remain borrowed and live through the refusal.
    assert!(matches!(
        // SAFETY: The payload is borrowed from the fixture until the quota refusal returns.
        unsafe { raw.receive(&original) },
        Err(NG_STATUS_RESOURCE_LIMIT)
    ));
    assert_eq!(original.used_bytes(), original.limit());
    drop(pressure);
    // SAFETY: The original bytes remain borrowed and live through the retry.
    let value = unsafe { raw.receive(&original) }
        .map_err(|status| format!("scalar retry status {status}"))?;
    assert!(matches!(&*value, NGValue::Binary(bytes) if bytes.as_ref() == [0, 1, 2]));
    drop(value);
    assert_eq!(original.used_bytes(), base);
    Ok(())
}
