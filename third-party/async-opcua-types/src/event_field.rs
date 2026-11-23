//! Namespace-exact event selection constructs only admitted native values.

use crate::{
    admission::{buffer::StagedVec, cloning::AdmittedClone, DecodeScope, Decoded},
    array::{
        selection::{Access, Blocks, Selection, Shape},
        values::Values,
        Array,
    },
    extension_object::{body::ExtensionBody, DynEncodable, ExtensionObject},
    namespaces::NamespaceMap,
    AttributeId, ByteString, DataValue, DateTime, DateTimeUtc, DiagnosticInfo, EncodingResult,
    Error, ExpandedNodeId, Guid, LocalizedText, NodeId, NumericRange, QualifiedName, StatusCode,
    UAString, Variant, VariantType, XmlElement,
};
use std::{collections::HashMap, fmt::Write};
use uuid::Uuid;

/// A field selects its value under the real namespace authority and original byte domain.
pub trait EventField {
    /// Return a genuinely missing field as Empty; resource and policy failures propagate.
    fn select_value(
        &self,
        namespaces: &NamespaceMap,
        attribute_id: AttributeId,
        index_range: &NumericRange,
        remaining_path: &[QualifiedName],
    ) -> EncodingResult<Decoded<Variant>>;

    /// Native homogeneous arrays reserve their slots before any element factory.
    /// Object selectors without a scalar wire representation cannot be array elements.
    fn select_array(
        _values: &[Self],
        _namespaces: &NamespaceMap,
        _index_range: &NumericRange,
    ) -> EncodingResult<Decoded<Variant>>
    where
        Self: Sized,
    {
        Err(Error::new(
            StatusCode::BadTypeMismatch,
            "Event field has no homogeneous scalar representation",
        ))
    }
}

fn empty_value(namespaces: &NamespaceMap) -> Decoded<Variant> {
    DecodeScope::new(namespaces.allocation_budget()).finish(Variant::Empty)
}
fn requested_value(attribute: AttributeId, path: &[QualifiedName]) -> bool {
    attribute == AttributeId::Value && path.is_empty()
}
fn selection_result(
    namespaces: &NamespaceMap,
    result: Result<Decoded<Variant>, StatusCode>,
) -> EncodingResult<Decoded<Variant>> {
    match result {
        Ok(value) => Ok(value),
        Err(StatusCode::BadIndexRangeNoData) => Ok(empty_value(namespaces)),
        Err(status) => Err(Error::new(status, "Cannot select admitted event field")),
    }
}

enum Indices {
    All(std::ops::Range<usize>),
    Selected {
        blocks: Blocks,
        current: std::ops::Range<usize>,
    },
}
impl Iterator for Indices {
    type Item = usize;
    fn next(&mut self) -> Option<usize> {
        match self {
            Self::All(values) => values.next(),
            Self::Selected { blocks, current } => loop {
                if let Some(index) = current.next() {
                    return Some(index);
                }
                *current = blocks.next()?;
            },
        }
    }
}

