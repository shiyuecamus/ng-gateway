//! Original-domain allocation for the closed management JSON input surface.
#![forbid(unsafe_code)]

use crate::response::{error::WebError, WebResult};
use ng_gateway_domain::{
    json_bound::{map_bound, value_bound_from_slice, BoundError, ValueBound},
    web::input::RequestInput,
};
use ng_gateway_models::change::{NullablePatch, Patch};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use serde::{
    de::{
        DeserializeOwned, DeserializeSeed, Error as DeserializeError, IgnoredAny, MapAccess,
        SeqAccess, Visitor,
    },
    Deserialize, Deserializer,
};
use serde_json::{value::RawValue, Deserializer as SerdeJsonDeserializer, Map, Value};
use std::{
    alloc::Layout,
    error::Error as StdError,
    fmt::{Display, Formatter, Result as FmtResult},
    io::ErrorKind as StdErrorKind,
    marker::PhantomData,
    str::FromStr,
};

/// Public diagnostics never retain native input text or native error objects.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Failure {
    /// Original quota, checked layout or physical allocation refused the input.
    Capacity,
    /// The original wire representation cannot produce the requested type.
    Malformed,
}

impl Display for Failure {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        output.write_str(match self {
            Self::Capacity => "original JSON allocation admission refused",
            Self::Malformed => "invalid JSON input",
        })
    }
}

impl StdError for Failure {}

impl From<BoundError> for Failure {
    fn from(_: BoundError) -> Self {
        Self::Capacity
    }
}

impl DeserializeError for Failure {
    fn custom<T: Display>(_: T) -> Self {
        Self::Malformed
    }
}

/// One typed allocation receipt; this is the existing process counter's lease.
pub(crate) struct Scope {
    credit: ByteLease,
    exhausted: bool,
    depth: usize,
}

impl Scope {
    /// Borrow the original domain without allocating a replacement counter.
    pub(crate) fn new(original: &ByteBudget) -> Self {
        Self {
            credit: ByteLease::new(original.clone()),
            exhausted: false,
            depth: 0,
        }
    }

    /// Move the actual data's receipt with its last consumer.
    pub(crate) fn into_credit(self) -> ByteLease {
        self.credit
    }

    /// Distinguish actual allocation refusal from native typed Serde diagnostics.
    pub(crate) fn was_refused(&self) -> bool {
        self.exhausted
    }

    /// Reserve before constructing or replacing actual backing.
    pub(crate) fn reserve<E: DeserializeError>(&mut self, bytes: usize) -> Result<(), E> {
        if self.credit.grow(bytes) {
            Ok(())
        } else {
            self.exhausted = true;
            Err(E::custom("original JSON allocation admission refused"))
        }
    }

    /// Return only credit whose corresponding allocation has already retired.
    pub(crate) fn release<E: DeserializeError>(&mut self, bytes: usize) -> Result<(), E> {
        let remaining = self
            .credit
            .bytes()
            .checked_sub(bytes)
            .ok_or_else(|| E::custom("JSON receipt invariant"))?;
        if self.credit.shrink_to(remaining) {
            Ok(())
        } else {
            Err(E::custom("JSON receipt invariant"))
        }
    }

    /// Preserve the pinned serde_json recursion limit across borrowed raw values.
    pub(crate) fn enter<E: DeserializeError>(&mut self) -> Result<(), E> {
        let depth = self
            .depth
            .checked_add(1)
            .filter(|depth| *depth < 128)
            .ok_or_else(|| E::custom("JSON recursion limit"))?;
        self.depth = depth;
        Ok(())
    }

    /// Every successful entry has one synchronous exit before publication.
    pub(crate) fn leave(&mut self) {
        self.depth -= 1;
    }

    /// Fallibly materialize exactly one admitted UTF-8 backing allocation.
    pub(crate) fn string<E: DeserializeError>(&mut self, text: &str) -> Result<String, E> {
        self.reserve::<E>(text.len())?;
        let mut value = String::new();
        value.try_reserve_exact(text.len()).map_err(|_| {
            self.exhausted = true;
            E::custom("admitted JSON string allocation failed")
        })?;
        if value.capacity() != text.len() {
            self.exhausted = true;
            return Err(E::custom("JSON string backing differs from admission"));
        }
        value.push_str(text);
        Ok(value)
    }

