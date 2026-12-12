//! Direct zero-JSON-round-trip `DeliveryView` -> `jmespath::Variable` builder (P06.13).
//!
//! Replaces the 4-stage `MappingInput -> serde_json::to_writer -> PayloadBuffer -> serde_json::Value
//! -> native_mapping_input -> jmespath::Variable` pipeline with a single bounded direct pass
//! guided by [`MappingDependency`]. Enforces `max_depth`, `max_value_nodes`, `max_value_bytes`,
//! `max_work_units`, deadline, and cancellation at every node.

use super::{
    control::MappingControl,
    dependency::{MappingDependency, RootFlags, SampleFilter},
    input::{decode, from_serializable},
    native_error, MappingError, MappingLimits,
};
use chrono::{DateTime, SecondsFormat, Utc};
use jmespath::{Context, Rcvar, Variable};
use ng_gateway_sdk::{
    delivery_view::{BorrowedMetadata, DeliveryView, SampleSliceView},
    sdk,
};
use serde::{
    ser::{Error as SerializeError, Impossible, SerializeMap, SerializeSeq, SerializeStruct},
    Serialize, Serializer,
};
use serde_json::{
    ser::{CompactFormatter, Formatter as JsonFormatter},
    Number, Value,
};
use std::{
    collections::BTreeMap,
    fmt::{self, Display, Result as FmtResult, Write as FmtWrite},
    io::Cursor,
    str::from_utf8,
    sync::Arc,
};

/// Application-level metadata header passed to direct `jmespath::Variable` construction.
pub(crate) struct DirectRenderHeader<'a> {
    /// Plugin type identifier (e.g. `"kafka"`, `"pulsar"`).
    pub(crate) plugin_type: &'a str,
    /// Numeric northward application identifier.
    pub(crate) app_id: i32,
    /// Human-readable application name.
    pub(crate) app_name: &'a str,
}

/// Build a bounded `jmespath::Variable` input tree directly from a borrowed [`DeliveryView`].
pub(crate) fn build_direct_variable(
    header: DirectRenderHeader<'_>,
    view: DeliveryView<'_>,
    dependency: &MappingDependency,
    limits: &MappingLimits,
    control: &MappingControl,
    context: &mut Context<'_>,
) -> Result<Rcvar, MappingError> {
    let mut builder = VarBuilder {
        limits,
        control,
        context,
        nodes: 0,
        bytes: 0,
    };
    builder.build_root(
        header.plugin_type,
        header.app_id,
        header.app_name,
        view,
        dependency,
    )
}

struct VarBuilder<'a, 'ctx> {
    limits: &'a MappingLimits,
    control: &'a MappingControl,
    context: &'a mut Context<'ctx>,
    nodes: usize,
    bytes: usize,
}

impl VarBuilder<'_, '_> {
    fn check_node(&mut self, depth: usize, extra_bytes: usize) -> Result<(), MappingError> {
        self.control.check()?;
        if depth > self.limits.max_depth {
            return Err(MappingError::Resource("mapping input depth".into()));
        }
        self.nodes = self
            .nodes
            .checked_add(1)
            .filter(|n| *n <= self.limits.max_value_nodes)
            .ok_or_else(|| MappingError::Resource("mapping input nodes".into()))?;
        self.bytes = self
            .bytes
            .checked_add(extra_bytes)
            .filter(|b| *b <= self.limits.max_value_bytes)
            .ok_or_else(|| MappingError::Resource("mapping input bytes".into()))?;
        self.context
            .work(extra_bytes.saturating_add(1))
            .map_err(native_error)?;
        Ok(())
    }

    fn insert_field(
        &mut self,
        map: &mut BTreeMap<String, Rcvar>,
        key: &str,
        value: Rcvar,
    ) -> Result<(), MappingError> {
        self.bytes = self
            .bytes
            .checked_add(key.len())
            .filter(|b| *b <= self.limits.max_value_bytes)
            .ok_or_else(|| MappingError::Resource("mapping input bytes".into()))?;
        self.context.work(key.len()).map_err(native_error)?;
        map.insert(key.to_owned(), value);
        Ok(())
    }

