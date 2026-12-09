//! Direct zero-JSON-round-trip `DeliveryView` -> `jmespath::Variable` builder (P06.13).
//!
//! Replaces the 4-stage `MappingInput -> serde_json::to_writer -> PayloadBuffer -> serde_json::Value
//! -> native_mapping_input -> jmespath::Variable` pipeline with a single bounded direct pass
//! guided by [`MappingDependency`]. Enforces `max_depth`, `max_value_nodes`, `max_value_bytes`,
//! `max_work_units`, deadline, and cancellation at every node.

use super::{
    control::MappingControl,
    dependency::{MappingDependency, RootFlags, SampleFilter},
    native_error, MappingError, MappingLimits,
};
use chrono::{DateTime, SecondsFormat, Utc};
use jmespath::{Context, Rcvar, Variable};
use ng_gateway_models::{
    sample::{
        time::{
            DataTimeFallback, DataTimeOrigin, DataTimestamp, ProtocolTimeKind, SourceTimeStatus,
        },
        Freshness, QualityValidity, SampleUpdateKind,
    },
    value::data_type::DataType,
};
use ng_gateway_sdk::{
    delivery_view::{
        BorrowedMetadata, BorrowedPointSample, BorrowedRawQuality, BorrowedSampleOrigin,
        BorrowedSourceQuality, BorrowedTimeQuality, BorrowedValue, DeliveryView, SampleSliceView,
    },
    sdk,
};
use serde_json::{Number, Value};
use std::{collections::BTreeMap, fmt::Write as FmtWrite, sync::Arc};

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

    fn var_opt_bool(&mut self, depth: usize, value: Option<bool>) -> Result<Rcvar, MappingError> {
        match value {
            Some(v) => self.var_bool(depth, v),
            None => self.var_null(depth),
        }
    }

    fn var_datetime(&mut self, depth: usize, dt: DateTime<Utc>) -> Result<Rcvar, MappingError> {
        let text = dt.to_rfc3339_opts(SecondsFormat::AutoSi, true);
        self.var_owned_str(depth, text)
    }

    fn var_opt_datetime(
        &mut self,
        depth: usize,
        dt: Option<DateTime<Utc>>,
    ) -> Result<Rcvar, MappingError> {
        match dt {
            Some(ts) => self.var_datetime(depth, ts),
            None => self.var_null(depth),
        }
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
                let value = super::input::from_serializable(a, self.limits, self.control)?;
                let inner = self.convert_json_value(depth + 1, &value)?;
                self.insert_field(&mut outer, "Alarm", inner)?;
            }
            DeliveryView::RpcResponse(r) => {
                let value = super::input::from_serializable(r, self.limits, self.control)?;
                let inner = self.convert_json_value(depth + 1, &value)?;
                self.insert_field(&mut outer, "RpcResponse", inner)?;
            }
            DeliveryView::WritePointResponse(r) => {
                let value = super::input::from_serializable(r, self.limits, self.control)?;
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
                let decoded = super::input::decode(raw.as_bytes(), self.limits, self.control)?;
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
            arr.push(self.build_sample(depth + 1, &sample)?);
        }
        Ok(Arc::new(Variable::Array(arr)))
    }

    fn build_sample(
        &mut self,
        depth: usize,
        sample: &BorrowedPointSample<'_>,
    ) -> Result<Rcvar, MappingError> {
        sample.validate_time().map_err(|reason| {
            MappingError::InvalidRule(format!("invalid sample clock evidence: {reason}"))
        })?;
        self.check_node(depth, 0)?;
        let mut map = BTreeMap::new();
        let pid = self.var_i64_num(depth + 1, i64::from(sample.point_id))?;
        self.insert_field(&mut map, "pointId", pid)?;
        let pkey = self.var_str(depth + 1, sample.point_key)?;
        self.insert_field(&mut map, "pointKey", pkey)?;
        let val = self.build_sample_value(depth + 1, sample.value)?;
        self.insert_field(&mut map, "value", val)?;
        let vtype = match sample.value_type {
            Some(dt) => self.var_str(depth + 1, data_type_wire_name(dt))?,
            None => self.var_null(depth + 1)?,
        };
        self.insert_field(&mut map, "valueType", vtype)?;
        let sq = self.build_source_quality(depth + 1, &sample.source_quality)?;
        self.insert_field(&mut map, "sourceQuality", sq)?;
        let fresh = self.var_str(depth + 1, freshness_wire_name(sample.freshness))?;
        self.insert_field(&mut map, "freshness", fresh)?;
        let st = self.var_opt_datetime(depth + 1, sample.source_time)?;
        self.insert_field(&mut map, "sourceTime", st)?;
        let sts = self.var_str(
            depth + 1,
            source_time_status_wire_name(sample.source_time_status),
        )?;
        self.insert_field(&mut map, "sourceTimeStatus", sts)?;
        let tq = match &sample.time_quality {
            Some(q) => self.build_time_quality(depth + 1, q)?,
            None => self.var_null(depth + 1)?,
        };
        self.insert_field(&mut map, "timeQuality", tq)?;
        let pt = match sample.protocol_time {
            Some(p) => {
                self.check_node(depth + 1, 0)?;
                let mut pm = BTreeMap::new();
                let k = self.var_str(depth + 2, protocol_time_kind_wire_name(p.kind))?;
                self.insert_field(&mut pm, "kind", k)?;
                let t = self.var_datetime(depth + 2, p.time)?;
                self.insert_field(&mut pm, "time", t)?;
                Arc::new(Variable::Object(pm))
            }
            None => self.var_null(depth + 1)?,
        };
        self.insert_field(&mut map, "protocolTime", pt)?;
        let rt = self.var_opt_datetime(depth + 1, sample.received_time)?;
        self.insert_field(&mut map, "receivedTime", rt)?;
        let sc = self.var_datetime(depth + 1, sample.state_changed_at)?;
        self.insert_field(&mut map, "stateChangedAt", sc)?;
        let dt = match sample.data_time() {
            Some(data_time) => self.build_data_timestamp(depth + 1, data_time)?,
            None => self.var_null(depth + 1)?,
        };
        self.insert_field(&mut map, "dataTime", dt)?;
        let origin = self.build_origin(depth + 1, &sample.origin)?;
        self.insert_field(&mut map, "origin", origin)?;
        let uk = self.var_str(depth + 1, update_kind_wire_name(sample.update_kind))?;
        self.insert_field(&mut map, "updateKind", uk)?;
        Ok(Arc::new(Variable::Object(map)))
    }

    fn build_sample_value(
        &mut self,
        depth: usize,
        value: Option<BorrowedValue<'_>>,
    ) -> Result<Rcvar, MappingError> {
        let Some(value) = value else {
            return self.var_null(depth);
        };
        match value {
            BorrowedValue::Boolean(v) => self.var_bool(depth, v),
            BorrowedValue::Int8(v) => self.var_i64_num(depth, i64::from(v)),
            BorrowedValue::UInt8(v) => self.var_u64_num(depth, u64::from(v)),
            BorrowedValue::Int16(v) => self.var_i64_num(depth, i64::from(v)),
            BorrowedValue::UInt16(v) => self.var_u64_num(depth, u64::from(v)),
            BorrowedValue::Int32(v) => self.var_i64_num(depth, i64::from(v)),
            BorrowedValue::UInt32(v) => self.var_u64_num(depth, u64::from(v)),
            // Canonical exact decimal string encoding for 64/128-bit integers & timestamps!
            BorrowedValue::Int64(v) => self.var_owned_str(depth, v.to_string()),
            BorrowedValue::UInt64(v) => self.var_owned_str(depth, v.to_string()),
            BorrowedValue::Int128(v) => self.var_owned_str(depth, v.to_string()),
            BorrowedValue::Timestamp(v) => self.var_owned_str(depth, v.to_string()),
            BorrowedValue::Float32(v) => {
                if v.is_finite() {
                    self.var_f64_num(depth, f64::from(v))
                } else {
                    self.check_node(depth, 0)?;
                    let mut obj = BTreeMap::new();
                    let bits = self.var_owned_str(depth + 1, format!("{:08x}", v.to_bits()))?;
                    self.insert_field(&mut obj, "ieee754Bits", bits)?;
                    Ok(Arc::new(Variable::Object(obj)))
                }
            }
            BorrowedValue::Float64(v) => {
                if v.is_finite() {
                    self.var_f64_num(depth, v)
                } else {
                    self.check_node(depth, 0)?;
                    let mut obj = BTreeMap::new();
                    let bits = self.var_owned_str(depth + 1, format!("{:016x}", v.to_bits()))?;
                    self.insert_field(&mut obj, "ieee754Bits", bits)?;
                    Ok(Arc::new(Variable::Object(obj)))
                }
            }
            BorrowedValue::String(s) => self.var_str(depth, s),
            BorrowedValue::Binary(bytes) => {
                let hex_len = bytes
                    .len()
                    .checked_mul(2)
                    .filter(|n| *n <= self.limits.max_value_bytes)
                    .ok_or_else(|| MappingError::Resource("mapping binary hex bytes".into()))?;
                let mut hex = String::new();
                hex.try_reserve_exact(hex_len)
                    .map_err(|_| MappingError::Allocation)?;
                for byte in bytes {
                    let _ = write!(hex, "{byte:02x}");
                }
                self.var_owned_str(depth, hex)
            }
        }
    }

    fn build_raw_quality(
        &mut self,
        depth: usize,
        raw: &BorrowedRawQuality<'_>,
    ) -> Result<Rcvar, MappingError> {
        self.check_node(depth, 0)?;
        let mut map = BTreeMap::new();
        let proto = self.var_str(depth + 1, raw.protocol)?;
        self.insert_field(&mut map, "protocol", proto)?;
        self.check_node(depth + 1, 0)?;
        let mut arr = Vec::new();
        arr.try_reserve_exact(raw.bytes.len())
            .map_err(|_| MappingError::Allocation)?;
        for &b in raw.bytes {
            arr.push(self.var_u64_num(depth + 2, u64::from(b))?);
        }
        self.insert_field(&mut map, "bytes", Arc::new(Variable::Array(arr)))?;
        let bl = self.var_u64_num(depth + 1, u64::from(raw.bit_len))?;
        self.insert_field(&mut map, "bitLen", bl)?;
        Ok(Arc::new(Variable::Object(map)))
    }

    fn build_source_quality(
        &mut self,
        depth: usize,
        sq: &BorrowedSourceQuality<'_>,
    ) -> Result<Rcvar, MappingError> {
        self.check_node(depth, 0)?;
        let mut map = BTreeMap::new();
        let v = self.var_str(depth + 1, validity_wire_name(sq.validity))?;
        self.insert_field(&mut map, "validity", v)?;
        let raw = match &sq.raw {
            Some(r) => self.build_raw_quality(depth + 1, r)?,
            None => self.var_null(depth + 1)?,
        };
        self.insert_field(&mut map, "raw", raw)?;
        let test = self.var_opt_bool(depth + 1, sq.test)?;
        self.insert_field(&mut map, "test", test)?;
        Ok(Arc::new(Variable::Object(map)))
    }

    fn build_time_quality(
        &mut self,
        depth: usize,
        tq: &BorrowedTimeQuality<'_>,
    ) -> Result<Rcvar, MappingError> {
        self.check_node(depth, 0)?;
        let mut map = BTreeMap::new();
        let v = self.var_str(depth + 1, validity_wire_name(tq.validity))?;
        self.insert_field(&mut map, "validity", v)?;
        let cf = self.var_opt_bool(depth + 1, tq.clock_failure)?;
        self.insert_field(&mut map, "clockFailure", cf)?;
        let cns = self.var_opt_bool(depth + 1, tq.clock_not_synchronized)?;
        self.insert_field(&mut map, "clockNotSynchronized", cns)?;
        let lsk = self.var_opt_bool(depth + 1, tq.leap_seconds_known)?;
        self.insert_field(&mut map, "leapSecondsKnown", lsk)?;
        let st = self.var_opt_bool(depth + 1, tq.summer_time)?;
        self.insert_field(&mut map, "summerTime", st)?;
        let sub = self.var_opt_bool(depth + 1, tq.substituted)?;
        self.insert_field(&mut map, "substituted", sub)?;
        let acc = match tq.accuracy {
            Some(a) => self.var_u64_num(depth + 1, u64::from(a))?,
            None => self.var_null(depth + 1)?,
        };
        self.insert_field(&mut map, "accuracy", acc)?;
        let raw = match &tq.raw {
            Some(r) => self.build_raw_quality(depth + 1, r)?,
            None => self.var_null(depth + 1)?,
        };
        self.insert_field(&mut map, "raw", raw)?;
        Ok(Arc::new(Variable::Object(map)))
    }

    fn build_data_timestamp(
        &mut self,
        depth: usize,
        dt: DataTimestamp,
    ) -> Result<Rcvar, MappingError> {
        self.check_node(depth, 0)?;
        let mut map = BTreeMap::new();
        let time = self.var_datetime(depth + 1, dt.time)?;
        self.insert_field(&mut map, "time", time)?;
        let origin = self.var_str(
            depth + 1,
            match dt.origin {
                DataTimeOrigin::Source => "source",
                DataTimeOrigin::GatewayReceived => "gatewayReceived",
                DataTimeOrigin::GatewayStateChanged => "gatewayStateChanged",
            },
        )?;
        self.insert_field(&mut map, "origin", origin)?;
        let fb = match dt.fallback {
            None => self.var_null(depth + 1)?,
            Some(fallback) => {
                self.check_node(depth + 1, 0)?;
                let mut fbm = BTreeMap::new();
                match fallback {
                    DataTimeFallback::Unavailable { status } => {
                        let k = self.var_str(depth + 2, "unavailable")?;
                        self.insert_field(&mut fbm, "kind", k)?;
                        let st = self.var_str(depth + 2, source_time_status_wire_name(status))?;
                        self.insert_field(&mut fbm, "status", st)?;
                    }
                    DataTimeFallback::Invalid => {
                        let k = self.var_str(depth + 2, "invalid")?;
                        self.insert_field(&mut fbm, "kind", k)?;
                    }
                    DataTimeFallback::ClockFailure => {
                        let k = self.var_str(depth + 2, "clockFailure")?;
                        self.insert_field(&mut fbm, "kind", k)?;
                    }
                    DataTimeFallback::Unsynchronized => {
                        let k = self.var_str(depth + 2, "unsynchronized")?;
                        self.insert_field(&mut fbm, "kind", k)?;
                    }
                }
                Arc::new(Variable::Object(fbm))
            }
        };
        self.insert_field(&mut map, "fallback", fb)?;
        Ok(Arc::new(Variable::Object(map)))
    }

    fn build_origin(
        &mut self,
        depth: usize,
        origin: &BorrowedSampleOrigin<'_>,
    ) -> Result<Rcvar, MappingError> {
        self.check_node(depth, 0)?;
        let mut map = BTreeMap::new();
        let sid = match origin.source_id {
            Some(s) => self.var_str(depth + 1, s)?,
            None => self.var_null(depth + 1)?,
        };
        self.insert_field(&mut map, "sourceId", sid)?;
        let ce = match origin.config_epoch {
            Some(v) => self.var_owned_str(depth + 1, v.to_string())?,
            None => self.var_null(depth + 1)?,
        };
        self.insert_field(&mut map, "configEpoch", ce)?;
        let se = match origin.session_epoch {
            Some(v) => self.var_owned_str(depth + 1, v.to_string())?,
            None => self.var_null(depth + 1)?,
        };
        self.insert_field(&mut map, "sessionEpoch", se)?;
        let src = match origin.source_epoch {
            Some(v) => self.var_owned_str(depth + 1, v.to_string())?,
            None => self.var_null(depth + 1)?,
        };
        self.insert_field(&mut map, "sourceEpoch", src)?;
        Ok(Arc::new(Variable::Object(map)))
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

fn data_type_wire_name(dt: DataType) -> &'static str {
    match dt {
        DataType::Boolean => "Boolean",
        DataType::Int8 => "Int8",
        DataType::UInt8 => "UInt8",
        DataType::Int16 => "Int16",
        DataType::UInt16 => "UInt16",
        DataType::Int32 => "Int32",
        DataType::UInt32 => "UInt32",
        DataType::Int64 => "Int64",
        DataType::UInt64 => "UInt64",
        DataType::Float32 => "Float32",
        DataType::Float64 => "Float64",
        DataType::String => "String",
        DataType::Binary => "Binary",
        DataType::Timestamp => "Timestamp",
        DataType::Int128 => "Int128",
    }
}