/// Construct a homogeneous native field directly, without per-element Variant boxes.
/// Factories receive only validated source indexes, suffix bounds and the original result scope.
pub fn select_native_array<T: Default + VariantType>(
    namespaces: &NamespaceMap,
    index_range: &NumericRange,
    length: usize,
    mut factory: impl FnMut(usize, Option<(usize, usize)>, &DecodeScope) -> Result<T, StatusCode>,
) -> EncodingResult<Decoded<Variant>>
where
    Values: From<Vec<T>>,
{
    let result = (|| {
        let scope = DecodeScope::new(namespaces.allocation_budget());
        scope
            .reserve_array::<Array>(1)
            .map_err(|error| error.status())?;
        let (indexes, count, suffix) = if index_range.is_none() {
            (Indices::All(0..length), length, None)
        } else {
            let selection = Selection::new(
                Shape {
                    length,
                    dimensions: None,
                    kind: T::variant_type_id(),
                },
                index_range,
                Access::Read,
                &scope,
            )?;
            (
                Indices::Selected {
                    blocks: selection.blocks,
                    current: 0..0,
                },
                selection.length,
                selection.text_range,
            )
        };
        let mut output = StagedVec::new(&scope, count).map_err(|error| error.status())?;
        output.reserve(count)?;
        let mut found = suffix.is_none();
        for index in indexes {
            output
                .push_with(|| match factory(index, suffix, &scope) {
                    Ok(value) => {
                        found = true;
                        Ok(value)
                    }
                    Err(StatusCode::BadIndexRangeNoData) if suffix.is_some() => Ok(T::default()),
                    Err(status) => Err(Error::new(
                        status,
                        "Cannot construct native event array element",
                    )),
                })
                .map_err(|error| error.status())?;
        }
        if !found {
            return Err(StatusCode::BadIndexRangeNoData);
        }
        let values = scope
            .adopt(output.finish().map_err(|error| error.status())?)
            .map_err(|error| error.status())?;
        Ok(scope.finish(Variant::Array(Box::new(Array::from(values)))))
    })();
    selection_result(namespaces, result)
}

macro_rules! scalar_field {
    ($($value:ty => $variant:ident),* $(,)?) => {$(
        impl EventField for $value {
            fn select_value(&self, namespaces: &NamespaceMap, attribute: AttributeId, range: &NumericRange,
                path: &[QualifiedName],
            ) -> EncodingResult<Decoded<Variant>> {
                if !requested_value(attribute, path) || !range.is_none() { return Ok(empty_value(namespaces)); }
                Ok(DecodeScope::new(namespaces.allocation_budget()).finish(Variant::$variant(*self)))
            }
            fn select_array(values: &[Self], namespaces: &NamespaceMap, range: &NumericRange) -> EncodingResult<Decoded<Variant>> {
                select_native_array::<Self>(namespaces, range, values.len(), |index, _, _|
                    values.get(index).copied().ok_or(StatusCode::BadIndexRangeNoData))
            }
        }
    )*};
}
scalar_field!(bool => Boolean, i8 => SByte, u8 => Byte, i16 => Int16, u16 => UInt16,
    i32 => Int32, u32 => UInt32, i64 => Int64, u64 => UInt64, f32 => Float, f64 => Double,
    StatusCode => StatusCode);

macro_rules! boxed_field {
    ($($value:ty => $variant:ident),* $(,)?) => {$(
        impl EventField for $value {
            fn select_value(&self, namespaces: &NamespaceMap, attribute: AttributeId, range: &NumericRange,
                path: &[QualifiedName],
            ) -> EncodingResult<Decoded<Variant>> {
                if !requested_value(attribute, path) || !range.is_none() { return Ok(empty_value(namespaces)); }
                let scope = DecodeScope::new(namespaces.allocation_budget());
                scope.reserve_array::<Self>(1)?;
                let value = self.try_clone(&scope)?;
                Ok(scope.finish(Variant::$variant(Box::new(value))))
            }
            fn select_array(values: &[Self], namespaces: &NamespaceMap, range: &NumericRange) -> EncodingResult<Decoded<Variant>> {
                select_native_array::<Self>(namespaces, range, values.len(), |index, _, scope|
                    values.get(index).ok_or(StatusCode::BadIndexRangeNoData)?.try_clone(scope).map_err(|error| error.status()))
            }
        }
    )*};
}
boxed_field!(DateTime => DateTime, Guid => Guid, QualifiedName => QualifiedName,
    LocalizedText => LocalizedText, NodeId => NodeId, ExpandedNodeId => ExpandedNodeId,
    DataValue => DataValue, DiagnosticInfo => DiagnosticInfo);