    fn var_null(&mut self, depth: usize) -> Result<Rcvar, MappingError> {
        self.check_node(depth, 0)?;
        Ok(Arc::new(Variable::Null))
    }

    fn var_bool(&mut self, depth: usize, value: bool) -> Result<Rcvar, MappingError> {
        self.check_node(depth, 0)?;
        Ok(Arc::new(Variable::Bool(value)))
    }

    fn var_str(&mut self, depth: usize, value: &str) -> Result<Rcvar, MappingError> {
        self.check_node(depth, value.len())?;
        Ok(Arc::new(Variable::String(value.to_owned())))
    }

    fn var_owned_str(&mut self, depth: usize, value: String) -> Result<Rcvar, MappingError> {
        self.check_node(depth, value.len())?;
        Ok(Arc::new(Variable::String(value)))
    }

    fn var_i64_num(&mut self, depth: usize, value: i64) -> Result<Rcvar, MappingError> {
        let width = decimal_i64_len(value);
        self.check_node(depth, width)?;
        Ok(Arc::new(Variable::Number(Number::from(value))))
    }

    fn var_u64_num(&mut self, depth: usize, value: u64) -> Result<Rcvar, MappingError> {
        let width = decimal_u64_len(value);
        self.check_node(depth, width)?;
        Ok(Arc::new(Variable::Number(Number::from(value))))
    }

    fn var_f64_num(&mut self, depth: usize, value: f64) -> Result<Rcvar, MappingError> {
        if let Some(num) = Number::from_f64(value) {
            self.check_node(depth, 16)?;
            Ok(Arc::new(Variable::Number(num)))
        } else {
            self.var_null(depth)
        }
    }

    fn var_datetime(&mut self, depth: usize, dt: DateTime<Utc>) -> Result<Rcvar, MappingError> {
        let text = dt.to_rfc3339_opts(SecondsFormat::AutoSi, true);
        self.var_owned_str(depth, text)
    }

    fn build_root(
        &mut self,
        plugin_type: &str,
        app_id: i32,
        app_name: &str,
        view: DeliveryView<'_>,
        dep: &MappingDependency,
    ) -> Result<Rcvar, MappingError> {
        self.check_node(1, 0)?;
        let mut root = BTreeMap::new();
        let all = dep.needs_all_roots;

        if all || dep.roots.contains(RootFlags::BOOT_CONTRACT) {
            let v = self.var_str(2, sdk::SDK_BOOT_CONTRACT)?;
            self.insert_field(&mut root, "boot_contract", v)?;
        }
        if all || dep.roots.contains(RootFlags::EVENT_KIND) {
            let v = self.var_str(2, view.envelope_kind().as_str())?;
            self.insert_field(&mut root, "event_kind", v)?;
        }
        if all || dep.roots.contains(RootFlags::TS_MS) {
            let v = self.var_i64_num(2, view.timestamp_ms())?;
            self.insert_field(&mut root, "ts_ms", v)?;
        }
        if all || dep.roots.contains(RootFlags::APP) {
            let v = self.build_app(2, app_id, app_name, plugin_type)?;
            self.insert_field(&mut root, "app", v)?;
        }
        if all || dep.roots.contains(RootFlags::DEVICE) {
            let v =
                self.build_device(2, view.device_id(), view.device_name(), view.device_type())?;
            self.insert_field(&mut root, "device", v)?;
        }
        if all || dep.roots.contains(RootFlags::DATA) {
            let v = self.build_data(2, view, dep)?;
            self.insert_field(&mut root, "data", v)?;
        }
        Ok(Arc::new(Variable::Object(root)))
    }

