//! Checked Part4 scalar numeric conversions use no heap-backed intermediate values.

use crate::VariantScalarTypeId::{
    Boolean, Byte, Double, Float, Int16, Int32, Int64, SByte, StatusCode, UInt16, UInt32, UInt64,
};
use crate::{array::values::Ref, Variant, VariantScalarTypeId};

#[derive(Clone, Copy)]
enum Number {
    Signed(i64),
    Unsigned(u64),
    Float(f64),
    Boolean(bool),
    Status(u32),
}

fn value(source: &Ref<'_>) -> Option<Number> {
    Some(match source {
        Ref::SByte(value) => Number::Signed(i64::from(**value)),
        Ref::Int16(value) => Number::Signed(i64::from(**value)),
        Ref::Int32(value) => Number::Signed(i64::from(**value)),
        Ref::Int64(value) => Number::Signed(**value),
        Ref::Byte(value) => Number::Unsigned(u64::from(**value)),
        Ref::UInt16(value) => Number::Unsigned(u64::from(**value)),
        Ref::UInt32(value) => Number::Unsigned(u64::from(**value)),
        Ref::UInt64(value) => Number::Unsigned(**value),
        Ref::Boolean(value) => Number::Boolean(**value),
        Ref::Float(value) => Number::Float(f64::from(**value)),
        Ref::Double(value) => Number::Float(**value),
        Ref::StatusCode(value) => Number::Status(value.bits()),
        _ => return None,
    })
}

fn implicit(source: VariantScalarTypeId, target: VariantScalarTypeId) -> bool {
    match source {
        Boolean => matches!(
            target,
            Byte | SByte | Int16 | UInt16 | Int32 | UInt32 | Int64 | UInt64 | Float | Double
        ),
        Byte => matches!(
            target,
            SByte | Int16 | UInt16 | Int32 | UInt32 | Int64 | UInt64 | Float | Double
        ),
        SByte => matches!(
            target,
            Int16 | UInt16 | Int32 | UInt32 | Int64 | UInt64 | Float | Double
        ),
        Int16 => matches!(target, Int32 | UInt32 | Int64 | UInt64 | Float | Double),
        UInt16 => matches!(
            target,
            Int16 | Int32 | UInt32 | Int64 | UInt64 | Float | Double | StatusCode
        ),
        Int32 => matches!(target, Int64 | UInt64 | Float | Double),
        UInt32 => matches!(target, Int64 | UInt64 | Float | Double),
        Int64 => matches!(target, Float | Double),
        UInt64 => matches!(target, Int64 | Float | Double),
        Float => target == Double,
        _ => false,
    }
}

fn explicit(source: VariantScalarTypeId, target: VariantScalarTypeId) -> bool {
    if source == StatusCode {
        return matches!(target, Int16 | UInt16 | Int32 | UInt32 | Int64 | UInt64);
    }
    if target == StatusCode {
        // The Part4 prose defines the top16-bit interpretation for both signed/unsigned16.
        return matches!(source, Int16 | UInt16 | Int32 | UInt32 | Int64 | UInt64);
    }
    matches!(
        source,
        Boolean | Byte | SByte | Int16 | UInt16 | Int32 | UInt32 | Int64 | UInt64 | Float | Double
    ) && matches!(
        target,
        Boolean | Byte | SByte | Int16 | UInt16 | Int32 | UInt32 | Int64 | UInt64 | Float | Double
    )
}

