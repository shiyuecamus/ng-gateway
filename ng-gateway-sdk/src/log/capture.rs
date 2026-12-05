//! Bounded synchronous tracing-field capture in the allocating image.

use super::fields;
use crate::admission::{ByteBudget, ByteLease};
use serde::{ser::SerializeMap, Serialize, Serializer};
use std::{
    error::Error,
    fmt::{self, Arguments, Debug, Result as FmtResult, Write},
};
use tracing::field::{Field, Visit};

pub(crate) const EVENT_BYTES: usize = 8 * 1024;

#[derive(Serialize)]
#[serde(untagged)]
enum Value {
    Signed(i64),
    Unsigned(u64),
    Bool(bool),
    Text(String),
}

pub(crate) struct Fields {
    values: Vec<(&'static str, Value)>,
    pub message: String,
    remaining: usize,
    _scratch: ByteLease,
}

impl Fields {
    pub(super) fn new(budget: &ByteBudget, declared: usize) -> Option<Self> {
        let slots = declared.min(EVENT_BYTES / size_of::<(&str, Value)>());
        let credit = budget.reserve(2 * EVENT_BYTES + slots * size_of::<(&str, Value)>())?;
        let mut values = Vec::new();
        values.try_reserve_exact(slots).ok()?;
        Some(Self {
            values,
            message: String::new(),
            remaining: EVENT_BYTES,
            _scratch: credit,
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
    pub(crate) fn order(&mut self) {
        self.values.sort_unstable_by_key(|(name, _)| *name);
    }

    fn insert(&mut self, key: &Field, value: Value) {
        if key.name() == fields::MESSAGE {
            if let Value::Text(text) = value {
                self.message = text;
            }
        } else if self.values.len() < self.values.capacity() {
            self.values.push((key.name(), value));
        }
    }

    fn text(&mut self, field: &Field, value: Arguments<'_>) {
        if self.remaining == 0
            || field.name() != fields::MESSAGE && self.values.len() == self.values.capacity()
        {
            return;
        }
        let mut bounded = Text {
            data: String::new(),
            limit: self.remaining,
        };
        // Full output is intentionally truncated at an UTF-8 boundary by the writer.
        let _ = bounded.write_fmt(value);
        self.remaining = self.remaining.saturating_sub(bounded.data.capacity());
        self.insert(field, Value::Text(bounded.data));
    }
}

struct Text {
    data: String,
    limit: usize,
}
impl Write for Text {
    fn write_str(&mut self, value: &str) -> FmtResult {
        let room = self.limit.saturating_sub(self.data.len());
        let length = value.floor_char_boundary(room.min(value.len()));
        let needed = self.data.len() + length;
        if needed > self.data.capacity() {
            let target = needed
                .max(self.data.capacity().saturating_mul(2))
                .min(self.limit);
            self.data
                .try_reserve_exact(target - self.data.len())
                .map_err(|_| fmt::Error)?;
        }
        self.data.push_str(&value[..length]);
        if length != value.len() {
            Err(fmt::Error)
        } else {
            Ok(())
        }
    }
}

impl Visit for Fields {
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.insert(field, Value::Signed(value));
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.insert(field, Value::Unsigned(value));
    }
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.insert(field, Value::Bool(value));
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        self.text(field, format_args!("{value}"));
    }
    fn record_error(&mut self, field: &Field, value: &(dyn Error + 'static)) {
        self.text(field, format_args!("{value}"));
    }
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        self.text(field, format_args!("{value:?}"));
    }
}

impl Serialize for Fields {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.values.len()))?;
        for (key, value) in &self.values {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}