    fn build_app(
        &mut self,
        depth: usize,
        app_id: i32,
        app_name: &str,
        plugin_type: &str,
    ) -> Result<Rcvar, MappingError> {
        self.check_node(depth, 0)?;
        let mut map = BTreeMap::new();
        let id = self.var_i64_num(depth + 1, i64::from(app_id))?;
        self.insert_field(&mut map, "id", id)?;
        let name = self.var_str(depth + 1, app_name)?;
        self.insert_field(&mut map, "name", name)?;
        let ptype = self.var_str(depth + 1, plugin_type)?;
        self.insert_field(&mut map, "plugin_type", ptype)?;
        Ok(Arc::new(Variable::Object(map)))
    }

    fn build_device(
        &mut self,
        depth: usize,
        device_id: i32,
        device_name: &str,
        device_type: Option<&str>,
    ) -> Result<Rcvar, MappingError> {
        self.check_node(depth, 0)?;
        let mut map = BTreeMap::new();
        let id = self.var_i64_num(depth + 1, i64::from(device_id))?;
        self.insert_field(&mut map, "id", id)?;
        let name = self.var_str(depth + 1, device_name)?;
        self.insert_field(&mut map, "name", name)?;
        if let Some(dt) = device_type {
            let dtype = self.var_str(depth + 1, dt)?;
            self.insert_field(&mut map, "type", dtype)?;
        }
        Ok(Arc::new(Variable::Object(map)))
    }

    fn build_data(
        &mut self,
        depth: usize,
        view: DeliveryView<'_>,
        dep: &MappingDependency,
    ) -> Result<Rcvar, MappingError> {
        self.check_node(depth, 0)?;
        let mut outer = BTreeMap::new();
        match view {
            DeliveryView::DeviceConnected(d) => {
                let inner =
                    self.build_lifecycle(depth + 1, d.device_id, d.device_name, d.device_type)?;
                self.insert_field(&mut outer, "DeviceConnected", inner)?;
            }
            DeliveryView::DeviceDisconnected(d) => {
                let inner =
                    self.build_lifecycle(depth + 1, d.device_id, d.device_name, d.device_type)?;
                self.insert_field(&mut outer, "DeviceDisconnected", inner)?;
            }
            DeliveryView::Telemetry(t) => {
                self.check_node(depth + 1, 0)?;
                let mut inner = BTreeMap::new();
                let did = self.var_i64_num(depth + 2, i64::from(t.device_id))?;
                self.insert_field(&mut inner, "device_id", did)?;
                let dname = self.var_str(depth + 2, t.device_name)?;
                self.insert_field(&mut inner, "device_name", dname)?;
                let ts = self.var_datetime(depth + 2, t.timestamp)?;
                self.insert_field(&mut inner, "timestamp", ts)?;

                let filter = if dep.needs_all_data {
                    &SampleFilter::All
                } else {
                    &dep.telemetry_values
                };
                if filter.is_needed() {
                    let values = self.build_sample_array(depth + 2, t.values, filter)?;
                    self.insert_field(&mut inner, "values", values)?;
                }
                if dep.needs_all_data || dep.needs_telemetry_metadata {
                    let meta = self.build_metadata(depth + 2, t.metadata)?;
                    self.insert_field(&mut inner, "metadata", meta)?;
                }
                self.insert_field(&mut outer, "Telemetry", Arc::new(Variable::Object(inner)))?;
            }
            DeliveryView::Attributes(a) => {
                self.check_node(depth + 1, 0)?;
                let mut inner = BTreeMap::new();
                let did = self.var_i64_num(depth + 2, i64::from(a.device_id))?;
                self.insert_field(&mut inner, "device_id", did)?;
                let dname = self.var_str(depth + 2, a.device_name)?;
                self.insert_field(&mut inner, "device_name", dname)?;
                let ts = self.var_datetime(depth + 2, a.timestamp)?;
                self.insert_field(&mut inner, "timestamp", ts)?;

                let client_f = if dep.needs_all_data {
                    &SampleFilter::All
                } else {
                    &dep.client_attributes
                };
                if client_f.is_needed() {
                    let arr = self.build_sample_array(depth + 2, a.client_attributes, client_f)?;
                    self.insert_field(&mut inner, "client_attributes", arr)?;
                }
                let shared_f = if dep.needs_all_data {
                    &SampleFilter::All
                } else {
                    &dep.shared_attributes
                };
                if shared_f.is_needed() {
                    let arr = self.build_sample_array(depth + 2, a.shared_attributes, shared_f)?;
                    self.insert_field(&mut inner, "shared_attributes", arr)?;
                }
                let server_f = if dep.needs_all_data {
                    &SampleFilter::All
                } else {
                    &dep.server_attributes
                };
                if server_f.is_needed() {
                    let arr = self.build_sample_array(depth + 2, a.server_attributes, server_f)?;
                    self.insert_field(&mut inner, "server_attributes", arr)?;
                }
                self.insert_field(&mut outer, "Attributes", Arc::new(Variable::Object(inner)))?;
            }
            DeliveryView::Alarm(a) => {
                let value = from_serializable(a, self.limits, self.control)?;
                let inner = self.convert_json_value(depth + 1, &value)?;
                self.insert_field(&mut outer, "Alarm", inner)?;
            }
            DeliveryView::RpcResponse(r) => {
                let value = from_serializable(r, self.limits, self.control)?;
                let inner = self.convert_json_value(depth + 1, &value)?;
                self.insert_field(&mut outer, "RpcResponse", inner)?;
            }
            DeliveryView::WritePointResponse(r) => {
                let value = from_serializable(r, self.limits, self.control)?;
                let inner = self.convert_json_value(depth + 1, &value)?;
                self.insert_field(&mut outer, "WritePointResponse", inner)?;
            }
        }
        Ok(Arc::new(Variable::Object(outer)))
    }