macro_rules! text_field {
    ($($value:ty => $variant:ident),* $(,)?) => {$(
        impl EventField for $value {
            fn select_value(&self, namespaces: &NamespaceMap, attribute: AttributeId, range: &NumericRange,
                path: &[QualifiedName],
            ) -> EncodingResult<Decoded<Variant>> {
                if !requested_value(attribute, path) { return Ok(empty_value(namespaces)); }
                let result = (|| {
                    let scope = DecodeScope::new(namespaces.allocation_budget());
                    let value = if range.is_none() { self.try_clone(&scope).map_err(|error| error.status())? }
                        else { match range.axes() {
                            [axis] => self.substring(axis.first() as usize, axis.last() as usize, &scope)?,
                            _ => return Err(StatusCode::BadIndexRangeNoData),
                        }};
                    Ok(scope.finish(Variant::$variant(value)))
                })();
                selection_result(namespaces, result)
            }
            fn select_array(values: &[Self], namespaces: &NamespaceMap, range: &NumericRange) -> EncodingResult<Decoded<Variant>> {
                select_native_array::<Self>(namespaces, range, values.len(), |index, suffix, scope| {
                    let value = values.get(index).ok_or(StatusCode::BadIndexRangeNoData)?;
                    match suffix {
                        Some((first, last)) => value.substring(first, last, scope),
                        None => value.try_clone(scope).map_err(|error| error.status()),
                    }
                })
            }
        }
    )*};
}
text_field!(UAString => String, ByteString => ByteString);

impl<T: DynEncodable + AdmittedClone> EventField for T {
    fn select_value(
        &self,
        namespaces: &NamespaceMap,
        attribute: AttributeId,
        range: &NumericRange,
        path: &[QualifiedName],
    ) -> EncodingResult<Decoded<Variant>> {
        if !requested_value(attribute, path) || !range.is_none() {
            return Ok(empty_value(namespaces));
        }
        let value =
            ExtensionObject::build(DecodeScope::new(namespaces.allocation_budget()), |scope| {
                self.try_clone(scope)
            })?;
        Ok(
            DecodeScope::new(namespaces.allocation_budget())
                .finish(Variant::ExtensionObject(value)),
        )
    }
    fn select_array(
        values: &[Self],
        namespaces: &NamespaceMap,
        range: &NumericRange,
    ) -> EncodingResult<Decoded<Variant>> {
        select_native_array::<ExtensionObject>(
            namespaces,
            range,
            values.len(),
            |index, _, scope| {
                let value = values.get(index).ok_or(StatusCode::BadIndexRangeNoData)?;
                ExtensionObject::build(scope.child().map_err(|error| error.status())?, |scope| {
                    value.try_clone(scope)
                })
                .map_err(|error| error.status())
            },
        )
    }
}

impl<T: EventField> EventField for Option<T> {
    fn select_value(
        &self,
        namespaces: &NamespaceMap,
        attribute: AttributeId,
        range: &NumericRange,
        path: &[QualifiedName],
    ) -> EncodingResult<Decoded<Variant>> {
        match self {
            Some(value) => value.select_value(namespaces, attribute, range, path),
            None => Ok(empty_value(namespaces)),
        }
    }
}
impl<T: EventField + VariantType> EventField for Vec<T> {
    fn select_value(
        &self,
        namespaces: &NamespaceMap,
        attribute: AttributeId,
        range: &NumericRange,
        path: &[QualifiedName],
    ) -> EncodingResult<Decoded<Variant>> {
        if !requested_value(attribute, path) {
            return Ok(empty_value(namespaces));
        }
        T::select_array(self, namespaces, range)
    }
}

