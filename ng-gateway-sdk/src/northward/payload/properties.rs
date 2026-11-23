//! Borrowed metadata preflight before headers/property backing allocation.
use super::RenderContext;
use crate::error::{NorthwardError, NorthwardResult};
use std::{
    collections::HashMap,
    fmt::{self, Write},
};

/// Exact wire-text value; integer formatting needs no temporary String to measure.
#[derive(Clone, Copy)]
enum PropertyValue<'a> {
    /// Original borrowed UTF-8 value.
    Text(&'a str),
    /// Canonical signed decimal representation used by existing properties.
    Integer(i64),
}
impl PropertyValue<'_> {
    /// Measure decimal signs/digits and UTF-8 byte lengths before copying.
    fn bytes(self) -> usize {
        match self {
            Self::Text(value) => value.len(),
            Self::Integer(value) => {
                let digits = if value == 0 {
                    1
                } else {
                    value.unsigned_abs().ilog10() as usize + 1
                };
                digits + usize::from(value < 0)
            }
        }
    }
}
impl fmt::Display for PropertyValue<'_> {
    /// Preserve the original text and integer wire representation without escaping.
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(value) => out.write_str(value),
            Self::Integer(value) => write!(out, "{value}"),
        }
    }
}

/// One exact, non-growing String receiver after whole-set admission succeeds.
struct Text {
    /// The fallibly allocated text backing.
    value: String,
    /// Validated byte length, never extended by fmt::Write.
    limit: usize,
}
impl fmt::Write for Text {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        if self
            .value
            .len()
            .checked_add(value.len())
            .is_none_or(|size| size > self.limit)
        {
            return Err(fmt::Error);
        }
        self.value.push_str(value);
        Ok(())
    }
}
impl<'a> TryFrom<PropertyValue<'a>> for String {
    type Error = NorthwardError;
    /// Allocate only the exact measured byte extent; no unbounded to_string fallback.
    fn try_from(property: PropertyValue<'a>) -> NorthwardResult<Self> {
        let limit = property.bytes();
        let mut value = String::new();
        value
            .try_reserve_exact(limit)
            .map_err(|_| NorthwardError::MemoryAdmission {
                kind: std::io::ErrorKind::OutOfMemory,
            })?;
        let mut output = Text { value, limit };
        write!(output, "{property}").map_err(|_| NorthwardError::SerializationError {
            reason: "property formatting exceeded admitted backing".into(),
        })?;
        Ok(output.value)
    }
}

impl RenderContext<'_> {
    /// Preflight all mandatory and optional property bytes before copying any field.
    /// This is the existing logical wire ceiling, not native lifetime byte admission.
    pub fn message_properties(&self, limit: usize) -> NorthwardResult<HashMap<String, String>> {
        let properties = [
            Some(("app_id", PropertyValue::Integer(i64::from(self.app_id)))),
            Some(("app_name", PropertyValue::Text(&self.app_name))),
            Some(("plugin_type", PropertyValue::Text(&self.plugin_type))),
            Some(("event_kind", PropertyValue::Text(self.event_kind.as_str()))),
            Some(("ts_ms", PropertyValue::Integer(self.ts.timestamp_millis()))),
            Some(("ts_origin", PropertyValue::Text("batch"))),
            Some((
                "device_id",
                PropertyValue::Integer(i64::from(self.device_id)),
            )),
            Some(("device_name", PropertyValue::Text(self.device_name))),
            self.device_type
                .map(|value| ("device_type", PropertyValue::Text(value))),
            self.channel_name
                .as_deref()
                .map(|value| ("channel_name", PropertyValue::Text(value))),
        ];
        let mut bytes = 0usize;
        let mut count = 0usize;
        for (key, value) in properties.iter().flatten() {
            bytes = bytes
                .checked_add(key.len())
                .and_then(|size| size.checked_add(value.bytes()))
                .filter(|size| *size <= limit)
                .ok_or_else(|| NorthwardError::SerializationError {
                    reason: "message properties exceed reserved payload budget".into(),
                })?;
            count += 1;
        }
        let mut output = HashMap::new();
        output
            .try_reserve(count)
            .map_err(|_| NorthwardError::MemoryAdmission {
                kind: std::io::ErrorKind::OutOfMemory,
            })?;
        for (key, value) in properties.into_iter().flatten() {
            output.insert(
                String::try_from(PropertyValue::Text(key))?,
                String::try_from(value)?,
            );
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::northward::payload::UplinkEventKind;
    use std::{error::Error, sync::Arc};

    /// Keep fixed fields, optional empty values and negative timestamps byte-exact.
    #[test]
    fn exact_metadata_budget_keeps_original_fields_and_optional_values(
    ) -> Result<(), Box<dyn Error>> {
        let context = RenderContext {
            control: crate::northward::mapping::control::MappingControl::default(),
            app_id: i32::MIN,
            app_name: Arc::from("界&app"),
            plugin_type: Arc::from("pulsar"),
            event_kind: UplinkEventKind::Telemetry,
            ts: chrono::DateTime::from_timestamp_millis(-1).ok_or("timestamp")?,
            device_id: -9,
            device_name: "device",
            device_type: Some(""),
            channel_name: Some(Arc::from("通道")),
        };
        let expected = context.message_properties(16384)?;
        let bytes = expected
            .iter()
            .map(|(key, value)| key.len() + value.len())
            .sum();
        assert_eq!(context.message_properties(bytes)?, expected);
        assert!(matches!(
            context.message_properties(bytes - 1),
            Err(NorthwardError::SerializationError { .. })
        ));
        assert_eq!(
            expected.get("app_id").map(String::as_str),
            Some("-2147483648")
        );
        assert_eq!(expected.get("ts_ms").map(String::as_str), Some("-1"));
        assert_eq!(expected.get("ts_origin").map(String::as_str), Some("batch"));
        assert_eq!(expected.get("device_type").map(String::as_str), Some(""));
        assert_eq!(expected.len(), 10);
        Ok(())
    }

    /// A large optional field refuses before backing is copied and does not poison recovery.
    #[test]
    fn metadata_refusal_and_missing_optionals_recover_without_state() -> Result<(), Box<dyn Error>>
    {
        let huge = "界".repeat(65536);
        let mut context = RenderContext {
            control: crate::northward::mapping::control::MappingControl::default(),
            app_id: 1,
            app_name: Arc::from("app"),
            plugin_type: Arc::from("pulsar"),
            event_kind: UplinkEventKind::Telemetry,
            ts: chrono::DateTime::UNIX_EPOCH,
            device_id: 0,
            device_name: "device",
            device_type: Some(&huge),
            channel_name: None,
        };
        assert!(matches!(
            context.message_properties(128),
            Err(NorthwardError::SerializationError { .. })
        ));
        context.device_type = None;
        let output = context.message_properties(16384)?;
        assert_eq!(output.len(), 8);
        assert!(!output.contains_key("device_type"));
        assert!(!output.contains_key("channel_name"));
        Ok(())
    }

    /// Exact decimal sizing includes zero, the negative sign and i64::MIN.
    #[test]
    fn measured_integer_text_matches_standard_decimal_formatting() -> Result<(), Box<dyn Error>> {
        for value in [i64::MIN, -10, -1, 0, 1, 10, i64::MAX] {
            let property = PropertyValue::Integer(value);
            let text = String::try_from(property)?;
            assert_eq!(text, value.to_string());
            assert_eq!(text.len(), property.bytes());
        }
        Ok(())
    }
}
