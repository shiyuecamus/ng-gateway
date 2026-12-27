//! Compile complete declaration intent into boot point/report payloads without driver IO.

use crate::engineering::value_type;
use ng_gateway_domain::{
    domain::engineering::{
        FieldTarget, MappedDevice, MappedPoint, MappedReport, MappingPreview, MappingPurpose,
        MappingRequest, ReportPointMapping, ReportReservation,
    },
    enums::common::AccessMode,
    error::engineering::EngineeringError,
    json_bound::owned_value_bound,
};
use ng_gateway_models::value::data_type::DataType;
use ng_gateway_sdk::engineering::AssetDigest;
use ng_proto_iec61850::{
    engineering::{
        selection::{
            parameter_component, Error as SelectionError, FieldPath, ReadBinding, ResolvedField,
            Step,
        },
        BasicType, DataNode, FunctionalConstraint, Model, NodeKind, PathComponent, Server,
        ValueType,
    },
    mms::report::rcb::Kind,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    mem,
};

/// The owning worker admits this entire request before any mapped payload is returned.
pub(super) struct Mapper<'a> {
    model: &'a Model,
    maximum_points: usize,
    maximum_bytes: usize,
}

/// Encoded and descriptor charges are conservative; every owned result is charged first.
struct Budget {
    maximum: usize,
    used: usize,
}
impl Budget {
    fn charge(&mut self, bytes: usize) -> Result<(), EngineeringError> {
        let requested = self.used.saturating_add(bytes);
        if requested > self.maximum {
            return Err(EngineeringError::Limit {
                resource: "mapping_result_bytes",
                requested,
                maximum: self.maximum,
            });
        }
        self.used = requested;
        Ok(())
    }

    fn array<T>(&mut self, count: usize) -> Result<(), EngineeringError> {
        self.charge(
            count
                .checked_mul(mem::size_of::<T>())
                .ok_or(EngineeringError::Capacity("mapping array layout"))?,
        )
    }

    fn json(&mut self, value: &Value) -> Result<(), EngineeringError> {
        let (bytes, _) = owned_value_bound(value, self.maximum)
            .map_err(|_| EngineeringError::Capacity("mapping JSON layout"))?;
        self.charge(bytes)
    }

    /// Measure real allocation capacities independently of the logical projection.
    /// These are two checks on the same objects, not two grants from the pool.
    fn verify_backing(
        &self,
        output: &MappingPreview,
        path_peak: usize,
    ) -> Result<(), EngineeringError> {
        let mut actual = Self {
            maximum: self.maximum,
            used: 0,
        };
        actual.charge(mem::size_of::<MappingPreview>())?;
        actual.charge(path_peak)?;
        actual.charge(output.access_point.as_ref().map_or(0, String::capacity))?;
        actual.array::<MappedDevice>(output.devices.capacity())?;
        for device in &output.devices {
            actual.charge(device.domain.capacity())?;
            actual.charge(
                device
                    .declared_instance
                    .as_ref()
                    .map_or(0, String::capacity),
            )?;
        }
        actual.array::<MappedPoint>(output.points.capacity())?;
        for point in &output.points {
            actual.charge(point.name.capacity())?;
            actual.charge(point.key.capacity())?;
            actual.charge(point.unit.as_ref().map_or(0, String::capacity))?;
            actual.json(&point.driver_config)?;
        }
        actual.array::<MappedReport>(output.reports.capacity())?;
        for report in &output.reports {
            actual.charge(report.report_id.capacity())?;
            actual.charge(report.kind.capacity())?;
            actual.json(&report.rcb)?;
            actual.json(&report.data_set)?;
            actual.array::<Value>(report.members.capacity())?;
            actual.array::<ReportPointMapping>(report.points.capacity())?;
            for member in &report.members {
                actual.json(member)?;
            }
        }
        Ok(())
    }
    fn text(&mut self, text: &str) -> Result<String, EngineeringError> {
        self.charge(
            text.len()
                .checked_mul(6)
                .and_then(|size| size.checked_add(32))
                .ok_or(EngineeringError::Capacity("mapping result bytes"))?,
        )?;
        Ok(text.into())
    }
    fn steps<'a>(
        &mut self,
        steps: impl Iterator<Item = Step<'a>>,
    ) -> Result<Vec<Value>, EngineeringError> {
        let mut result = Vec::new();
        for step in steps {
            self.charge(128)?;
            result.push(match step {
                Step::Component(name) => Value::String(self.text(name)?),
                Step::Index(index) => json!(index),
            });
        }
        Ok(result)
    }
}