fn validity_wire_name(v: QualityValidity) -> &'static str {
    match v {
        QualityValidity::Unknown => "unknown",
        QualityValidity::Good => "good",
        QualityValidity::Questionable => "questionable",
        QualityValidity::Invalid => "invalid",
    }
}

fn freshness_wire_name(f: Freshness) -> &'static str {
    match f {
        Freshness::Unknown => "unknown",
        Freshness::Current => "current",
        Freshness::Recovering => "recovering",
        Freshness::Stale => "stale",
    }
}

fn source_time_status_wire_name(s: SourceTimeStatus) -> &'static str {
    match s {
        SourceTimeStatus::NotObserved => "notObserved",
        SourceTimeStatus::NotProvided => "notProvided",
        SourceTimeStatus::NotBound => "notBound",
        SourceTimeStatus::Partial => "partial",
        SourceTimeStatus::Uninterpreted => "uninterpreted",
        SourceTimeStatus::Invalid => "invalid",
        SourceTimeStatus::Provided => "provided",
    }
}

fn protocol_time_kind_wire_name(k: ProtocolTimeKind) -> &'static str {
    match k {
        ProtocolTimeKind::UpstreamServer => "upstreamServer",
        ProtocolTimeKind::ReportCreated => "reportCreated",
        ProtocolTimeKind::DatasetStateChanged => "datasetStateChanged",
    }
}

fn update_kind_wire_name(k: SampleUpdateKind) -> &'static str {
    match k {
        SampleUpdateKind::Observation => "observation",
        SampleUpdateKind::Freshness => "freshness",
    }
}
