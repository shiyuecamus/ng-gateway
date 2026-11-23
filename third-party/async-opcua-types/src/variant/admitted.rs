//! Standard typed projections retain original credit and admit new boxes before factories.

use super::Variant;
use crate::{
    admission::{cloning::AdmittedClone, DecodeScope, Decoded},
    array::{values::Ref, Array},
    data_value::DataValue,
    encoding::{EncodingResult, Error},
    extension_object::ExtensionObject,
    localized_text::LocalizedText,
    node_id::NodeId,
    qualified_name::QualifiedName,
};

/// Materialize a borrowed native scalar only after its concrete backing is admitted.
/// Callers retain the source owner while this output consumes its original-domain scope.
impl TryFrom<(Ref<'_>, DecodeScope)> for Decoded<Variant> {
    type Error = Error;

    fn try_from((value, scope): (Ref<'_>, DecodeScope)) -> EncodingResult<Self> {
        let value = match value {
            Ref::Boolean(value) => Variant::Boolean(*value),
            Ref::SByte(value) => Variant::SByte(*value),
            Ref::Byte(value) => Variant::Byte(*value),
            Ref::Int16(value) => Variant::Int16(*value),
            Ref::UInt16(value) => Variant::UInt16(*value),
            Ref::Int32(value) => Variant::Int32(*value),
            Ref::UInt32(value) => Variant::UInt32(*value),
            Ref::Int64(value) => Variant::Int64(*value),
            Ref::UInt64(value) => Variant::UInt64(*value),
            Ref::Float(value) => Variant::Float(*value),
            Ref::Double(value) => Variant::Double(*value),
            Ref::StatusCode(value) => Variant::StatusCode(*value),
            Ref::String(value) => Variant::String(value.try_clone(&scope)?),
            Ref::ByteString(value) => Variant::ByteString(value.try_clone(&scope)?),
            Ref::XmlElement(value) => Variant::XmlElement(value.try_clone(&scope)?),
            Ref::DateTime(value) => {
                scope.reserve_array::<crate::DateTime>(1)?;
                Variant::DateTime(Box::new(value.try_clone(&scope)?))
            }
            Ref::Guid(value) => {
                scope.reserve_array::<crate::Guid>(1)?;
                Variant::Guid(Box::new(value.try_clone(&scope)?))
            }
            Ref::NodeId(value) => {
                scope.reserve_array::<crate::NodeId>(1)?;
                Variant::NodeId(Box::new(value.try_clone(&scope)?))
            }
            Ref::ExpandedNodeId(value) => {
                scope.reserve_array::<crate::ExpandedNodeId>(1)?;
                Variant::ExpandedNodeId(Box::new(value.try_clone(&scope)?))
            }
            Ref::QualifiedName(value) => {
                scope.reserve_array::<crate::QualifiedName>(1)?;
                Variant::QualifiedName(Box::new(value.try_clone(&scope)?))
            }
            Ref::LocalizedText(value) => {
                scope.reserve_array::<crate::LocalizedText>(1)?;
                Variant::LocalizedText(Box::new(value.try_clone(&scope)?))
            }
            Ref::DataValue(value) => {
                scope.reserve_array::<crate::DataValue>(1)?;
                Variant::DataValue(Box::new(value.try_clone(&scope)?))
            }
            Ref::DiagnosticInfo(value) => {
                scope.reserve_array::<crate::DiagnosticInfo>(1)?;
                Variant::DiagnosticInfo(Box::new(value.try_clone(&scope)?))
            }
            Ref::ExtensionObject(value) => Variant::ExtensionObject(value.clone()),
            Ref::Variant(value) => value.try_clone(&scope)?,
        };
        Ok(scope.finish(value))
    }
}

impl From<Decoded<Variant>> for Decoded<DataValue> {
    fn from(value: Decoded<Variant>) -> Self {
        value.map(DataValue::from)
    }
}

impl TryFrom<&Decoded<DataValue>> for Decoded<DataValue> {
    type Error = Error;

    fn try_from(value: &Decoded<DataValue>) -> EncodingResult<Self> {
        let scope = DecodeScope::new(value.allocation_budget());
        let copy = value.as_ref().try_clone(&scope)?;
        Ok(scope.finish(copy))
    }
}

macro_rules! inline_value {
    ($($value:ty => $variant:ident),* $(,)?) => {$(
        impl From<Decoded<$value>> for Decoded<Variant> {
            fn from(value: Decoded<$value>) -> Self {
                value.map(Variant::$variant)
            }
        }
    )*};
}

inline_value!(
    bool => Boolean,
    u8 => Byte,
    u32 => UInt32,
    i32 => Int32,
    f64 => Double,
    ExtensionObject => ExtensionObject,
);

macro_rules! boxed_value {
    ($($value:ty => $variant:ident),* $(,)?) => {$(
        impl TryFrom<Decoded<$value>> for Decoded<Variant> {
            type Error = Error;

            fn try_from(mut value: Decoded<$value>) -> EncodingResult<Self> {
                value.reserve_array::<$value>(1)
                    .map_err(|status| Error::new(status, "Variant box exceeds original admission"))?;
                Ok(value.map(|value| Variant::$variant(Box::new(value))))
            }
        }

        impl TryFrom<&Decoded<$value>> for Decoded<Variant> {
            type Error = Error;

            fn try_from(value: &Decoded<$value>) -> EncodingResult<Self> {
                let scope = DecodeScope::new(value.allocation_budget());
                scope.reserve_array::<$value>(1)?;
                let copy = value.as_ref().try_clone(&scope)?;
                Ok(scope.finish(Variant::$variant(Box::new(copy))))
            }
        }

        impl TryFrom<&Decoded<$value>> for Decoded<DataValue> {
            type Error = Error;

            fn try_from(value: &Decoded<$value>) -> EncodingResult<Self> {
                Decoded::<Variant>::try_from(value).map(Self::from)
            }
        }
    )*};
}

boxed_value!(NodeId => NodeId, QualifiedName => QualifiedName, LocalizedText => LocalizedText);

impl TryFrom<&Decoded<Vec<u32>>> for Decoded<Variant> {
    type Error = Error;

    fn try_from(value: &Decoded<Vec<u32>>) -> EncodingResult<Self> {
        let scope = DecodeScope::new(value.allocation_budget());
        scope.reserve_array::<Array>(1)?;
        let copy = value.as_ref().try_clone(&scope)?;
        Ok(scope.finish(Variant::Array(Box::new(Array::from(copy)))))
    }
}

impl TryFrom<&Decoded<Vec<u32>>> for Decoded<DataValue> {
    type Error = Error;

    fn try_from(value: &Decoded<Vec<u32>>) -> EncodingResult<Self> {
        Decoded::<Variant>::try_from(value).map(Self::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StatusCode;
    use ng_gateway_runtime::admission::ByteBudget;
    use std::mem::size_of;

    #[test]
    fn borrowed_variant_projection_keeps_the_actual_native_storage() -> EncodingResult<()> {
        let source = Variant::NodeId(Box::new(NodeId::new(2, "borrowed source")));
        let Ref::NodeId(borrowed) = Ref::from(&source) else {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Missing borrowed native identifier",
            ));
        };
        let Variant::NodeId(original) = &source else {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Source identifier changed kind",
            ));
        };
        assert!(std::ptr::eq(borrowed, original.as_ref()));
        let array = Variant::from(vec![1u32, 2]);
        let Ref::Variant(borrowed) = Ref::from(&array) else {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Array lost its actual variant view",
            ));
        };
        assert!(std::ptr::eq(borrowed, &array));
        Ok(())
    }

    #[test]
    fn borrowed_native_scalar_box_and_backing_are_admitted_before_copy_and_recover(
    ) -> EncodingResult<()> {
        let source = NodeId::new(2, "retained scalar");
        let bytes = std::mem::size_of::<NodeId>() + "retained scalar".len();
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(bytes).expect("test quota total"))
                .expect("test budget admission")
        };
        let result =
            Decoded::<Variant>::try_from((Ref::NodeId(&source), DecodeScope::new(&budget)))?;
        assert_eq!(
            budget.used_bytes(),
            bytes + ByteBudget::control_bytes().expect("root layout")
        );
        assert!(
            matches!(Decoded::<Variant>::try_from((Ref::NodeId(&source), DecodeScope::new(&budget))), Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        let Variant::NodeId(copy) = result.as_ref() else {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Missing admitted scalar identifier",
            ));
        };
        assert_eq!(copy.as_ref(), &source);
        let (crate::Identifier::String(copy), crate::Identifier::String(original)) =
            (&copy.identifier, &source.identifier)
        else {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Identifier kind changed during scoped clone",
            ));
        };
        assert_ne!(copy.as_ref().as_ptr(), original.as_ref().as_ptr());
        drop(result);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        drop(Decoded::<Variant>::try_from((
            Ref::NodeId(&source),
            DecodeScope::new(&budget),
        ))?);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn borrowed_native_timestamp_keeps_typed_precision_without_wire_roundtrip() -> EncodingResult<()>
    {
        let source = crate::DateTime::parse_from_rfc3339("2026-10-18T01:02:03.123456789Z")
            .expect("valid native JSON/XML nanosecond timestamp fixture");
        assert_eq!(source.as_chrono().timestamp_subsec_nanos(), 123_456_789);
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(std::mem::size_of::<crate::DateTime>())
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let result =
            Decoded::<Variant>::try_from((Ref::DateTime(&source), DecodeScope::new(&budget)))?;
        let Variant::DateTime(value) = result.as_ref() else {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Missing admitted timestamp scalar",
            ));
        };
        assert_eq!(value.as_ref(), &source);
        drop(result);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn node_attribute_projection_keeps_backing_and_box_credit_through_reply() -> EncodingResult<()>
    {
        let bytes = "guarded";
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(bytes.len() + size_of::<QualifiedName>())
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let scope = DecodeScope::new(&budget);
        scope.reserve_array::<u8>(bytes.len())?;
        let name = QualifiedName::new(4, bytes);
        let address = name.name.as_ref().as_ptr();
        let name = scope.finish(name);
        let value = Decoded::<Variant>::try_from(name)?;
        let Variant::QualifiedName(name) = value.as_ref() else {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Missing projected name",
            ));
        };
        assert_eq!(name.name.as_ref().as_ptr(), address);
        assert_eq!(
            budget.used_bytes(),
            bytes.len()
                + size_of::<QualifiedName>()
                + ByteBudget::control_bytes().expect("root layout")
        );
        let reply = Decoded::<DataValue>::from(value);
        assert_eq!(
            budget.used_bytes(),
            bytes.len()
                + size_of::<QualifiedName>()
                + ByteBudget::control_bytes().expect("root layout")
        );
        assert!(reply.source_timestamp.is_none());
        assert!(reply.server_timestamp.is_none());
        drop(reply);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn node_attribute_box_refusal_preserves_existing_source_and_recovers() -> EncodingResult<()> {
        let bytes = "guarded";
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(bytes.len()).expect("test quota total"))
                .expect("test budget admission")
        };
        let scope = DecodeScope::new(&budget);
        scope.reserve_array::<u8>(bytes.len())?;
        let name = scope.finish(QualifiedName::new(4, bytes));
        let result = Decoded::<DataValue>::try_from(&name);
        assert!(
            matches!(result, Err(error) if error.status() == StatusCode::BadEncodingLimitsExceeded)
        );
        assert_eq!(name.name.as_ref(), bytes);
        assert_eq!(
            budget.used_bytes(),
            bytes.len() + ByteBudget::control_bytes().expect("root layout")
        );
        drop(name);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let scope = DecodeScope::new(&budget);
        let scalar: Decoded<Variant> = scope.finish(42u32).into();
        drop(Decoded::<DataValue>::from(scalar));
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