    /// Old and replacement vector storage both remain charged during growth.
    pub(crate) fn push<T, E: DeserializeError>(
        &mut self,
        values: &mut Vec<T>,
        value: T,
    ) -> Result<(), E> {
        if values.len() == values.capacity() {
            let next = values
                .capacity()
                .checked_mul(2)
                .map(|capacity| capacity.max(4))
                .ok_or_else(|| {
                    self.exhausted = true;
                    E::custom("JSON vector capacity overflow")
                })?;
            let old = Layout::array::<T>(values.capacity())
                .map_err(|_| {
                    self.exhausted = true;
                    E::custom("JSON vector layout overflow")
                })?
                .size();
            let bytes = Layout::array::<T>(next)
                .map_err(|_| {
                    self.exhausted = true;
                    E::custom("JSON vector layout overflow")
                })?
                .size();
            self.reserve::<E>(bytes)?;
            values.try_reserve_exact(next - values.len()).map_err(|_| {
                self.exhausted = true;
                E::custom("admitted JSON vector allocation failed")
            })?;
            if values.capacity() != next {
                self.exhausted = true;
                return Err(E::custom("JSON vector backing differs from admission"));
            }
            self.release::<E>(old)?;
        }
        values.push(value);
        Ok(())
    }

    /// Standard fixed-identity parsers consume a temporary admitted string.
    pub(crate) fn parsed<'de, T, D>(&mut self, deserializer: D) -> Result<T, D::Error>
    where
        T: FromStr,
        D: Deserializer<'de>,
    {
        let text = String::decode(self, deserializer)?;
        let capacity = text.capacity();
        let result = text
            .parse()
            .map_err(|_| D::Error::custom("invalid JSON identity"));
        drop(text);
        self.release::<D::Error>(capacity)?;
        result
    }
}

/// Admit a complete validation copy in the original request's storage domain.
pub(crate) fn copy_for_validation<T: Decode>(
    input: &RequestInput<T>,
) -> WebResult<RequestInput<T>> {
    input
        .derive(|| {
            let mut scope = Scope::new(input.origin().allocation_budget());
            let value = input
                .copy_value(&mut scope)
                .map_err(|_| StdErrorKind::OutOfMemory)?;
            Ok((value, scope.into_credit()))
        })
        .map_err(|_| WebError::TooManyRequests)
}

/// Implementations are closed over the original HTTP DTO declarations.
pub(crate) trait Decode: Sized {
    /// Scratch space is normally bounded by the complete JSON input. A source
    /// envelope may exclude a separately admitted borrowed raw string token.
    fn scratch_input(_: &ByteBudget, input: &[u8]) -> Result<usize, Failure> {
        Ok(input.len())
    }

    /// Keep the standard grammar while admitting each typed allocation first.
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error>;

    /// Copy a live DTO for actual validation without an uncharged native clone.
    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure>;
}

/// Only explicitly listed values with no retained backing delegate to native Serde.
pub(crate) trait Fixed: DeserializeOwned + Clone {}

impl<T: Fixed> Decode for T {
    fn decode<'de, D: Deserializer<'de>>(_: &mut Scope, deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer)
    }

    fn copy_value(&self, _: &mut Scope) -> Result<Self, Failure> {
        Ok(self.clone())
    }
}

/// State is passed through Serde's public seed interface, without a second parser.
pub(crate) struct Seed<'a, T>(pub(crate) &'a mut Scope, pub(crate) PhantomData<T>);

impl<'de, T: Decode> DeserializeSeed<'de> for Seed<'_, T> {
    type Value = T;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<T, D::Error> {
        T::decode(self.0, deserializer)
    }
}

impl Decode for String {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        struct Text<'a>(&'a mut Scope);
        impl<'de> Visitor<'de> for Text<'_> {
            type Value = String;

            fn expecting(&self, output: &mut Formatter<'_>) -> FmtResult {
                output.write_str("a string")
            }

            fn visit_str<E: DeserializeError>(self, value: &str) -> Result<String, E> {
                self.0.string(value)
            }
        }
        deserializer.deserialize_string(Text(scope))
    }

    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        scope.string(self)
    }
}

impl<T: Decode> Decode for Vec<T> {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        decode_vector(scope, deserializer, usize::MAX, false)
    }

    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        let mut result = Vec::new();
        for value in self {
            let value = value.copy_value(scope)?;
            scope.push::<_, Failure>(&mut result, value)?;
        }
        Ok(result)
    }
}