impl<'a> Mapper<'a> {
    /// Bind native graph and complete output admission policy.
    pub fn new(model: &'a Model, maximum_points: usize, maximum_bytes: usize) -> Self {
        Self {
            model,
            maximum_points,
            maximum_bytes,
        }
    }

    /// Reject excessive input before model loading and bound concurrent selector
    /// backing. Each point may hold value, quality, time and writer paths together.
    /// Report validation resolves one field of one such point at a time.
    pub fn validate(
        request: &MappingRequest,
        maximum_points: usize,
    ) -> Result<usize, EngineeringError> {
        if request.points.is_empty()
            || request.points.len() > maximum_points
            || request.reports.len() > maximum_points
        {
            return Err(invalid("mapping request exceeds point/report count policy"));
        }
        if let Some(access_point) = &request.access_point {
            identifier(access_point)?;
        }
        let mut path_peak = 0usize;
        for point in &request.points {
            if point.name.is_empty()
                || point.name.len() > 256
                || point.name.chars().any(char::is_control)
                || point.key.is_empty()
                || point.key.len() > 128
                || point.key.chars().any(char::is_control)
                || point
                    .unit
                    .as_ref()
                    .is_some_and(|unit| unit.len() > 128 || unit.chars().any(char::is_control))
            {
                return Err(invalid(
                    "mapping point name/key must be nonempty and bounded",
                ));
            }
            let mut simultaneous = 0usize;
            let mut include = |field: &FieldTarget| -> Result<(), EngineeringError> {
                simultaneous = simultaneous
                    .checked_add(validate_target(field)?)
                    .ok_or(EngineeringError::Capacity("mapping selector layout"))?;
                Ok(())
            };
            match &point.purpose {
                MappingPurpose::Read {
                    value,
                    quality,
                    source_time,
                }
                | MappingPurpose::ReadWrite {
                    value,
                    quality,
                    source_time,
                    ..
                } => {
                    if let MappingPurpose::ReadWrite { write, .. } = &point.purpose {
                        include(write)?;
                        if write.domain != value.domain {
                            return Err(invalid(
                                "read and parameter write belong to different logical devices",
                            ));
                        }
                    }
                    include(value)?;
                    for field in [quality, source_time].into_iter().flatten() {
                        include(field)?;
                    }
                }
                MappingPurpose::ParameterWrite { target }
                | MappingPurpose::Control { target, .. } => include(target)?,
            }
            path_peak = path_peak.max(simultaneous);
        }
        let mut bindings = 0usize;
        for report in &request.reports {
            bindings = bindings
                .checked_add(report.points.len())
                .filter(|count| *count <= maximum_points)
                .ok_or_else(|| invalid("report binding aggregate exceeds point policy"))?;
            identifier(&report.domain)?;
            identifier(&report.logical_node)?;
            identifier(&report.report_name)?;
            if report.report_id.is_empty()
                || report.report_id.len() > 1024
                || !report
                    .report_id
                    .bytes()
                    .all(|byte| (0x20..=0x7e).contains(&byte))
                || report.points.is_empty()
                || report.points.len() > maximum_points
            {
                return Err(invalid(
                    "report mapping identity or point list violates its policy",
                ));
            }
        }
        Ok(path_peak)
    }

