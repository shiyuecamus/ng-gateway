//! Reject duplicate Cargo event and manifest fields before selecting a build.
use serde::{
    de::{
        value::MapDeserializer, DeserializeOwned, Error as _, IgnoredAny, MapAccess, SeqAccess,
        Visitor,
    },
    Deserialize, Deserializer,
};
use serde_json::{Map, Number, Value};
use std::{borrow::Cow, fmt, io::Read, iter};

struct Unique(Value);

struct UniqueVisitor;

/// Reader-backed JSON never borrows input strings. With arbitrary_precision,
/// serde_json can still supply its own static key for a numeric token.
#[derive(Deserialize)]
#[serde(transparent)]
struct Member<'a>(#[serde(borrow)] Cow<'a, str>);

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        input.deserialize_any(UniqueVisitor)
    }
}
impl<'de> Visitor<'de> for UniqueVisitor {
    type Value = Unique;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JSON with unique object members")
    }
    fn visit_bool<E>(self, value: bool) -> Result<Unique, E> {
        Ok(Unique(Value::Bool(value)))
    }
    fn visit_i64<E>(self, value: i64) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }
    fn visit_u64<E>(self, value: u64) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }
    fn visit_f64<E>(self, value: f64) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }
    fn visit_str<E>(self, value: &str) -> Result<Unique, E> {
        Ok(Unique(value.into()))
    }
    fn visit_unit<E>(self) -> Result<Unique, E> {
        Ok(Unique(Value::Null))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut values: A) -> Result<Unique, A::Error> {
        let mut array = Vec::new();
        while let Some(Unique(item)) = values.next_element()? {
            array.push(item);
        }
        Ok(Unique(Value::Array(array)))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut values: A) -> Result<Unique, A::Error> {
        let mut map = Map::new();
        while let Some(Member(field)) = values.next_key()? {
            let key = match field {
                Cow::Borrowed(tag) => {
                    let token = values.next_value::<String>()?;
                    if !map.is_empty() || values.next_key::<IgnoredAny>()?.is_some() {
                        return Err(A::Error::custom("Ambiguous JSON number"));
                    }
                    // Let Number authenticate the codec's key and literal. No
                    // input-supplied member can enter this branch.
                    let entry = iter::once((tag, token));
                    let number = Number::deserialize(MapDeserializer::<_, A::Error>::new(entry))?;
                    if !number.as_f64().is_some_and(f64::is_finite) {
                        return Err(A::Error::custom("Non-finite JSON number"));
                    }
                    return Ok(Unique(Value::Number(number)));
                }
                Cow::Owned(key) => key,
            };
            // A later typed decoding step must not reinterpret an actual object
            // as one of serde_json's in-band number or raw-value representations.
            if matches!(
                key.as_str(),
                "$serde_json::private::Number" | "$serde_json::private::RawValue"
            ) {
                return Err(A::Error::custom("Reserved JSON member in Cargo data"));
            }
            if map.contains_key(&key) {
                return Err(A::Error::custom(format!("Duplicate input field: {key}")));
            }
            map.insert(key, values.next_value::<Unique>()?.0);
        }
        Ok(Unique(Value::Object(map)))
    }
}

/// Reject ambiguous fields before converting Cargo JSON to a typed record.
pub(super) fn decode<T: DeserializeOwned>(stream: impl Read) -> anyhow::Result<T> {
    let Unique(value) = serde_json::from_reader(stream)?;
    Ok(serde_json::from_value(value)?)
}