/// The two existing bounded vector adapters keep their original native rules.
pub(crate) fn decode_vector<'de, T: Decode, D: Deserializer<'de>>(
    scope: &mut Scope,
    deserializer: D,
    maximum: usize,
    require_nonempty: bool,
) -> Result<Vec<T>, D::Error> {
    struct Values<'a, T>(&'a mut Scope, usize, bool, PhantomData<T>);
    impl<'de, T: Decode> Visitor<'de> for Values<'_, T> {
        type Value = Vec<T>;

        fn expecting(&self, output: &mut Formatter<'_>) -> FmtResult {
            output.write_str("a sequence")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Self::Value, A::Error> {
            let mut result = Vec::new();
            while let Some(value) = sequence.next_element_seed(Seed(self.0, PhantomData))? {
                if result.len() == self.1 {
                    return Err(A::Error::custom(
                        "JSON vector exceeds its native count bound",
                    ));
                }
                self.0.push(&mut result, value)?;
            }
            if self.2 && result.is_empty() {
                return Err(A::Error::custom("JSON vector cannot be empty"));
            }
            Ok(result)
        }
    }
    scope.enter::<D::Error>()?;
    let result =
        deserializer.deserialize_seq(Values(scope, maximum, require_nonempty, PhantomData));
    scope.leave();
    result
}

impl<T: Decode> Decode for Option<T> {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        struct Optional<'a, T>(&'a mut Scope, PhantomData<T>);
        impl<'de, T: Decode> Visitor<'de> for Optional<'_, T> {
            type Value = Option<T>;

            fn expecting(&self, output: &mut Formatter<'_>) -> FmtResult {
                output.write_str("an optional value")
            }

            fn visit_none<E: DeserializeError>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_unit<E: DeserializeError>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_some<D: Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<Self::Value, D::Error> {
                T::decode(self.0, deserializer).map(Some)
            }
        }
        deserializer.deserialize_option(Optional(scope, PhantomData))
    }

    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        self.as_ref()
            .map(|value| value.copy_value(scope))
            .transpose()
    }
}

impl<T: Decode> Decode for Patch<T> {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        Self::try_from(Option::<T>::decode(scope, deserializer)?).map_err(D::Error::custom)
    }

    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        match self {
            Self::Keep => Ok(Self::Keep),
            Self::Set(value) => value.copy_value(scope).map(Self::Set),
        }
    }
}

impl<T: Decode> Decode for NullablePatch<T> {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        Option::<T>::decode(scope, deserializer).map(Self::from)
    }

    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        match self {
            Self::Keep => Ok(Self::Keep),
            Self::Set(value) => value.copy_value(scope).map(Self::Set),
            Self::Clear => Ok(Self::Clear),
        }
    }
}

impl Decode for (String, String) {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        struct Pair<'a>(&'a mut Scope);
        impl<'de> Visitor<'de> for Pair<'_> {
            type Value = (String, String);

            fn expecting(&self, output: &mut Formatter<'_>) -> FmtResult {
                output.write_str("a pair of strings")
            }

            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> Result<Self::Value, A::Error> {
                let first = sequence
                    .next_element_seed(Seed(self.0, PhantomData))?
                    .ok_or_else(|| A::Error::custom("missing first tuple element"))?;
                let second = sequence
                    .next_element_seed(Seed(self.0, PhantomData))?
                    .ok_or_else(|| A::Error::custom("missing second tuple element"))?;
                Ok((first, second))
            }
        }
        scope.enter::<D::Error>()?;
        let result = deserializer.deserialize_tuple(2, Pair(scope));
        scope.leave();
        result
    }

    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        Ok((self.0.copy_value(scope)?, self.1.copy_value(scope)?))
    }
}

/// Parse directly into typed backing and return its original receipt separately.
pub(crate) fn from_slice<T: Decode>(
    original: &ByteBudget,
    input: &[u8],
) -> Result<(T, ByteLease), Failure> {
    // The pinned slice parser's scratch and bounded diagnostic copies are working
    // storage, separate from every actual typed String/Vec/Box/native tree charge.
    let working_bytes = T::scratch_input(original, input)?
        .checked_mul(10)
        .and_then(|bytes| bytes.checked_add(4096))
        .ok_or(Failure::Capacity)?;
    let working = original.reserve(working_bytes).ok_or(Failure::Capacity)?;
    let mut scope = Scope::new(original);
    let mut parser = SerdeJsonDeserializer::from_slice(input);
    let result = Seed::<T>(&mut scope, PhantomData)
        .deserialize(&mut parser)
        .and_then(|value| parser.end().map(|()| value));
    drop(parser);
    let value = match result {
        Ok(value) => value,
        Err(error) => {
            drop(error);
            return Err(if scope.exhausted {
                Failure::Capacity
            } else {
                Failure::Malformed
            });
        }
    };
    drop(working);
    Ok((value, scope.into_credit()))
}