    /// All scalar purpose and report relationships succeed before returning one complete proposal.
    pub fn compile(
        &self,
        digest: AssetDigest,
        request: &MappingRequest,
    ) -> Result<MappingPreview, EngineeringError> {
        let path_peak = Self::validate(request, self.maximum_points)?;
        let server = self
            .model
            .servers()
            .get(request.server)
            .ok_or_else(|| invalid("mapping server is absent"))?;
        match request.access_point.as_deref() {
            Some(access_point)
                if !server
                    .access_points
                    .iter()
                    .any(|point| point.name.as_ref() == access_point) =>
            {
                return Err(invalid("mapping AP is not owned by this server"))
            }
            None if !server.access_points.is_empty() || server.ied_name.is_some() => {
                return Err(invalid(
                    "a declared source requires its explicit AccessPoint",
                ))
            }
            _ => {}
        }
        let mut budget = Budget {
            maximum: self.maximum_bytes,
            used: 0,
        };
        budget.charge(path_peak)?;
        budget.charge(1024)?;
        let mut devices = Vec::new();
        let mut device_indices = BTreeMap::<String, usize>::new();
        let mut keys = BTreeSet::new();
        let mut points = Vec::new();
        budget.charge(
            request
                .points
                .len()
                .checked_mul(mem::size_of::<MappedPoint>() + 1024)
                .ok_or(EngineeringError::Capacity("mapped point descriptors"))?,
        )?;
        points
            .try_reserve_exact(request.points.len())
            .map_err(|_| EngineeringError::Capacity("mapped point allocation"))?;
        for point in &request.points {
            let (target, data_type, access_mode, driver_config) = match &point.purpose {
                MappingPurpose::Read {
                    value,
                    quality,
                    source_time,
                }
                | MappingPurpose::ReadWrite {
                    value,
                    quality,
                    source_time,
                    ..
                } => {
                    let value_path = native_path(value)?;
                    let quality_path = quality.as_ref().map(native_path).transpose()?;
                    let time_path = source_time.as_ref().map(native_path).transpose()?;
                    let binding = ReadBinding::new(
                        server,
                        field_path(value, &value_path)?,
                        quality
                            .as_ref()
                            .zip(quality_path.as_ref())
                            .map(|(target, path)| field_path(target, path))
                            .transpose()?,
                        source_time
                            .as_ref()
                            .zip(time_path.as_ref())
                            .map(|(target, path)| field_path(target, path))
                            .transpose()?,
                    )
                    .map_err(selection_error)?;
                    let read = json!({
                        "objectReference":reference(&binding.value,&mut budget)?,"functionalConstraint":binding.value.value_constraint().map_err(selection_error)?.to_string(),
                        "valuePath":budget.steps(binding.value.steps())?,"qualityPath":binding.quality.as_ref().map(|field|budget.steps(field.steps())).transpose()?,"timePath":binding.source_time.as_ref().map(|field|budget.steps(field.steps())).transpose()?
                    });
                    let data_type = DataType::try_from(NativeScalar(binding.value.node))?;
                    if let MappingPurpose::ReadWrite { write, .. } = &point.purpose {
                        let (wire_type, write) = parameter(server, write, &mut budget)?;
                        if wire_type != data_type {
                            return Err(invalid(
                                "the confirmed parameter wire type differs from the read type",
                            ));
                        }
                        (
                            value,
                            data_type,
                            AccessMode::ReadWrite,
                            json!({"kind":"readWrite","configuration":{"read":read,"write":write}}),
                        )
                    } else {
                        (
                            value,
                            data_type,
                            AccessMode::Read,
                            json!({"kind":"read","configuration":read}),
                        )
                    }
                }
                MappingPurpose::ParameterWrite { target } => {
                    let (kind, config) = parameter(server, target, &mut budget)?;
                    (
                        target,
                        kind,
                        AccessMode::Write,
                        json!({"kind":"parameterWrite","configuration":config}),
                    )
                }
                MappingPurpose::Control { target, policy } => {
                    let path = native_path(target)?;
                    let field = server
                        .resolve(field_path(target, &path)?)
                        .map_err(selection_error)?;
                    if !matches!(field.node.kind, NodeKind::DataObject { .. })
                        || !field.node.array_dimensions.is_empty()
                        || path.iter().any(|part| !part.indices.is_empty())
                    {
                        return Err(invalid(
                            "control mapping requires an exact supported data object",
                        ));
                    }
                    let model = policy.expected_control_model;
                    if !(1..=4).contains(&model)
                        || policy.origin_category > 8
                        || policy.origin_identifier_hex.is_empty()
                        || policy.origin_identifier_hex.len() > 128
                        || !policy.origin_identifier_hex.len().is_multiple_of(2)
                        || !policy
                            .origin_identifier_hex
                            .bytes()
                            .all(|byte| byte.is_ascii_hexdigit())
                    {
                        return Err(invalid(
                            "control mapping origin or ctlModel policy is invalid",
                        ));
                    }
                    let selected = matches!(model, 2 | 4);
                    let enhanced = matches!(model, 3 | 4);
                    if selected != policy.sbo_class.is_some()
                        || selected != policy.selection_timeout_ms.is_some()
                        || enhanced != policy.termination_timeout_ms.is_some()
                        || [policy.selection_timeout_ms, policy.termination_timeout_ms]
                            .into_iter()
                            .flatten()
                            .any(|value| !(1..=300_000).contains(&value))
                    {
                        return Err(invalid(
                            "control mapping deadlines differ from its explicit ctlModel",
                        ));
                    }
                    let ctl_model = field
                        .node
                        .child("ctlModel")
                        .ok_or_else(|| invalid("control object has no declared ctlModel"))?;
                    if ctl_model.functional_constraint != Some(FunctionalConstraint::Cf)
                        || !ctl_model.array_dimensions.is_empty()
                    {
                        return Err(invalid("control object ctlModel is not a CF declaration"));
                    }
                    let operate = field
                        .node
                        .child("Oper")
                        .filter(|node| node.functional_constraint == Some(FunctionalConstraint::Co))
                        .ok_or_else(|| invalid("control object has no declared Oper service"))?;
                    if !operate.array_dimensions.is_empty() {
                        return Err(invalid(
                            "control service arrays require unsupported element addressing",
                        ));
                    }
                    let value = operate
                        .child("ctlVal")
                        .ok_or_else(|| invalid("control Oper service has no declared ctlVal"))?;
                    if !value.array_dimensions.is_empty() {
                        return Err(invalid(
                            "control ctlVal arrays are not supported primitive values",
                        ));
                    }
                    let mut config = serde_json::to_value(policy)
                        .map_err(|error| EngineeringError::InvalidInput(error.to_string()))?;
                    let object = full_reference(&field, &mut budget)?;
                    config
                        .as_object_mut()
                        .ok_or_else(|| invalid("control policy is not an object"))?
                        .insert("objectReference".into(), Value::String(object));
                    (
                        target,
                        DataType::try_from(NativeScalar(value))?,
                        AccessMode::Write,
                        json!({"kind":"control","configuration":config}),
                    )
                }
            };
            let device = server
                .device(&target.domain)
                .ok_or_else(|| invalid("mapped LD is absent"))?;
            let device_index = match device_indices.get(&target.domain) {
                Some(index) => *index,
                None => {
                    budget.charge(mem::size_of::<MappedDevice>() + 256)?;
                    let index = devices.len();
                    devices.push(MappedDevice {
                        declared_instance: device
                            .declared_instance
                            .as_deref()
                            .map(|instance| budget.text(instance))
                            .transpose()?,
                        domain: budget.text(&device.domain)?,
                    });
                    device_indices.insert(target.domain.clone(), index);
                    index
                }
            };
            if !keys.insert((device_index, point.key.as_str())) {
                return Err(invalid("mapped point key is repeated within a device"));
            }
            points.push(MappedPoint {
                device_index,
                name: budget.text(&point.name)?,
                key: budget.text(&point.key)?,
                r#type: point.r#type,
                unit: point
                    .unit
                    .as_ref()
                    .map(|unit| budget.text(unit))
                    .transpose()?,
                data_type,
                access_mode,
                driver_config,
            });
        }
        budget.array::<MappedReport>(request.reports.len())?;
        let mut reports = Vec::new();
        reports
            .try_reserve_exact(request.reports.len())
            .map_err(|_| EngineeringError::Capacity("mapped report allocation"))?;
        let mut mapped = BTreeSet::new();
        let mut instances = BTreeSet::new();
        for report in &request.reports {
            let device = server
                .device(&report.domain)
                .ok_or_else(|| invalid("report LD is absent"))?;
            let node = device
                .node(&report.logical_node)
                .ok_or_else(|| invalid("report LN is absent"))?;
            let declared = node
                .reports
                .iter()
                .find(|control| control.name.as_ref() == report.report_name)
                .ok_or_else(|| invalid("report instance is absent"))?;
            if !instances.insert((
                device.domain.as_ref(),
                node.name.as_ref(),
                declared.name.as_ref(),
            )) {
                return Err(invalid("one declared RCB instance is selected twice"));
            }
            if !matches!(
                (declared.kind, report.reservation),
                (Kind::Unbuffered, ReportReservation::UrUnreserved)
                    | (Kind::Buffered, ReportReservation::BrTimed { seconds: 1.. })
                    | (
                        Kind::Buffered,
                        ReportReservation::BrImplicitNoReservationField
                    )
            ) {
                return Err(invalid(
                    "report reservation differs from the declared RCB kind",
                ));
            }
            let set_owner = declared
                .data_set
                .as_ref()
                .ok_or_else(|| invalid("report has no source data set"))?;
            let set = server
                .device(&set_owner.domain)
                .and_then(|device| device.node(&set_owner.logical_node))
                .and_then(|node| node.data_sets.iter().find(|set| set.name == set_owner.name))
                .ok_or_else(|| {
                    invalid("report data-set owner or name is absent from its source graph")
                })?;
            budget.charge(
                set.members
                    .len()
                    .checked_mul(512)
                    .ok_or(EngineeringError::Capacity("mapped member descriptors"))?,
            )?;
            budget.array::<ReportPointMapping>(report.points.len())?;
            let mut members = Vec::new();
            members
                .try_reserve_exact(set.members.len())
                .map_err(|_| EngineeringError::Capacity("mapped member allocation"))?;
            for member in &set.members {
                let binding = member.binding().map_err(selection_error)?;
                members.push(json!({"variable":{"domain":budget.text(binding.domain)?,"item":budget.text(binding.item)?},"selection":budget.steps(binding.selection.into_iter())?}));
            }
            for binding in &report.points {
                if binding.point_index >= points.len() || !mapped.insert(binding.point_index) {
                    return Err(invalid(
                        "report mapping point index is absent or bound twice",
                    ));
                }
                let point = &request.points[binding.point_index];
                let (MappingPurpose::Read {
                    value,
                    quality,
                    source_time,
                }
                | MappingPurpose::ReadWrite {
                    value,
                    quality,
                    source_time,
                    ..
                }) = &point.purpose
                else {
                    return Err(invalid(
                        "CO and parameter-write points cannot be report values",
                    ));
                };
                for (field, index) in [
                    (Some(value), Some(binding.value_member)),
                    (quality.as_ref(), binding.quality_member),
                    (source_time.as_ref(), binding.time_member),
                ] {
                    match (field, index) {
                        (Some(field), Some(index)) => {
                            let member = set
                                .members
                                .get(index)
                                .ok_or_else(|| invalid("report member index is absent"))?;
                            let path = native_path(field)?;
                            let selected = server
                                .resolve(field_path(field, &path)?)
                                .map_err(selection_error)?;
                            if !member
                                .binding()
                                .map_err(selection_error)?
                                .contains(&selected)
                                .map_err(selection_error)?
                            {
                                return Err(invalid("report member is not a concrete ancestor of its selected field with the same owner and FC"));
                            }
                        }
                        (None, None) => {}
                        _ => {
                            return Err(invalid("report member and semantic field presence differ"))
                        }
                    }
                }
            }
            if !device_indices.contains_key(&report.domain) {
                let index = devices.len();
                devices.push(MappedDevice {
                    declared_instance: device
                        .declared_instance
                        .as_deref()
                        .map(|instance| budget.text(instance))
                        .transpose()?,
                    domain: budget.text(&device.domain)?,
                });
                device_indices.insert(report.domain.clone(), index);
            }
            reports.push(MappedReport {rcb:json!({"domain":budget.text(&device.domain)?,"item":format!("{}${}${}",node.name,if declared.kind==Kind::Buffered {"BR"}else{"RP"},declared.name)}),kind:if declared.kind==Kind::Buffered {"buffered".into()}else{"unbuffered".into()},report_id:budget.text(&report.report_id)?,data_set:json!({"domain":budget.text(&set_owner.domain)?,"item":format!("{}${}",set_owner.logical_node,set.name)}),conf_rev:declared.conf_rev,reservation:report.reservation,members,points:report.points.clone()});
        }
        if !reports.is_empty()
            && request.points.iter().enumerate().any(|(index, point)| {
                matches!(
                    point.purpose,
                    MappingPurpose::Read { .. } | MappingPurpose::ReadWrite { .. }
                ) && !mapped.contains(&index)
            })
        {
            return Err(invalid(
                "every read point in report mode requires one explicit RCB binding",
            ));
        }
        let output = MappingPreview {
            digest,
            server: request.server,
            access_point: request
                .access_point
                .as_deref()
                .map(|point| budget.text(point))
                .transpose()?,
            devices,
            points,
            reports,
        };
        budget.verify_backing(&output, path_peak)?;
        Ok(output)
    }
}