pub(super) fn convert(
    source: &Ref<'_>,
    target: VariantScalarTypeId,
    allow_explicit: bool,
) -> Option<Variant> {
    let source_kind = super::kind(source);
    if !implicit(source_kind, target) && !(allow_explicit && explicit(source_kind, target)) {
        return None;
    }
    let source = value(source)?;
    if let Number::Status(bits) = source {
        return Some(match target {
            VariantScalarTypeId::Int16 => Variant::Int16((bits >> 16) as u16 as i16),
            VariantScalarTypeId::UInt16 => Variant::UInt16((bits >> 16) as u16),
            VariantScalarTypeId::Int32 => Variant::Int32(bits as i32),
            VariantScalarTypeId::UInt32 => Variant::UInt32(bits),
            VariantScalarTypeId::Int64 => Variant::Int64(i64::from(bits)),
            VariantScalarTypeId::UInt64 => Variant::UInt64(u64::from(bits)),
            _ => return None,
        });
    }
    if target == VariantScalarTypeId::StatusCode {
        let bits = match (source_kind, source) {
            (VariantScalarTypeId::Int16, Number::Signed(value)) => {
                u32::from(value as i16 as u16) << 16
            }
            (VariantScalarTypeId::UInt16, Number::Unsigned(value)) => u32::from(value as u16) << 16,
            (VariantScalarTypeId::Int32, Number::Signed(value)) => value as i32 as u32,
            (_, Number::Unsigned(value)) => u32::try_from(value).ok()?,
            (_, Number::Signed(value)) => u32::try_from(value).ok()?,
            _ => return None,
        };
        return Some(Variant::StatusCode(crate::StatusCode::from(bits)));
    }
    Some(match target {
        VariantScalarTypeId::Boolean => Variant::Boolean(match source {
            Number::Signed(value) => value != 0,
            Number::Unsigned(value) => value != 0,
            Number::Float(value) => value != 0.0,
            Number::Boolean(value) => value,
            Number::Status(_) => return None,
        }),
        VariantScalarTypeId::SByte => Variant::SByte(i8::try_from(signed(source, 8)?).ok()?),
        VariantScalarTypeId::Int16 => Variant::Int16(i16::try_from(signed(source, 16)?).ok()?),
        VariantScalarTypeId::Int32 => Variant::Int32(i32::try_from(signed(source, 32)?).ok()?),
        VariantScalarTypeId::Int64 => Variant::Int64(signed(source, 64)?),
        VariantScalarTypeId::Byte => Variant::Byte(u8::try_from(unsigned(source, 8)?).ok()?),
        VariantScalarTypeId::UInt16 => Variant::UInt16(u16::try_from(unsigned(source, 16)?).ok()?),
        VariantScalarTypeId::UInt32 => Variant::UInt32(u32::try_from(unsigned(source, 32)?).ok()?),
        VariantScalarTypeId::UInt64 => Variant::UInt64(unsigned(source, 64)?),
        VariantScalarTypeId::Double => Variant::Double(float(source)?),
        VariantScalarTypeId::Float => {
            let value = float(source)?;
            if value.is_finite() && value.abs() > f64::from(f32::MAX) {
                return None;
            }
            Variant::Float(value as f32)
        }
        _ => return None,
    })
}

fn signed(source: Number, bits: u32) -> Option<i64> {
    let bound = 1i128 << (bits - 1);
    let value = match source {
        Number::Signed(value) => i128::from(value),
        Number::Unsigned(value) => i128::from(value),
        Number::Boolean(value) => i128::from(value),
        Number::Float(value) => {
            if !value.is_finite() {
                return None;
            }
            let rounded = (value + 0.5).trunc();
            // The exact exclusive power-of-two boundary avoids a rounded i64::MAX as f64.
            let limit = bound as f64;
            if rounded < -limit || rounded >= limit {
                return None;
            }
            return Some(rounded as i64);
        }
        Number::Status(_) => return None,
    };
    if value < -bound || value >= bound {
        return None;
    }
    i64::try_from(value).ok()
}

fn unsigned(source: Number, bits: u32) -> Option<u64> {
    let limit = 1u128 << bits;
    let value = match source {
        Number::Signed(value) => u128::try_from(value).ok()?,
        Number::Unsigned(value) => u128::from(value),
        Number::Boolean(value) => u128::from(value),
        Number::Float(value) => {
            if !value.is_finite() || value < 0.0 {
                return None;
            }
            let rounded = (value + 0.5).trunc();
            if rounded < 0.0 || rounded >= limit as f64 {
                return None;
            }
            return Some(rounded as u64);
        }
        Number::Status(_) => return None,
    };
    if value >= limit {
        return None;
    }
    u64::try_from(value).ok()
}

fn float(source: Number) -> Option<f64> {
    Some(match source {
        Number::Signed(value) => value as f64,
        Number::Unsigned(value) => value as f64,
        Number::Boolean(value) => f64::from(value),
        Number::Float(value) => value,
        Number::Status(_) => return None,
    })
}