/// Discard an unknown field using the original JSON skip implementation.
pub(crate) fn ignore<'de, A: MapAccess<'de>>(map: &mut A) -> Result<(), A::Error> {
    map.next_value::<IgnoredAny>().map(drop)
}

/// The public Serde visitor measures actual node kinds without owning a DOM.
/// This is used only for the native Value leaf and native tagged Content depth;
/// a universal wire-byte multiplier never stands in for typed backing.
fn value_bound(raw: &RawValue, parent_depth: usize) -> Result<ValueBound, Failure> {
    value_bound_from_slice(raw.get().as_bytes(), parent_depth).map_err(|_| Failure::Malformed)
}

impl Decode for Value {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let raw = <&RawValue>::deserialize(deserializer)?;
        let bound = value_bound(raw, scope.depth).map_err(D::Error::custom)?;
        scope.reserve::<D::Error>(bound.peak)?;
        // Keep the native Value representation and numeric/duplicate-key rules.
        // B-tree physical allocator failure remains a separate native gate;
        // reserving its proved footprint does not claim a fallible std allocator.
        let result = serde_json::from_str(raw.get())
            .map_err(|_| D::Error::custom("invalid native JSON value"))?;
        scope.release::<D::Error>(bound.peak - bound.retained)?;
        Ok(result)
    }

    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        match self {
            Self::Null => Ok(Self::Null),
            Self::Bool(value) => Ok(Self::Bool(*value)),
            Self::Number(value) => {
                scope.reserve::<Failure>(value.as_str().len())?;
                Ok(Self::Number(value.clone()))
            }
            Self::String(value) => value.copy_value(scope).map(Self::String),
            Self::Array(values) => values.copy_value(scope).map(Self::Array),
            Self::Object(values) => {
                let bound = map_bound(values.len())?;
                scope.reserve::<Failure>(bound.peak)?;
                let mut result = Map::new();
                for (key, value) in values {
                    let key = key.copy_value(scope)?;
                    let value = value.copy_value(scope)?;
                    result.insert(key, value);
                }
                scope.release::<Failure>(bound.peak - bound.retained)?;
                Ok(Self::Object(result))
            }
        }
    }
}

/// Existing nullable-patch adapters wrap a present optional value once more.
pub(crate) struct Present<'a, T>(pub(crate) &'a mut Scope, pub(crate) PhantomData<T>);

impl<'de, T: Decode> DeserializeSeed<'de> for Present<'_, T> {
    type Value = Option<T>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        T::decode(self.0, deserializer).map(Some)
    }
}

/// Incremental domain validation is the same as the original capture adapter.
pub(crate) struct Domains<'a>(pub(crate) &'a mut Scope);

impl<'de> DeserializeSeed<'de> for Domains<'_> {
    type Value = Vec<String>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct DomainValues<'a>(&'a mut Scope);
        impl<'de> Visitor<'de> for DomainValues<'_> {
            type Value = Vec<String>;

            fn expecting(&self, output: &mut Formatter<'_>) -> FmtResult {
                output.write_str("one to 256 exact MMS domains")
            }

            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(value) =
                    sequence.next_element_seed(Seed::<String>(self.0, PhantomData))?
                {
                    if values.len() == 256
                        || value.is_empty()
                        || value.len() > 255
                        || !value
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                    {
                        return Err(A::Error::custom("capture domain count or name bound"));
                    }
                    self.0.push(&mut values, value)?;
                }
                if values.is_empty() {
                    return Err(A::Error::custom("capture domains are empty"));
                }
                Ok(values)
            }
        }
        self.0.enter::<D::Error>()?;
        let result = deserializer.deserialize_seq(DomainValues(self.0));
        self.0.leave();
        result
    }
}

/// Preserve the original index bound before extending vector backing.
pub(crate) struct Indices<'a>(pub(crate) &'a mut Scope);

