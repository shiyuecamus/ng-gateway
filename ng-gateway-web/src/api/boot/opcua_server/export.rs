//! Resource admission for the actual OPC UA inspector-to-workbook conversion.

use super::{
    ExportMetadata, MaterializedNode, OpcuaServerRuntimeSnapshot, OVERVIEW_FIELDS, POINT_HEADERS,
};
use crate::response::{error::WebError, WebResult};
use ng_gateway_domain::settings::TemplateImport;
use rust_xlsxwriter::XlsxError;
use serde::{
    de::{DeserializeSeed, Error as DeserializeError, MapAccess, SeqAccess, Visitor},
    Deserializer,
};
use serde_json::{Deserializer as SerdeJsonDeserializer, Error as JsonError};
use std::{
    fmt::{Formatter, Result as FmtResult},
    mem,
};

/// Report a bounded producer refusal without retaining inspector-controlled text.
pub(super) fn limit(resource: &'static str) -> WebError {
    WebError::UnprocessableEntity(format!("OPC UA export limit exceeded: {resource}"))
}

/// Preserve the original workbook error class at the rendering boundary.
pub(super) fn xlsx_error(error: XlsxError) -> WebError {
    WebError::InternalError(format!("Excel generation failed: {error}"))
}

/// A no-DOM census precedes the unchanged native typed decoder.
/// Strings and geometrically grown vectors have a conservative application reservation;
/// private workbook/allocator control structures and RSS are not measured by this bound.
pub(super) fn decode(
    input: &[u8],
    policy: &TemplateImport,
    check: &mut dyn FnMut() -> WebResult<()>,
) -> WebResult<OpcuaServerRuntimeSnapshot> {
    let base = input
        .len()
        .checked_mul(2)
        .and_then(|n| {
            policy
                .max_export_bytes
                .checked_mul(2)
                .and_then(|m| n.checked_add(m))
        })
        .filter(|n| *n <= policy.capacity_bytes)
        .ok_or_else(|| limit("inspector encoded input and output reservation"))?;
    let mut census = Census {
        policy,
        check,
        base,
        strings: 0,
        vectors: 0,
        work: input.len(),
        failure: None,
    };
    census.step(0)?;
    let mut deserializer = SerdeJsonDeserializer::from_slice(input);
    let result = Bound(&mut census)
        .deserialize(&mut deserializer)
        .and_then(|()| deserializer.end());
    if let Some(error) = census.failure.take() {
        return Err(error);
    }
    result.map_err(decode_error)?;
    (census.check)()?;
    let snapshot = serde_json::from_slice(input).map_err(decode_error)?;
    (census.check)()?;
    Ok(snapshot)
}

/// Keep native Serde validation and diagnostics after resource admission.
fn decode_error(error: JsonError) -> WebError {
    WebError::InternalError(format!(
        "Failed to decode OPC UA Server inspector response: {error}"
    ))
}

/// Mutable counters contain no inspector-owned collection or copied string.
struct Census<'a> {
    policy: &'a TemplateImport,
    check: &'a mut dyn FnMut() -> WebResult<()>,
    base: usize,
    strings: usize,
    vectors: usize,
    work: usize,
    failure: Option<WebError>,
}
impl Census<'_> {
    /// Charge the finite byte/node work before the next Serde visit.
    fn step(&mut self, bytes: usize) -> WebResult<()> {
        (self.check)()?;
        self.work = self
            .work
            .checked_add(bytes)
            .and_then(|n| n.checked_add(1))
            .filter(|n| *n <= self.policy.limits.max_validation_work)
            .ok_or_else(|| limit("inspector decode work"))?;
        Ok(())
    }

    /// Check simultaneous decoded strings, vector growth and encoded output backing.
    fn capacity(&self) -> WebResult<()> {
        self.strings
            .checked_mul(3)
            .and_then(|n| n.checked_add(self.vectors))
            .and_then(|n| n.checked_add(self.base))
            .filter(|n| *n <= self.policy.capacity_bytes)
            .ok_or_else(|| limit("inspector decoded capacity"))?;
        Ok(())
    }

    /// Preserve cancellation/deadline/resource failures independently of Serde syntax errors.
    fn adapt<E: DeserializeError>(&mut self, result: WebResult<()>) -> Result<(), E> {
        result.map_err(|error| {
            self.failure = Some(error);
            E::custom("OPC UA export resource admission refused")
        })
    }
}