/// Resolve the writer independently, even for a combined point. A model is not an access grant.
fn parameter(
    server: &Server,
    target: &FieldTarget,
    budget: &mut Budget,
) -> Result<(DataType, Value), EngineeringError> {
    let path = native_path(target)?;
    let field = server
        .resolve(field_path(target, &path)?)
        .map_err(selection_error)?;
    let fc = field.value_constraint().map_err(selection_error)?;
    if !matches!(
        fc,
        FunctionalConstraint::Sp | FunctionalConstraint::Sv | FunctionalConstraint::Cf
    ) || path.len() < 2
        || path
            .iter()
            .any(|part| !part.indices.is_empty() || !parameter_component(&part.name))
    {
        return Err(invalid(
            "a parameter requires a non-control SP/SV/CF scalar without array addressing",
        ));
    }
    let object = full_reference(&field, budget)?;
    Ok((
        DataType::try_from(NativeScalar(field.node))?,
        json!({"objectReference":object,"functionalConstraint":fc.to_string()}),
    ))
}

fn field_path<'a>(
    target: &'a FieldTarget,
    path: &'a [PathComponent],
) -> Result<FieldPath<'a>, EngineeringError> {
    Ok(FieldPath {
        domain: &target.domain,
        logical_node: &target.logical_node,
        functional_constraint: target
            .functional_constraint
            .as_deref()
            .map(str::parse)
            .transpose()
            .map_err(|_| invalid("unknown mapping Functional Constraint"))?,
        path,
    })
}
/// Use only validated targets from the currently admitted proposal.
fn native_path(target: &FieldTarget) -> Result<Vec<PathComponent>, EngineeringError> {
    let mut output = Vec::new();
    output
        .try_reserve_exact(target.path.len())
        .map_err(|_| EngineeringError::Capacity("mapping input descriptors"))?;
    output.extend(target.path.iter().map(|part| PathComponent {
        name: part.name.as_str().into(),
        indices: part.indices.clone(),
    }));
    Ok(output)
}