impl EventField for Variant {
    fn select_value(
        &self,
        namespaces: &NamespaceMap,
        attribute: AttributeId,
        range: &NumericRange,
        path: &[QualifiedName],
    ) -> EncodingResult<Decoded<Variant>> {
        if !requested_value(attribute, path) {
            return Ok(empty_value(namespaces));
        }
        selection_result(
            namespaces,
            self.range_of(range, DecodeScope::new(namespaces.allocation_budget())),
        )
    }
    fn select_array(
        values: &[Self],
        namespaces: &NamespaceMap,
        range: &NumericRange,
    ) -> EncodingResult<Decoded<Variant>> {
        select_native_array::<Self>(namespaces, range, values.len(), |index, _, scope| {
            values
                .get(index)
                .ok_or(StatusCode::BadIndexRangeNoData)?
                .try_clone(scope)
                .map_err(|error| error.status())
        })
    }
}

impl EventField for ExtensionObject {
    fn select_value(
        &self,
        namespaces: &NamespaceMap,
        attribute: AttributeId,
        range: &NumericRange,
        path: &[QualifiedName],
    ) -> EncodingResult<Decoded<Variant>> {
        if !requested_value(attribute, path) || !range.is_none() {
            return Ok(empty_value(namespaces));
        }
        Ok(DecodeScope::new(namespaces.allocation_budget())
            .finish(Variant::ExtensionObject(self.clone())))
    }
    fn select_array(
        values: &[Self],
        namespaces: &NamespaceMap,
        range: &NumericRange,
    ) -> EncodingResult<Decoded<Variant>> {
        select_native_array::<Self>(namespaces, range, values.len(), |index, _, _| {
            values
                .get(index)
                .cloned()
                .ok_or(StatusCode::BadIndexRangeNoData)
        })
    }
}
impl<T> EventField for ExtensionBody<T> {
    fn select_value(
        &self,
        namespaces: &NamespaceMap,
        attribute: AttributeId,
        range: &NumericRange,
        path: &[QualifiedName],
    ) -> EncodingResult<Decoded<Variant>> {
        if !requested_value(attribute, path) || !range.is_none() {
            return Ok(empty_value(namespaces));
        }
        Ok(DecodeScope::new(namespaces.allocation_budget())
            .finish(Variant::ExtensionObject(self.clone().into())))
    }
    fn select_array(
        values: &[Self],
        namespaces: &NamespaceMap,
        range: &NumericRange,
    ) -> EncodingResult<Decoded<Variant>> {
        select_native_array::<ExtensionObject>(namespaces, range, values.len(), |index, _, _| {
            values
                .get(index)
                .map(|value| value.clone().into())
                .ok_or(StatusCode::BadIndexRangeNoData)
        })
    }
}

fn string_value(
    value: &str,
    namespaces: &NamespaceMap,
    attribute: AttributeId,
    range: &NumericRange,
    path: &[QualifiedName],
) -> EncodingResult<Decoded<Variant>> {
    if !requested_value(attribute, path) {
        return Ok(empty_value(namespaces));
    }
    let result = (|| {
        let scope = DecodeScope::new(namespaces.allocation_budget());
        let value = if range.is_none() {
            scope
                .reserve_array::<u8>(value.len())
                .map_err(|error| error.status())?;
            UAString::from(value)
        } else {
            match range.axes() {
                [axis] => UAString::substring_text(
                    value,
                    axis.first() as usize,
                    axis.last() as usize,
                    &scope,
                )?,
                _ => return Err(StatusCode::BadIndexRangeNoData),
            }
        };
        Ok(scope.finish(Variant::String(value)))
    })();
    selection_result(namespaces, result)
}
impl EventField for String {
    fn select_value(
        &self,
        namespaces: &NamespaceMap,
        attribute: AttributeId,
        range: &NumericRange,
        path: &[QualifiedName],
    ) -> EncodingResult<Decoded<Variant>> {
        string_value(self, namespaces, attribute, range, path)
    }
    fn select_array(
        values: &[Self],
        namespaces: &NamespaceMap,
        range: &NumericRange,
    ) -> EncodingResult<Decoded<Variant>> {
        select_native_array::<UAString>(namespaces, range, values.len(), |index, suffix, scope| {
            let value = values.get(index).ok_or(StatusCode::BadIndexRangeNoData)?;
            match suffix {
                Some((first, last)) => UAString::substring_text(value, first, last, scope),
                None => value
                    .try_clone(scope)
                    .map(UAString::from)
                    .map_err(|error| error.status()),
            }
        })
    }
}
impl EventField for &str {
    fn select_value(
        &self,
        namespaces: &NamespaceMap,
        attribute: AttributeId,
        range: &NumericRange,
        path: &[QualifiedName],
    ) -> EncodingResult<Decoded<Variant>> {
        string_value(self, namespaces, attribute, range, path)
    }
    fn select_array(
        values: &[Self],
        namespaces: &NamespaceMap,
        range: &NumericRange,
    ) -> EncodingResult<Decoded<Variant>> {
        select_native_array::<UAString>(namespaces, range, values.len(), |index, suffix, scope| {
            let value = values.get(index).ok_or(StatusCode::BadIndexRangeNoData)?;
            if let Some((first, last)) = suffix {
                return UAString::substring_text(value, first, last, scope);
            }
            scope
                .reserve_array::<u8>(value.len())
                .map_err(|error| error.status())?;
            Ok(UAString::from(*value))
        })
    }
}