    fn build_lifecycle(
        &mut self,
        depth: usize,
        device_id: i32,
        device_name: &str,
        device_type: &str,
    ) -> Result<Rcvar, MappingError> {
        self.check_node(depth, 0)?;
        let mut map = BTreeMap::new();
        let did = self.var_i64_num(depth + 1, i64::from(device_id))?;
        self.insert_field(&mut map, "device_id", did)?;
        let dname = self.var_str(depth + 1, device_name)?;
        self.insert_field(&mut map, "device_name", dname)?;
        let dtype = self.var_str(depth + 1, device_type)?;
        self.insert_field(&mut map, "device_type", dtype)?;
        Ok(Arc::new(Variable::Object(map)))
    }

    fn build_metadata(
        &mut self,
        depth: usize,
        meta: BorrowedMetadata<'_>,
    ) -> Result<Rcvar, MappingError> {
        match meta {
            BorrowedMetadata::Empty => {
                self.check_node(depth, 0)?;
                Ok(Arc::new(Variable::Object(BTreeMap::new())))
            }
            BorrowedMetadata::Map(map) => {
                self.check_node(depth, 0)?;
                let mut out = BTreeMap::new();
                for (k, v) in map {
                    let converted = self.convert_json_value(depth + 1, v)?;
                    self.insert_field(&mut out, k, converted)?;
                }
                Ok(Arc::new(Variable::Object(out)))
            }
            BorrowedMetadata::RawJson(raw) => {
                let decoded = decode(raw.as_bytes(), self.limits, self.control)?;
                self.convert_json_value(depth, &decoded)
            }
        }
    }

