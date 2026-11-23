use uuid::Uuid;

use crate::extension_object::{body::ExtensionBody, ExtensionObject};
use crate::{
    ByteString, DataValue, DateTime, DateTimeUtc, DiagnosticInfo, ExpandedNodeId, Guid,
    LocalizedText, NodeId, QualifiedName, StatusCode, UAString,
};

use super::{Array, Variant, XmlElement};
use crate::ArrayError;

/// Trait implemented by types that can be converted to a variant.
/// This is a workaround for specialization in `EventField`.
///
/// Any type that implements this also implements `Into<Variant>` (and variant
/// implements `From<T> where T : IntoVariant`). Variant also implements
/// `From<Vec<T>>` and `From<Option<T>>`, so prefer to use that unless you
/// need to special case `Vec` and `Option` behavior, like `EventField` does.
pub trait IntoVariant {
    /// Convert self into a variant.
    fn into_variant(self) -> Variant;
}

macro_rules! impl_into_variant {
    ($tp:ty, $venum:ident) => {
        impl IntoVariant for $tp {
            fn into_variant(self) -> Variant {
                Variant::$venum(self)
            }
        }
    };
}

macro_rules! impl_into_variant_boxed {
    ($tp:ty, $venum:ident) => {
        impl IntoVariant for $tp {
            fn into_variant(self) -> Variant {
                Variant::$venum(Box::new(self))
            }
        }

        impl IntoVariant for Box<$tp> {
            fn into_variant(self) -> Variant {
                Variant::$venum(self)
            }
        }
    };
}

impl From<()> for Variant {
    fn from(_: ()) -> Self {
        Variant::Empty
    }
}

impl_into_variant!(bool, Boolean);
impl_into_variant!(i8, SByte);
impl_into_variant!(u8, Byte);
impl_into_variant!(i16, Int16);
impl_into_variant!(u16, UInt16);
impl_into_variant!(i32, Int32);
impl_into_variant!(u32, UInt32);
impl_into_variant!(i64, Int64);
impl_into_variant!(u64, UInt64);
impl_into_variant!(f32, Float);
impl_into_variant!(f64, Double);
impl_into_variant!(UAString, String);
impl_into_variant!(XmlElement, XmlElement);
impl_into_variant_boxed!(DateTime, DateTime);
impl_into_variant_boxed!(Guid, Guid);
impl_into_variant!(StatusCode, StatusCode);
impl_into_variant!(ByteString, ByteString);
impl_into_variant_boxed!(QualifiedName, QualifiedName);
impl_into_variant_boxed!(LocalizedText, LocalizedText);
impl_into_variant_boxed!(NodeId, NodeId);
impl_into_variant_boxed!(ExpandedNodeId, ExpandedNodeId);
impl_into_variant!(ExtensionObject, ExtensionObject);
impl_into_variant_boxed!(DataValue, DataValue);
impl_into_variant_boxed!(DiagnosticInfo, DiagnosticInfo);
impl_into_variant_boxed!(Array, Array);

impl IntoVariant for &str {
    fn into_variant(self) -> Variant {
        Variant::String(UAString::from(self))
    }
}

impl IntoVariant for String {
    fn into_variant(self) -> Variant {
        Variant::String(UAString::from(self))
    }
}

impl IntoVariant for Uuid {
    fn into_variant(self) -> Variant {
        Variant::Guid(Box::new(self.into()))
    }
}

impl IntoVariant for DateTimeUtc {
    fn into_variant(self) -> Variant {
        Variant::DateTime(Box::new(self.into()))
    }
}

impl<T> IntoVariant for ExtensionBody<T> {
    fn into_variant(self) -> Variant {
        Variant::ExtensionObject(self.into())
    }
}

impl<T> From<T> for Variant
where
    T: IntoVariant,
{
    fn from(value: T) -> Self {
        value.into_variant()
    }
}

impl<T> From<Option<T>> for Variant
where
    T: Into<Variant>,
{
    fn from(value: Option<T>) -> Self {
        match value {
            Some(v) => v.into(),
            None => Variant::Empty,
        }
    }
}

impl<'a, T> From<&'a Vec<T>> for Variant
where
    T: Clone,
    crate::array::values::Values: From<Vec<T>>,
{
    fn from(value: &'a Vec<T>) -> Self {
        Self::from(value.as_slice())
    }
}

impl<T> From<Vec<T>> for Variant
where
    crate::array::values::Values: From<Vec<T>>,
{
    fn from(value: Vec<T>) -> Self {
        Variant::from(Array::from(crate::array::values::Values::from(value)))
    }
}

impl<'a, T> From<&'a [T]> for Variant
where
    T: Clone,
    crate::array::values::Values: From<Vec<T>>,
{
    fn from(value: &'a [T]) -> Self {
        Variant::from(Array::from(crate::array::values::Values::from(
            value.to_vec(),
        )))
    }
}

/// Matrix construction infers the native element type from its owned vector.
impl<T> TryFrom<(Vec<T>, Vec<u32>)> for Variant
where
    crate::array::values::Values: From<Vec<T>>,
{
    type Error = ArrayError;
    fn try_from((values, dimensions): (Vec<T>, Vec<u32>)) -> Result<Self, Self::Error> {
        Array::try_from((crate::array::values::Values::from(values), dimensions)).map(Variant::from)
    }
}