impl<'de> DeserializeSeed<'de> for Indices<'_> {
    type Value = Vec<u32>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        decode_vector(self.0, deserializer, 64, false)
    }
}

/// Select an internal tag without collecting an owned generic JSON document.
pub(crate) fn tag(
    value: &RawValue,
    parent_depth: usize,
    field: &'static str,
    variants: &'static [(&'static str, usize)],
) -> Result<usize, Failure> {
    // Native internally tagged decoding first collects Content, including
    // unknown fields. Preserve its complete recursion/number validation.
    value_bound(value, parent_depth)?;
    struct Tag<'a>(&'a str, &'a [(&'static str, usize)]);
    impl<'de> Visitor<'de> for Tag<'_> {
        type Value = usize;

        fn expecting(&self, output: &mut Formatter<'_>) -> FmtResult {
            output.write_str("an internally tagged object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            struct Key<'a>(&'a str);
            impl<'de> DeserializeSeed<'de> for Key<'_> {
                type Value = bool;

                fn deserialize<D: Deserializer<'de>>(
                    self,
                    deserializer: D,
                ) -> Result<bool, D::Error> {
                    struct Name<'a>(&'a str);
                    impl<'de> Visitor<'de> for Name<'_> {
                        type Value = bool;
                        fn expecting(&self, output: &mut Formatter<'_>) -> FmtResult {
                            output.write_str("a field name")
                        }
                        fn visit_str<E: DeserializeError>(self, text: &str) -> Result<bool, E> {
                            Ok(text == self.0)
                        }
                    }
                    deserializer.deserialize_identifier(Name(self.0))
                }
            }
            struct Variant<'a>(&'a [(&'static str, usize)]);
            impl<'de> DeserializeSeed<'de> for Variant<'_> {
                type Value = usize;

                fn deserialize<D: Deserializer<'de>>(
                    self,
                    deserializer: D,
                ) -> Result<usize, D::Error> {
                    struct Name<'a>(&'a [(&'static str, usize)]);
                    impl<'de> Visitor<'de> for Name<'_> {
                        type Value = usize;
                        fn expecting(&self, output: &mut Formatter<'_>) -> FmtResult {
                            output.write_str("a known variant")
                        }
                        fn visit_str<E: DeserializeError>(self, text: &str) -> Result<usize, E> {
                            self.0
                                .iter()
                                .find_map(|(name, index)| (*name == text).then_some(*index))
                                .ok_or_else(|| E::custom("unknown JSON variant"))
                        }
                    }
                    deserializer.deserialize_identifier(Name(self.0))
                }
            }
            let mut selected = None;
            while let Some(is_tag) = map.next_key_seed(Key(self.0))? {
                if is_tag {
                    if selected.is_some() {
                        return Err(A::Error::custom("duplicate JSON tag"));
                    }
                    selected = Some(map.next_value_seed(Variant(self.1))?);
                } else {
                    ignore(&mut map)?;
                }
            }
            selected.ok_or_else(|| A::Error::custom("missing JSON tag"))
        }
    }
    let mut parser = SerdeJsonDeserializer::from_str(value.get());
    let result = parser
        .deserialize_map(Tag(field, variants))
        .map_err(|_| Failure::Malformed)?;
    parser.end().map_err(|_| Failure::Malformed)?;
    Ok(result)
}