    fn build_sample_array(
        &mut self,
        depth: usize,
        samples: SampleSliceView<'_>,
        filter: &SampleFilter,
    ) -> Result<Rcvar, MappingError> {
        self.check_node(depth, 0)?;
        let mut arr = Vec::new();
        for sample in samples.iter() {
            self.control.check()?;
            if !filter.matches(sample.point_id, sample.point_key) {
                continue;
            }
            arr.try_reserve(1).map_err(|_| MappingError::Allocation)?;
            arr.push(sample.serialize(VariableSerializer {
                builder: self,
                depth: depth + 1,
            })?);
        }
        Ok(Arc::new(Variable::Array(arr)))
    }

    fn convert_json_value(&mut self, depth: usize, value: &Value) -> Result<Rcvar, MappingError> {
        match value {
            Value::Null => self.var_null(depth),
            Value::Bool(v) => self.var_bool(depth, *v),
            Value::Number(n) => {
                self.check_node(depth, 16)?;
                Ok(Arc::new(Variable::Number(n.clone())))
            }
            Value::String(s) => self.var_str(depth, s),
            Value::Array(items) => {
                self.check_node(depth, 0)?;
                let mut arr = Vec::new();
                arr.try_reserve_exact(items.len())
                    .map_err(|_| MappingError::Allocation)?;
                for item in items {
                    arr.push(self.convert_json_value(depth + 1, item)?);
                }
                Ok(Arc::new(Variable::Array(arr)))
            }
            Value::Object(entries) => {
                self.check_node(depth, 0)?;
                let mut map = BTreeMap::new();
                for (k, v) in entries {
                    let child = self.convert_json_value(depth + 1, v)?;
                    self.insert_field(&mut map, k, child)?;
                }
                Ok(Arc::new(Variable::Object(map)))
            }
        }
    }
}

fn decimal_i64_len(value: i64) -> usize {
    let digits = if value == 0 {
        1
    } else {
        value.unsigned_abs().ilog10() as usize + 1
    };
    digits + usize::from(value < 0)
}

fn decimal_u64_len(value: u64) -> usize {
    if value == 0 {
        1
    } else {
        value.ilog10() as usize + 1
    }
}

/// Feed the very same Serde representation used for canonical sample JSON directly
/// into the bounded interpreter tree. No full sample JSON buffer or second field
/// catalogue is involved.
struct VariableSerializer<'b, 'a, 'c> {
    builder: &'b mut VarBuilder<'a, 'c>,
    depth: usize,
}

impl SerializeError for MappingError {
    fn custom<T: Display>(msg: T) -> Self {
        Self::InvalidRule(msg.to_string())
    }
}

struct Sequence<'b, 'a, 'c> {
    at: VariableSerializer<'b, 'a, 'c>,
    values: Vec<Rcvar>,
}

impl SerializeSeq for Sequence<'_, '_, '_> {
    type Ok = Rcvar;
    type Error = MappingError;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, item: &T) -> Result<(), MappingError> {
        let value = item.serialize(self.at.child())?;
        self.values
            .try_reserve(1)
            .map_err(|_| MappingError::Allocation)?;
        self.values.push(value);
        Ok(())
    }
    fn end(self) -> Result<Rcvar, MappingError> {
        Ok(Arc::new(Variable::Array(self.values)))
    }
}

struct Object<'b, 'a, 'c> {
    at: VariableSerializer<'b, 'a, 'c>,
    fields: BTreeMap<String, Rcvar>,
    key: Option<String>,
}

impl SerializeStruct for Object<'_, '_, '_> {
    type Ok = Rcvar;
    type Error = MappingError;
    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<(), MappingError> {
        let value = value.serialize(self.at.child())?;
        self.at.builder.insert_field(&mut self.fields, key, value)
    }
    fn end(self) -> Result<Rcvar, MappingError> {
        Ok(Arc::new(Variable::Object(self.fields)))
    }
}

