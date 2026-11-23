//! Complete immutable source/member projection into one reviewed GOOSE topology.

use super::{goose::Planner, value_type::ObservedScalar};
use ng_engineering_iec61850::{Applicability, ApplicabilityInput};
use ng_gateway_error::engineering::EngineeringError;
use ng_gateway_models::{
    domain::{
        engineering::{MappedDevice, MappedPoint},
        engineering_goose_publication::{
            CapturedSourceDeclarations, Field, MappedSource, Mapping, MappingRequest, Step, Tag,
        },
    },
    enums::common::{AccessMode, DataType},
    settings::EngineeringSettings,
};
use ng_gateway_sdk::engineering::{AssetDigest, DeclarationSource};
use ng_proto_iec61850::{
    engineering::{
        comparison::Status,
        subscription::{Limits, Plan, Selection},
        MmsScalar, Model,
    },
    mms::model::{Limits as TypeLimits, Shape, Step as ModelStep},
};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    mem::size_of,
};

/// All graphs and documentary values remain host-admitted throughout the joined compilation.
pub(super) struct SourceInput {
    /// Complete primary SCL and source-specific observed MMS graph owners are external to the borrow.
    pub observation: std::sync::Arc<ng_gateway_sdk::engineering::Compiled<Model>>,
    /// Exact historical declaration values retain their separate host reservation.
    pub declarations: DeclarationSource,
}

/// One cumulative source/member work and encoded result capacity.
struct Budget<'a> {
    bytes: usize,
    work: usize,
    checkpoint: &'a mut dyn FnMut() -> Result<(), EngineeringError>,
}
impl Budget<'_> {
    fn charge(&mut self, bytes: usize) -> Result<(), EngineeringError> {
        self.bytes = self
            .bytes
            .checked_sub(bytes)
            .ok_or(EngineeringError::Capacity("complete GOOSE mapping bytes"))?;
        Ok(())
    }
    fn spend(&mut self, work: usize) -> Result<(), EngineeringError> {
        self.work = self
            .work
            .checked_sub(work)
            .ok_or(EngineeringError::Capacity("complete GOOSE mapping work"))?;
        (self.checkpoint)()
    }
    fn text(&mut self, text: &str) -> Result<String, EngineeringError> {
        self.charge(
            text.len()
                .checked_mul(6)
                .and_then(|bytes| bytes.checked_add(32))
                .ok_or(EngineeringError::Capacity("GOOSE text capacity"))?,
        )?;
        Ok(text.into())
    }
}

/// Validate every intent before any original IO; no caller can omit a required source projection.
pub(super) fn validate(
    digest: AssetDigest,
    request: &MappingRequest,
    settings: &EngineeringSettings,
) -> Result<(), EngineeringError> {
    if request.sources.is_empty()
        || request.sources.len() > 1024
        || request.points.is_empty()
        || request.points.len() > settings.max_mapping_points
    {
        return Err(invalid(
            "GOOSE publication requires bounded complete source and point sets",
        ));
    }
    let mut ids = BTreeSet::new();
    let mut domains = BTreeSet::new();
    for source in &request.sources {
        domains.insert(source.selection.domain.as_str());
        Planner::validate(&source.selection)?;
        if source.selection.declaration.digest != digest
            || source.id.is_empty()
            || source.id.len() > 255
            || !source
                .id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
            || !ids.insert(source.id.as_str())
            || source.publisher == [0; 6]
            || source.publisher[0] & 1 != 0
            || !(2..=16).contains(&source.recovery_confirmations)
            || !(1..=16).contains(&source.tal_multiplier)
            || source.expiry_offset_ms > 60_000
            || !(1..=3_600_000).contains(&source.max_tal_ms)
            || matches!(source.tag,Tag::Tagged {identifier,priority} if identifier>4094 || priority>7)
        {
            return Err(invalid(
                "GOOSE source identity, primary declaration or subscriber policy is invalid",
            ));
        }
    }
    let mut bindings = BTreeSet::new();
    let mut names = BTreeSet::new();
    for device in &request.devices {
        if !domains.contains(device.domain.as_str())
            || !bindings.insert(device.domain.as_str())
            || !names.insert(device.name.as_str())
            || device.name.is_empty()
            || device.name.len() > 256
            || device.name.chars().any(char::is_control)
        {
            return Err(invalid(
                "GOOSE business-device names/domain bindings are missing, duplicate or invalid",
            ));
        }
    }
    if bindings != domains {
        return Err(invalid(
            "GOOSE publication must name every exact selected logical-device domain",
        ));
    }
    let mut covered = vec![false; request.sources.len()];
    for point in &request.points {
        let slot = covered
            .get_mut(point.source_index)
            .ok_or_else(|| invalid("GOOSE point selects an absent source"))?;
        *slot = true;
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
            return Err(invalid("GOOSE point display identity is invalid"));
        }
        for field in std::iter::once(&point.value)
            .chain(point.quality.as_ref())
            .chain(point.source_time.as_ref())
        {
            if field.member_index>=65_536 || field.path.len()>64 || field.path.iter().any(|step|
                matches!(step,Step::Component(name) if name.is_empty() || name.len()>255 || !name.bytes().all(|byte|(0x20..=0x7e).contains(&byte)))) {
                return Err(invalid("GOOSE field requires bounded exact member/path selection"));
            }
        }
    }
    if covered.iter().any(|covered| !*covered) {
        return Err(invalid(
            "every GOOSE source must have a complete enabled point projection",
        ));
    }
    Ok(())
}