/// Recursively count JSON backing without constructing a parallel semantic model.
struct Bound<'a, 'b>(&'a mut Census<'b>);
impl<'de> DeserializeSeed<'de> for Bound<'_, '_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        let result = self.0.step(0);
        self.0.adapt(result)?;
        deserializer.deserialize_any(self)
    }
}
impl<'de> Visitor<'de> for Bound<'_, '_> {
    type Value = ();
    fn expecting(&self, output: &mut Formatter<'_>) -> FmtResult {
        output.write_str("a native inspector JSON value")
    }
    fn visit_unit<E: DeserializeError>(self) -> Result<(), E> {
        Ok(())
    }
    fn visit_bool<E: DeserializeError>(self, _: bool) -> Result<(), E> {
        Ok(())
    }
    fn visit_i64<E: DeserializeError>(self, _: i64) -> Result<(), E> {
        Ok(())
    }
    fn visit_u64<E: DeserializeError>(self, _: u64) -> Result<(), E> {
        Ok(())
    }
    fn visit_f64<E: DeserializeError>(self, _: f64) -> Result<(), E> {
        Ok(())
    }
    fn visit_str<E: DeserializeError>(self, value: &str) -> Result<(), E> {
        let result = (|| {
            self.0.step(value.len())?;
            if value.len() > self.0.policy.limits.max_cell_bytes {
                return Err(limit("inspector string bytes"));
            }
            self.0.strings = self
                .0
                .strings
                .checked_add(value.len())
                .filter(|n| *n <= self.0.policy.limits.max_mapped_bytes)
                .ok_or_else(|| limit("inspector mapped bytes"))?;
            self.0.capacity()
        })();
        self.0.adapt(result)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<(), A::Error> {
        let mut count = 0_usize;
        while sequence.next_element_seed(Bound(self.0))?.is_some() {
            count = count
                .checked_add(1)
                .ok_or_else(|| A::Error::custom("sequence overflow"))?;
        }
        let result = (|| {
            if count == 0 {
                return Ok(());
            }
            // Native JSON has no size hint. Bound the pinned Vec growth using the largest
            // element in the closed inspector DTO; endpoint/SAN arrays are smaller.
            let bytes = count
                .max(4)
                .checked_next_power_of_two()
                .and_then(|n| n.checked_mul(mem::size_of::<MaterializedNode>()))
                .and_then(|n| n.checked_mul(2))
                .ok_or_else(|| limit("inspector vector capacity"))?;
            self.0.vectors = self
                .0
                .vectors
                .checked_add(bytes)
                .ok_or_else(|| limit("inspector vector capacity"))?;
            self.0.capacity()
        })();
        self.0.adapt(result)
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while map.next_key_seed(Bound(self.0))?.is_some() {
            map.next_value_seed(Bound(self.0))?;
        }
        Ok(())
    }
}

/// Validate the actual two-sheet rectangle and text before the workbook copies values.
pub(super) fn check_cells(
    metadata: &ExportMetadata,
    snapshot: &OpcuaServerRuntimeSnapshot,
    policy: &TemplateImport,
    check: &mut dyn FnMut() -> WebResult<()>,
) -> WebResult<()> {
    let limits = &policy.limits;
    let rows = snapshot
        .materialized
        .len()
        .checked_add(1)
        .ok_or_else(|| limit("rows"))?;
    let overview_cells = (OVERVIEW_FIELDS.len() + 1) * 2;
    let cells = rows
        .checked_mul(POINT_HEADERS.len())
        .and_then(|n| n.checked_add(overview_cells))
        .filter(|n| *n <= limits.max_cells)
        .ok_or_else(|| limit("cells"))?;
    if limits.max_sheets < 2
        || rows.max(OVERVIEW_FIELDS.len() + 1) > limits.max_rows as usize
        || POINT_HEADERS.len() > limits.max_columns as usize
    {
        return Err(limit("sheets, rows or columns"));
    }
    let mut data = cells
        .checked_mul(mem::size_of::<f64>())
        .ok_or_else(|| limit("cell data"))?;
    let mut text = |bytes: usize, chars: usize| -> WebResult<()> {
        check()?;
        if bytes > limits.max_cell_bytes || chars > 32_767 {
            return Err(limit("cell text"));
        }
        data = data
            .checked_add(bytes)
            .filter(|n| *n <= limits.max_cell_data_bytes)
            .ok_or_else(|| limit("cell data"))?;
        Ok(())
    };
    for value in POINT_HEADERS.into_iter().chain(OVERVIEW_FIELDS).chain([
        "Field",
        "Value",
        &metadata.app_name,
        &metadata.plugin_type,
        &metadata.plugin_version,
        &snapshot.namespace_uri,
        &snapshot.application_uri,
        &snapshot.product_uri,
        &snapshot.bind_addr,
    ]) {
        text(value.len(), value.chars().count())?;
    }
    let joined = |values: &[String]| -> WebResult<(usize, usize)> {
        values.iter().try_fold(
            (
                values.len().saturating_sub(1),
                values.len().saturating_sub(1),
            ),
            |(bytes, chars), value| {
                Ok((
                    bytes
                        .checked_add(value.len())
                        .ok_or_else(|| limit("joined cell"))?,
                    chars
                        .checked_add(value.chars().count())
                        .ok_or_else(|| limit("joined cell"))?,
                ))
            },
        )
    };
    let (bytes, chars) = joined(&snapshot.advertised_endpoints)?;
    text(bytes, chars)?;
    if let Some(cert) = &snapshot.cert_summary {
        for value in [&cert.thumbprint_hex, &cert.common_name, &cert.san_uri] {
            text(value.len(), value.chars().count())?;
        }
        for values in [&cert.san_hostnames, &cert.san_ips] {
            let (bytes, chars) = joined(values)?;
            text(bytes, chars)?;
        }
        for value in [cert.not_before.to_rfc3339(), cert.not_after.to_rfc3339()] {
            text(value.len(), value.chars().count())?;
        }
        let suffix = format!(" ({} days to expiry)", cert.days_to_expiry);
        text(
            cert.health
                .len()
                .checked_add(suffix.len())
                .ok_or_else(|| limit("certificate health"))?,
            cert.health
                .chars()
                .count()
                .checked_add(suffix.len())
                .ok_or_else(|| limit("certificate health"))?,
        )?;
    } else {
        for _ in 8..=15 {
            text(15, 15)?;
        }
    }
    for row in &snapshot.materialized {
        for value in [
            row.channel_name.as_str(),
            &row.device_name,
            &row.point_key,
            &row.point_name,
            row.description.as_deref().unwrap_or_default(),
            &row.point_type,
            &row.node_id,
            &row.browse_path,
            &row.wire_data_type,
            &row.opcua_data_type,
            &row.logical_data_type,
            &row.access_mode,
            &row.opcua_access_level,
            row.unit.as_deref().unwrap_or_default(),
        ] {
            text(value.len(), value.chars().count())?;
        }
        for bound in [row.min_value, row.max_value].into_iter().flatten() {
            let value = bound.to_string();
            text(value.len(), value.len())?;
        }
        if [row.transform_scale, row.transform_offset]
            .into_iter()
            .flatten()
            .any(|n| !n.is_finite())
        {
            return Err(limit("non-finite numeric cell"));
        }
    }
    // Covers owned cell/string copies and encoded backing, without claiming private library RSS.
    data.checked_mul(3)
        .and_then(|n| {
            policy
                .max_export_bytes
                .checked_mul(2)
                .and_then(|m| n.checked_add(m))
        })
        .filter(|n| *n <= policy.capacity_bytes)
        .ok_or_else(|| limit("workbook payload reservation"))?;
    check()
}