/// A schema-specific object visitor preserves native maps and field-order sequences.
macro_rules! decode_json_object_body {
    ($scope:expr, $deserializer:expr, $ty:ty, $($constructor:ident)::+,
     $deny:expr, $tag:expr, { $( $variant:ident / $field:ident : $kind:ty => $wire:literal,
        $read:ident, $map_default:expr, $sequence_default:expr );* $(;)? }) => {{
        enum Field { $( $variant, )* Tag, Unknown }
        impl<'de> serde::Deserialize<'de> for Field {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct Fields;
                impl<'de> serde::de::Visitor<'de> for Fields {
                    type Value = Field;
                    fn expecting(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        output.write_str("a JSON field name")
                    }
                    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Field, E> {
                        match text {
                            $( $wire => Ok(Field::$variant), )*
                            _ => match $tag {
                                Some(tag) if text == tag => Ok(Field::Tag),
                                _ => Ok(Field::Unknown),
                            },
                        }
                    }
                }
                deserializer.deserialize_identifier(Fields)
            }
        }
        struct Object<'a>(&'a mut $crate::ingress::decode::Scope);
        impl<'de> serde::de::Visitor<'de> for Object<'_> {
            type Value = $ty;
            fn expecting(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                output.write_str("the original JSON object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                $( let mut $field: Option<$kind> = None; )*
                while let Some(field) = map.next_key::<Field>()? {
                    match field {
                        $( Field::$variant => {
                            if $field.is_some() { return Err(serde::de::Error::custom("duplicate JSON field")); }
                            $field = Some(decode_json_read_value!(map, self.0, $kind, $read)?);
                        }, )*
                        Field::Tag => $crate::ingress::decode::ignore(&mut map)?,
                        Field::Unknown => {
                            if $deny { return Err(serde::de::Error::custom("unknown JSON field")); }
                            $crate::ingress::decode::ignore(&mut map)?;
                        }
                    }
                }
                $( let $field = match $field { Some(value) => value, None => $map_default }; )*
                Ok($($constructor)::+ { $( $field, )* })
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut sequence: A) -> Result<Self::Value, A::Error> {
                $( let $field = match decode_json_read_element!(sequence, self.0, $kind, $read)? {
                    Some(value) => value,
                    None => $sequence_default,
                }; )*
                Ok($($constructor)::+ { $( $field, )* })
            }
        }
        $deserializer.deserialize_struct(stringify!($($constructor)::+), &[$( $wire, )*], Object($scope))
    }};
}

macro_rules! decode_json_read_value {
    ($map:expr, $scope:expr, $kind:ty, plain) => {
        $map.next_value_seed($crate::ingress::decode::Seed::<$kind>(
            $scope,
            std::marker::PhantomData,
        ))
    };
    ($map:expr, $scope:expr, $kind:ty, present) => {
        $map.next_value_seed($crate::ingress::decode::Present::<_>(
            $scope,
            std::marker::PhantomData,
        ))
    };
    ($map:expr, $scope:expr, $kind:ty, domains) => {
        $map.next_value_seed($crate::ingress::decode::Domains($scope))
    };
    ($map:expr, $scope:expr, $kind:ty, indices) => {
        $map.next_value_seed($crate::ingress::decode::Indices($scope))
    };
}

macro_rules! decode_json_read_element {
    ($sequence:expr, $scope:expr, $kind:ty, plain) => {
        $sequence.next_element_seed($crate::ingress::decode::Seed::<$kind>(
            $scope,
            std::marker::PhantomData,
        ))
    };
    ($sequence:expr, $scope:expr, $kind:ty, present) => {
        $sequence.next_element_seed($crate::ingress::decode::Present::<_>(
            $scope,
            std::marker::PhantomData,
        ))
    };
    ($sequence:expr, $scope:expr, $kind:ty, domains) => {
        $sequence.next_element_seed($crate::ingress::decode::Domains($scope))
    };
    ($sequence:expr, $scope:expr, $kind:ty, indices) => {
        $sequence.next_element_seed($crate::ingress::decode::Indices($scope))
    };
}

macro_rules! decode_json_object {
    ($($ty:ident)::+, $deny:expr, { $( $variant:ident / $field:ident : $kind:ty => $wire:literal,
        $read:ident, $map_default:expr, $sequence_default:expr );* $(;)? } $(, scratch = $scratch:path)?) => {
        impl $crate::ingress::decode::Decode for $($ty)::+ {
            $(fn scratch_input(original:&ByteBudget,input:&[u8])->Result<usize,Failure> {
                $scratch(original,input)
            })?
            fn decode<'de, D: serde::Deserializer<'de>>(
                scope: &mut $crate::ingress::decode::Scope,
                deserializer: D,
            ) -> Result<Self, D::Error> {
                scope.enter::<D::Error>()?;
                let result = decode_json_object_body!(scope, deserializer, $($ty)::+, $($ty)::+,
                    $deny, None::<&str>, { $( $variant / $field: $kind => $wire, $read, $map_default, $sequence_default; )* });
                scope.leave();
                result
            }
            fn copy_value(&self, scope: &mut $crate::ingress::decode::Scope) -> Result<Self, $crate::ingress::decode::Failure> {
                Ok(Self { $( $field: $crate::ingress::decode::Decode::copy_value(&self.$field, scope)?, )* })
            }
        }
    };
}

mod commissioning;
#[path = "types.rs"]
mod types;

#[cfg(test)]
#[path = "../../../tests/unit/ingress/topology_input.rs"]
mod topology_input;