/// Compile every complete actual member; protocol qualification remains the native preparation owner.
pub(super) fn compile(
    digest: AssetDigest,
    request: &MappingRequest,
    declaration: &Model,
    inputs: &[SourceInput],
    settings: &EngineeringSettings,
    checkpoint: &mut dyn FnMut() -> Result<(), EngineeringError>,
) -> Result<Mapping, EngineeringError> {
    validate(digest, request, settings)?;
    if inputs.len() != request.sources.len() {
        return Err(invalid("GOOSE mapping source inputs are incomplete"));
    }
    let mut budget = Budget {
        bytes: settings.max_mapping_bytes,
        work: settings.max_source_work,
        checkpoint,
    };
    budget.spend(1)?;
    budget.charge(
        size_of::<Mapping>()
            + request.sources.len() * (size_of::<MappedSource>() + 1024)
            + request.points.len() * (size_of::<MappedPoint>() + 1024),
    )?;
    let mut plans = Vec::new();
    plans
        .try_reserve_exact(inputs.len())
        .map_err(|_| EngineeringError::Capacity("GOOSE complete member plans"))?;
    let mut sources = Vec::new();
    sources
        .try_reserve_exact(inputs.len())
        .map_err(|_| EngineeringError::Capacity("GOOSE source output allocation"))?;
    for (source, input) in request.sources.iter().zip(inputs) {
        budget.spend(1)?;
        let selected = &source.selection;
        let declared = declaration
            .servers()
            .get(selected.declaration.server)
            .ok_or_else(|| invalid("GOOSE declaration server is absent"))?;
        let observed = input
            .observation
            .model()
            .servers()
            .get(selected.observation.server)
            .ok_or_else(|| invalid("GOOSE observation server is absent"))?;
        let mapping = match &input.declarations {
            DeclarationSource::Published { contract, .. } => {
                let mut interruption = None;
                let applicability = Applicability::try_from(ApplicabilityInput {
                    contract: contract.model(),
                    maximum_bytes: budget.bytes,
                    maximum_work: budget.work,
                    checkpoint: &mut || {
                        (budget.checkpoint)().map_err(|error| {
                            interruption = Some(error);
                            ng_gateway_sdk::error::DriverError::ServiceUnavailable
                        })
                    },
                })
                .map_err(|error| {
                    interruption.take().unwrap_or_else(|| {
                        match ng_gateway_sdk::error::DriverError::from(error) {
                            ng_gateway_sdk::error::DriverError::ResourceExhausted { .. } => {
                                EngineeringError::Capacity(
                                    "GOOSE mapping documentary applicability",
                                )
                            }
                            error => invalid(&error.to_string()),
                        }
                    })
                })?;
                budget.charge(applicability.reserved_bytes())?;
                budget.spend(applicability.work_used())?;
                applicability
                    .mapping(&selected.domain)
                    .map_err(|error| invalid(&error.to_string()))?
            }
            _ => None,
        };
        let mut type_charge = 0;
        let mut interruption = None;
        let plan = Plan::compile(
            declared,
            observed,
            Selection {
                domain: &selected.domain,
                control: &selected.control,
                access_point: &selected.access_point,
                subnetwork: &selected.subnetwork,
            },
            mapping,
            Limits {
                max_work: budget.work,
                types: TypeLimits {
                    max_depth: 64,
                    max_array_elements: 65_536,
                    max_bytes: budget.bytes,
                },
            },
            &mut type_charge,
            &mut || {
                (budget.checkpoint)().map_err(|cause| {
                    interruption = Some(cause);
                    ng_proto_iec61850::error::ProtocolError::Cancelled
                })
            },
        )
        .map_err(|cause| {
            interruption.unwrap_or_else(|| match cause {
                ng_proto_iec61850::error::ProtocolError::LimitExceeded { .. }
                | ng_proto_iec61850::error::ProtocolError::AllocationFailed => {
                    EngineeringError::Capacity("GOOSE complete source member construction")
                }
                cause => EngineeringError::InvalidInput(cause.to_string()),
            })
        })?;
        budget.charge(type_charge)?;
        budget.spend(plan.work_used)?;
        if plan
            .relationships
            .iter()
            .any(|fact| fact.unknown != 0 || fact.status != Status::Agreement)
        {
            return Err(invalid(
                "GOOSE publication requires every complete declared/observed member relationship",
            ));
        }
        let DeclarationSource::Published {
            snapshot_digest,
            contract,
        } = &input.declarations
        else {
            return Err(invalid(
                "GOOSE publication requires each exact captured documentary source",
            ));
        };
        let contract = contract.model();
        if !contract
            .domains
            .iter()
            .any(|domain| domain == &selected.domain)
        {
            return Err(invalid(
                "GOOSE source is outside its captured documentary domain",
            ));
        }
        let mut dependencies = BTreeSet::from([digest, selected.observation.digest]);
        dependencies.extend(selected.namespaces.data.iter().copied());
        for service in &selected.namespaces.services {
            dependencies.extend([service.service, service.applicability]);
        }
        dependencies.extend(contract.documents.iter().map(|document| document.digest));
        budget.charge(
            contract
                .retained_bytes()
                .map_err(|cause| invalid(&cause.to_string()))?
                + dependencies.len() * size_of::<AssetDigest>(),
        )?;
        // The reviewed policy is output data, never a caller-provided compiled model or activation grant.
        let mut source_bytes = size_of::<MappedSource>() + 2048;
        for name in [
            &source.id,
            &selected.domain,
            &selected.control,
            &selected.access_point,
            &selected.subnetwork,
        ] {
            source_bytes = source_bytes
                .checked_add(name.len() * 6 + 32)
                .ok_or(EngineeringError::Capacity("GOOSE source policy names"))?;
        }
        source_bytes = source_bytes
            .checked_add(selected.namespaces.data.len() * 256)
            .and_then(|bytes| bytes.checked_add(selected.namespaces.services.len() * 1024))
            .ok_or(EngineeringError::Capacity(
                "GOOSE source namespace serialization",
            ))?;
        budget.charge(source_bytes)?;
        sources.push(MappedSource {
            source: source.clone(),
            declarations: CapturedSourceDeclarations {
                snapshot_digest: *snapshot_digest,
                contract: contract.clone(),
            },
            dependencies: dependencies.into_iter().collect(),
        });
        plans.push(plan);
    }
    let mut devices = Vec::new();
    let mut device_names = Vec::new();
    let mut device_indices = BTreeMap::new();
    let mut points = Vec::new();
    let mut keys = BTreeSet::new();
    points
        .try_reserve_exact(request.points.len())
        .map_err(|_| EngineeringError::Capacity("GOOSE point output allocation"))?;
    for point in &request.points {
        budget.spend(1)?;
        let source = &request.sources[point.source_index];
        let plan = &plans[point.source_index];
        if !keys.insert((source.selection.domain.as_str(), point.key.as_str())) {
            return Err(invalid(
                "GOOSE point key is duplicated in its logical device",
            ));
        }
        let value = select(&point.value, &plan.members, &mut budget)?;
        let data_type = DataType::try_from(ObservedScalar(
            MmsScalar::try_from(value).map_err(|cause| invalid(&cause.to_string()))?,
        ))?;
        if let Some(field) = &point.quality {
            if !matches!(select(field, &plan.members, &mut budget)?, Shape::Bits(size) if matches!(size.unsigned_abs(),13|14))
            {
                return Err(invalid(
                    "GOOSE quality selection is not a supported actual quality bit-string",
                ));
            }
        }
        if let Some(field) = &point.source_time {
            if !matches!(select(field, &plan.members, &mut budget)?, Shape::Utc) {
                return Err(invalid("GOOSE source time selection is not actual UtcTime"));
            }
        }
        let device_index = match device_indices.get(source.selection.domain.as_str()) {
            Some(index) => *index,
            None => {
                let index = devices.len();
                budget.charge(size_of::<MappedDevice>() + 256)?;
                let server = declaration
                    .servers()
                    .get(source.selection.declaration.server)
                    .ok_or_else(|| invalid("GOOSE declaration server disappeared"))?;
                let device = server
                    .device(&source.selection.domain)
                    .ok_or_else(|| invalid("GOOSE declared logical device disappeared"))?;
                devices.push(MappedDevice {
                    domain: budget.text(&source.selection.domain)?,
                    declared_instance: device
                        .declared_instance
                        .as_deref()
                        .map(|name| budget.text(name))
                        .transpose()?,
                });
                let name = &request
                    .devices
                    .iter()
                    .find(|device| device.domain == source.selection.domain)
                    .ok_or_else(|| invalid("GOOSE reviewed device name disappeared"))?
                    .name;
                device_names.push(budget.text(name)?);
                device_indices.insert(source.selection.domain.as_str(), index);
                index
            }
        };
        // Exact selectors use the same native point wire form accepted by the GOOSE converter.
        let mut selector_bytes = 1024 + source.id.len() * 6;
        for field in std::iter::once(&point.value)
            .chain(point.quality.as_ref())
            .chain(point.source_time.as_ref())
        {
            selector_bytes = selector_bytes.checked_add(field.path.len() * 128).ok_or(
                EngineeringError::Capacity("GOOSE point selector descriptors"),
            )?;
            for step in &field.path {
                if let Step::Component(name) = step {
                    selector_bytes = selector_bytes
                        .checked_add(name.len() * 6)
                        .ok_or(EngineeringError::Capacity("GOOSE point selector names"))?;
                }
            }
        }
        budget.charge(selector_bytes)?;
        let driver_config = json!({"kind":"gooseRead","configuration":{"sourceId":source.id,"value":point.value,"quality":point.quality,"time":point.source_time}});
        points.push(MappedPoint {
            device_index,
            name: budget.text(&point.name)?,
            key: budget.text(&point.key)?,
            r#type: point.r#type,
            unit: point
                .unit
                .as_deref()
                .map(|unit| budget.text(unit))
                .transpose()?,
            data_type,
            access_mode: AccessMode::Read,
            driver_config,
        });
    }
    (budget.checkpoint)()?;
    Ok(Mapping {
        digest,
        devices,
        device_names,
        points,
        sources,
    })
}

fn select<'a>(
    field: &Field,
    members: &'a [Shape],
    budget: &mut Budget<'_>,
) -> Result<&'a Shape, EngineeringError> {
    budget.spend(1 + field.path.len())?;
    budget.charge(field.path.len() * size_of::<usize>())?;
    let member = members
        .get(field.member_index)
        .ok_or_else(|| invalid("GOOSE member index is outside the complete source"))?;
    let (_, selected) = member
        .path(field.path.iter().map(|step| match step {
            Step::Component(name) => ModelStep::Component(name),
            Step::Index(index) => ModelStep::Index(*index),
        }))
        .map_err(|cause| invalid(&cause.to_string()))?;
    Ok(selected)
}
fn invalid(reason: &str) -> EngineeringError {
    EngineeringError::InvalidInput(reason.into())
}