impl EventField for Array {
    fn select_value(
        &self,
        namespaces: &NamespaceMap,
        attribute: AttributeId,
        range: &NumericRange,
        path: &[QualifiedName],
    ) -> EncodingResult<Decoded<Variant>> {
        if !requested_value(attribute, path) {
            return Ok(empty_value(namespaces));
        }
        let result = (|| {
            let scope = DecodeScope::new(namespaces.allocation_budget());
            scope
                .reserve_array::<Self>(1)
                .map_err(|error| error.status())?;
            let value = if range.is_none() {
                self.try_clone(&scope).map_err(|error| error.status())?
            } else {
                self.read_range(range, &scope)?
            };
            Ok(scope.finish(Variant::Array(Box::new(value))))
        })();
        selection_result(namespaces, result)
    }
}
impl EventField for NumericRange {
    fn select_value(
        &self,
        namespaces: &NamespaceMap,
        attribute: AttributeId,
        range: &NumericRange,
        path: &[QualifiedName],
    ) -> EncodingResult<Decoded<Variant>> {
        if !requested_value(attribute, path) {
            return Ok(empty_value(namespaces));
        }
        let scope = DecodeScope::new(namespaces.allocation_budget());
        let length = self.text_len();
        scope.reserve_array::<u8>(length)?;
        let mut text = String::new();
        text.try_reserve_exact(length).map_err(|_| {
            Error::new(
                StatusCode::BadOutOfMemory,
                "Cannot format admitted NumericRange field",
            )
        })?;
        if text.capacity() != length {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "Range text backing differs from admission",
            ));
        }
        write!(text, "{self}").map_err(Error::encoding)?;
        let value = scope.finish(Variant::String(text.into()));
        selection_result(namespaces, value.range_of(range))
    }
}

impl EventField for XmlElement {
    fn select_value(
        &self,
        namespaces: &NamespaceMap,
        attribute: AttributeId,
        range: &NumericRange,
        path: &[QualifiedName],
    ) -> EncodingResult<Decoded<Variant>> {
        if !requested_value(attribute, path) || !range.is_none() {
            return Ok(empty_value(namespaces));
        }
        let scope = DecodeScope::new(namespaces.allocation_budget());
        let value = self.try_clone(&scope)?;
        Ok(scope.finish(Variant::XmlElement(value)))
    }
    fn select_array(
        values: &[Self],
        namespaces: &NamespaceMap,
        range: &NumericRange,
    ) -> EncodingResult<Decoded<Variant>> {
        select_native_array::<Self>(namespaces, range, values.len(), |index, _, scope| {
            values
                .get(index)
                .ok_or(StatusCode::BadIndexRangeNoData)?
                .try_clone(scope)
                .map_err(|error| error.status())
        })
    }
}