impl SerializeMap for Object<'_, '_, '_> {
    type Ok = Rcvar;
    type Error = MappingError;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), MappingError> {
        let Value::String(key) = serde_json::to_value(key).map_err(MappingError::InputJson)? else {
            return Err(MappingError::InvalidRule(
                "sample object key must be text".into(),
            ));
        };
        self.key = Some(key);
        Ok(())
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), MappingError> {
        let key = self
            .key
            .take()
            .ok_or_else(|| MappingError::InvalidRule("missing sample field key".into()))?;
        let value = value.serialize(self.at.child())?;
        self.at.builder.insert_field(&mut self.fields, &key, value)
    }
    fn end(self) -> Result<Rcvar, MappingError> {
        SerializeStruct::end(self)
    }
}

impl<'a, 'c> VariableSerializer<'_, 'a, 'c> {
    fn child(&mut self) -> VariableSerializer<'_, 'a, 'c> {
        VariableSerializer {
            builder: self.builder,
            depth: self.depth + 1,
        }
    }
}

/// Format wide integers, timestamps and binary hex incrementally under the same
/// work, cancellation and byte checks as native string fields.
struct BoundedText<'b, 'a, 'c> {
    at: &'b mut VarBuilder<'a, 'c>,
    text: String,
    failure: Option<MappingError>,
}

impl FmtWrite for BoundedText<'_, '_, '_> {
    fn write_str(&mut self, part: &str) -> FmtResult {
        let result = self.at.control.check().and_then(|()| {
            self.at.bytes = self
                .at
                .bytes
                .checked_add(part.len())
                .filter(|n| *n <= self.at.limits.max_value_bytes)
                .ok_or_else(|| MappingError::Resource("mapping input bytes".into()))?;
            self.at.context.work(part.len()).map_err(native_error)?;
            self.text
                .try_reserve(part.len())
                .map_err(|_| MappingError::Allocation)?;
            self.text.push_str(part);
            Ok(())
        });
        result.map_err(|err| {
            self.failure = Some(err);
            fmt::Error
        })
    }
}