fn validate_target(target: &FieldTarget) -> Result<usize, EngineeringError> {
    if let Some(fc) = &target.functional_constraint {
        fc.parse::<FunctionalConstraint>()
            .map_err(|_| invalid("unknown mapping Functional Constraint"))?;
    }
    identifier(&target.domain)?;
    identifier(&target.logical_node)?;
    if target.path.is_empty()
        || target
            .path
            .iter()
            .try_fold(0usize, |size, part| {
                size.checked_add(1 + part.indices.len())
            })
            .is_none_or(|size| size > 64)
    {
        return Err(invalid("mapping path is empty or too deep"));
    }
    // The independent path cap (64 component/index positions) precedes
    // allocation. Keep the same conservative descriptor and expansion bounds.
    let mut bytes = 0usize;
    for part in &target.path {
        identifier(&part.name)?;
        bytes = bytes
            .checked_add(128)
            .and_then(|n| n.checked_add(part.name.len().checked_mul(6)?))
            .and_then(|n| n.checked_add(part.indices.len().checked_mul(16)?))
            .ok_or(EngineeringError::Capacity("mapping input path bytes"))?;
    }
    Ok(bytes)
}
fn identifier(name: &str) -> Result<(), EngineeringError> {
    if name.is_empty()
        || name.len() > 255
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(invalid("mapping identifier is not a bounded native name"));
    }
    Ok(())
}
/// The adapter owns the representation conversion; selection legality belongs to the native binding.
struct NativeScalar<'a>(&'a DataNode);
impl TryFrom<NativeScalar<'_>> for DataType {
    type Error = EngineeringError;
    fn try_from(NativeScalar(node): NativeScalar<'_>) -> Result<Self, Self::Error> {
        Ok(match node.kind {
            NodeKind::Enumeration { .. } => DataType::Int32,
            NodeKind::Value(ValueType::Declared(kind)) => match kind {
                BasicType::Boolean => DataType::Boolean,
                BasicType::Signed(1..=8) => DataType::Int8,
                BasicType::Signed(9..=16) => DataType::Int16,
                BasicType::Signed(17..=32) => DataType::Int32,
                BasicType::Signed(33..=64) => DataType::Int64,
                BasicType::Signed(65..=128) => DataType::Int128,
                BasicType::Unsigned(1..=8) => DataType::UInt8,
                BasicType::Unsigned(9..=16) => DataType::UInt16,
                BasicType::Unsigned(17..=32) => DataType::UInt32,
                BasicType::Unsigned(33..=64) => DataType::UInt64,
                BasicType::Float(32) => DataType::Float32,
                BasicType::Float(64) => DataType::Float64,
                BasicType::VisibleString(_)
                | BasicType::UnicodeString(_)
                | BasicType::ObjectReference => DataType::String,
                BasicType::Timestamp => DataType::Timestamp,
                BasicType::DoublePosition
                | BasicType::TapCommand
                | BasicType::Quality
                | BasicType::Check
                | BasicType::TriggerOptions
                | BasicType::ReportOptions
                | BasicType::SampledValueOptions
                | BasicType::LogOptions
                | BasicType::EntryTime
                | BasicType::Octets(_)
                | BasicType::EntryId => DataType::Binary,
                _ => {
                    return Err(invalid(
                        "native declared value is not a supported gateway scalar",
                    ))
                }
            },
            NodeKind::Value(ValueType::Observed(kind)) => {
                DataType::try_from(value_type::ObservedScalar(kind))?
            }
            _ => {
                return Err(invalid(
                    "container/whole-array mapping requires explicit native scalar fields",
                ))
            }
        })
    }
}
fn reference(
    field: &ResolvedField<'_, '_>,
    budget: &mut Budget,
) -> Result<String, EngineeringError> {
    budget.text(&format!(
        "{}/{}.{}",
        field.device.domain, field.logical_node.name, field.root.name
    ))
}
fn full_reference(
    field: &ResolvedField<'_, '_>,
    budget: &mut Budget,
) -> Result<String, EngineeringError> {
    let mut result = format!("{}/{}", field.device.domain, field.logical_node.name);
    for part in field.path {
        result.push('.');
        result.push_str(&part.name);
    }
    budget.text(&result)
}
fn selection_error(error: SelectionError) -> EngineeringError {
    EngineeringError::InvalidInput(error.to_string())
}
fn invalid(reason: &str) -> EngineeringError {
    EngineeringError::InvalidInput(reason.into())
}