impl EventField for DateTimeUtc {
    fn select_value(
        &self,
        namespaces: &NamespaceMap,
        attribute: AttributeId,
        range: &NumericRange,
        path: &[QualifiedName],
    ) -> EncodingResult<Decoded<Variant>> {
        DateTime::from(*self).select_value(namespaces, attribute, range, path)
    }
    fn select_array(
        values: &[Self],
        namespaces: &NamespaceMap,
        range: &NumericRange,
    ) -> EncodingResult<Decoded<Variant>> {
        select_native_array::<DateTime>(namespaces, range, values.len(), |index, _, _| {
            values
                .get(index)
                .copied()
                .map(DateTime::from)
                .ok_or(StatusCode::BadIndexRangeNoData)
        })
    }
}
impl EventField for Uuid {
    fn select_value(
        &self,
        namespaces: &NamespaceMap,
        attribute: AttributeId,
        range: &NumericRange,
        path: &[QualifiedName],
    ) -> EncodingResult<Decoded<Variant>> {
        Guid::from(*self).select_value(namespaces, attribute, range, path)
    }
    fn select_array(
        values: &[Self],
        namespaces: &NamespaceMap,
        range: &NumericRange,
    ) -> EncodingResult<Decoded<Variant>> {
        select_native_array::<Guid>(namespaces, range, values.len(), |index, _, _| {
            values
                .get(index)
                .copied()
                .map(Guid::from)
                .ok_or(StatusCode::BadIndexRangeNoData)
        })
    }
}

macro_rules! boxed_source {
    ($($value:ty),* $(,)?) => {$(
        impl EventField for Box<$value> {
            fn select_value(&self, namespaces: &NamespaceMap, attribute: AttributeId, range: &NumericRange,
                path: &[QualifiedName],
            ) -> EncodingResult<Decoded<Variant>> {
                self.as_ref().select_value(namespaces, attribute, range, path)
            }
        }
    )*};
}
boxed_source!(
    DateTime,
    Guid,
    QualifiedName,
    LocalizedText,
    NodeId,
    ExpandedNodeId,
    DataValue,
    DiagnosticInfo,
    Array
);

#[derive(Debug)]
/// Struct for an event field placeholder, i.e. a dynamic list of fields.
pub struct PlaceholderEventField<T> {
    items: HashMap<QualifiedName, T>,
}

impl<T> Default for PlaceholderEventField<T> {
    fn default() -> Self {
        Self {
            items: Default::default(),
        }
    }
}

impl<T> PlaceholderEventField<T> {
    /// Create a new empty placeholder field.
    pub fn new() -> Self {
        Self {
            items: HashMap::new(),
        }
    }

    /// Borrow an exact live QName in the original namespace table, without cloning a value.
    pub fn field(&self, namespaces: &NamespaceMap, name: &QualifiedName) -> Option<&T> {
        let value = name.name.as_ref();
        if !namespaces.contains_index(name.namespace_index)
            || value.is_empty()
            || value.chars().take(513).count() > 512
            || value.chars().any(char::is_control)
        {
            return None;
        }
        self.items.get(name)
    }

    /// Get a mutable reference to the field given by `name`.
    pub fn get_field_mut(&mut self, name: &QualifiedName) -> Option<&mut T> {
        self.items.get_mut(name)
    }

    /// Remove the field given by `name`.
    pub fn remove_field(&mut self, name: &QualifiedName) -> Option<T> {
        self.items.remove(name)
    }

    /// Insert `field` with key `name`.
    pub fn insert_field(&mut self, name: QualifiedName, field: T) -> Option<T> {
        self.items.insert(name, field)
    }

    /// Get a mutable reference to the inner items map.
    pub fn items_mut(&mut self) -> &mut HashMap<QualifiedName, T> {
        &mut self.items
    }

    /// Get a reference to the inner items map.
    pub fn items(&self) -> &HashMap<QualifiedName, T> {
        &self.items
    }
}