impl<'b, 'a, 'c> Serializer for VariableSerializer<'b, 'a, 'c> {
    type Ok = Rcvar;
    type Error = MappingError;
    type SerializeSeq = Sequence<'b, 'a, 'c>;
    type SerializeMap = Object<'b, 'a, 'c>;
    type SerializeStruct = Object<'b, 'a, 'c>;
    type SerializeTuple = Impossible<Rcvar, MappingError>;
    type SerializeTupleStruct = Impossible<Rcvar, MappingError>;
    type SerializeTupleVariant = Impossible<Rcvar, MappingError>;
    type SerializeStructVariant = Impossible<Rcvar, MappingError>;
    fn serialize_bool(self, value: bool) -> Result<Rcvar, MappingError> {
        self.builder.var_bool(self.depth, value)
    }
    fn serialize_i8(self, value: i8) -> Result<Rcvar, MappingError> {
        self.builder.var_i64_num(self.depth, value.into())
    }
    fn serialize_i16(self, value: i16) -> Result<Rcvar, MappingError> {
        self.builder.var_i64_num(self.depth, value.into())
    }
    fn serialize_i32(self, value: i32) -> Result<Rcvar, MappingError> {
        self.builder.var_i64_num(self.depth, value.into())
    }
    fn serialize_i64(self, value: i64) -> Result<Rcvar, MappingError> {
        self.builder.var_i64_num(self.depth, value)
    }
    fn serialize_u8(self, value: u8) -> Result<Rcvar, MappingError> {
        self.builder.var_u64_num(self.depth, value.into())
    }
    fn serialize_u16(self, value: u16) -> Result<Rcvar, MappingError> {
        self.builder.var_u64_num(self.depth, value.into())
    }
    fn serialize_u32(self, value: u32) -> Result<Rcvar, MappingError> {
        self.builder.var_u64_num(self.depth, value.into())
    }
    fn serialize_u64(self, value: u64) -> Result<Rcvar, MappingError> {
        self.builder.var_u64_num(self.depth, value)
    }
    fn serialize_f64(self, value: f64) -> Result<Rcvar, MappingError> {
        self.builder.var_f64_num(self.depth, value)
    }
    fn serialize_str(self, value: &str) -> Result<Rcvar, MappingError> {
        self.builder.var_str(self.depth, value)
    }
    fn serialize_f32(self, value: f32) -> Result<Rcvar, MappingError> {
        // A JSON f32 uses its shortest round-tripping decimal, not the exact widened binary f64.
        let mut bytes = [0u8; 32];
        let mut out = Cursor::new(bytes.as_mut_slice());
        CompactFormatter
            .write_f32(&mut out, value)
            .map_err(|error| MappingError::InvalidRule(error.to_string()))?;
        let len = out.position() as usize;
        let decimal = from_utf8(&bytes[..len])
            .map_err(|error| MappingError::InvalidRule(error.to_string()))?;
        let number = decimal
            .parse::<f64>()
            .map_err(|error| MappingError::InvalidRule(error.to_string()))?;
        let num = Number::from_f64(number)
            .ok_or_else(|| MappingError::InvalidRule("non-finite canonical number".into()))?;
        self.builder.check_node(self.depth, len)?;
        Ok(Arc::new(Variable::Number(num)))
    }
    fn serialize_none(self) -> Result<Rcvar, MappingError> {
        self.builder.var_null(self.depth)
    }
    fn serialize_unit(self) -> Result<Rcvar, MappingError> {
        self.serialize_none()
    }
    fn serialize_some<T: Serialize + ?Sized>(self, v: &T) -> Result<Rcvar, MappingError> {
        v.serialize(self)
    }
    fn serialize_unit_struct(self, _: &'static str) -> Result<Rcvar, MappingError> {
        self.serialize_none()
    }
    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        name: &'static str,
    ) -> Result<Rcvar, MappingError> {
        self.serialize_str(name)
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        v: &T,
    ) -> Result<Rcvar, MappingError> {
        v.serialize(self)
    }
    fn serialize_char(self, v: char) -> Result<Rcvar, MappingError> {
        self.serialize_str(v.encode_utf8(&mut [0; 4]))
    }
    fn serialize_bytes(self, bytes: &[u8]) -> Result<Rcvar, MappingError> {
        bytes.serialize(self)
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, MappingError> {
        self.builder.check_node(self.depth, 0)?;
        Ok(Sequence {
            at: self,
            values: Vec::new(),
        })
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, MappingError> {
        self.builder.check_node(self.depth, 0)?;
        Ok(Object {
            at: self,
            fields: BTreeMap::new(),
            key: None,
        })
    }
    fn serialize_struct(
        self,
        _: &'static str,
        n: usize,
    ) -> Result<Self::SerializeStruct, MappingError> {
        self.serialize_map(Some(n))
    }
    fn collect_str<T: Display + ?Sized>(self, v: &T) -> Result<Rcvar, MappingError> {
        self.builder.check_node(self.depth, 0)?;
        let mut out = BoundedText {
            at: self.builder,
            text: String::new(),
            failure: None,
        };
        write!(&mut out, "{v}")
            .map_err(|_| out.failure.take().unwrap_or(MappingError::Allocation))?;
        Ok(Arc::new(Variable::String(out.text)))
    }
    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, MappingError> {
        Err(MappingError::InvalidRule(
            "unexpected sample wire representation".into(),
        ))
    }
    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct, MappingError> {
        Err(MappingError::InvalidRule(
            "unexpected sample wire representation".into(),
        ))
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, MappingError> {
        Err(MappingError::InvalidRule(
            "unexpected sample wire representation".into(),
        ))
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, MappingError> {
        Err(MappingError::InvalidRule(
            "unexpected sample wire representation".into(),
        ))
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<Rcvar, MappingError> {
        Err(MappingError::InvalidRule(
            "unexpected sample wire representation".into(),
        ))
    }
}
