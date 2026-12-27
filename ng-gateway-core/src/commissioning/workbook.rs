//! Offline engineering declarations never assert a live sample, user identity or execution grant.

use super::source::declaration;
use ng_gateway_domain::{
    domain::commissioning::{
        candidate::{validate_entry, Declaration},
        invalid, valid_text,
    },
    enums::common::AccessMode,
    error::{engineering::EngineeringError, NGResult},
    json_bound::value_bound_from_slice,
};
use ng_gateway_models::{
    commissioning::{Entry, EntryKind, Protocol},
    control::method::ActionTarget,
    value::data_type::DataType,
};
use ng_gateway_sdk::{
    southward::commissioning::opcua_method_identity, ui_schema::workbook::commissioning::Row,
};
use serde_json::{json, Value};

/// A worksheet has nine fixed scalar cells. Only the last cell may contain a structured value.
pub(super) fn cost(row: &Row) -> NGResult<usize> {
    let mut bytes = 2048 + size_of::<Entry>() + size_of::<Declaration>();
    for field in &row.fields {
        bytes = bytes.saturating_add(field.len().saturating_mul(3));
    }
    let settings = &row.fields[8];
    if settings.trim_start().starts_with('{') {
        let estimate = value_bound_from_slice(settings.as_bytes(), 0)
            .map_err(|_| invalid("invalid configuration JSON"))?;
        // The compact source, typed signature and wire projection can overlap.
        bytes = bytes.saturating_add(estimate.peak.saturating_mul(2));
    }
    if bytes > 8 * 1024 * 1024 {
        return Err(EngineeringError::Capacity("decoded workbook row").into());
    }
    Ok(bytes)
}

fn unsigned(text: &str, maximum: u32) -> NGResult<u32> {
    if text.len() > 1 && text.starts_with('0') || !text.bytes().all(|c| c.is_ascii_digit()) {
        return Err(invalid("expected a canonical unsigned integer"));
    }
    text.parse()
        .ok()
        .filter(|v| *v <= maximum)
        .ok_or_else(|| invalid("invalid or missing unsigned integer"))
}

fn point_configuration(protocol: Protocol, address: &str, config: &str) -> NGResult<Value> {
    if address.is_empty() {
        return serde_json::from_str(config)
            .map_err(|_| invalid("supply an address or a complete driver configuration"));
    }
    match protocol {
        Protocol::Iec104 => {
            let ioa = unsigned(address, 0xff_ffff)?;
            let type_id = unsigned(config, 255)?;
            if type_id == 0 {
                return Err(invalid("TypeID must be positive"));
            }
            Ok(json!({"ioa":ioa,"typeId":type_id}))
        }
        Protocol::OpcUa if config.is_empty() => Ok(json!({"nodeId":address})),
        Protocol::OpcUa => Err(invalid(
            "use either the canonical NodeId or one complete driver configuration",
        )),
        Protocol::Iec61850 if valid_text(config, 8) && address.contains('/') => Ok(json!({
            "kind":"read","configuration":{"objectReference":address,"functionalConstraint":config,"valuePath":[]}
        })),
        Protocol::Iec61850 => Err(invalid(
            "a read requires the complete object reference and functional constraint",
        )),
    }
}

fn method(row: &Row) -> NGResult<Entry> {
    let [_, device, name, key, kind, unit, access, address, config] = &row.fields;
    if !kind.is_empty() || !unit.is_empty() || access != "1" || key == "ng.point.write" {
        return Err(invalid(
            "Methods require explicit write-only intent without a point type or unit",
        ));
    }
    let target = serde_json::from_str::<ActionTarget>(config)
        .map_err(|_| invalid("expected the exact Method target, signature and effect"))?;
    let ActionTarget::OpcuaMethod(binding) = &target else {
        return Err(invalid("expected an OPC UA Method"));
    };
    let signature = &binding.signature;
    if &signature.object_id != device
        || &signature.method_id != address
        || !valid_text(device, 4096)
        || !valid_text(address, 4096)
        || !valid_text(&signature.server_uri, 2048)
        || !valid_text(&signature.declaration, 4096)
        || signature.inputs.len() > 256
        || signature.outputs.len() > 256
        || !(64..=65536).contains(&binding.output_limit)
    {
        return Err(invalid(
            "Method signature does not match its owner, address or limits",
        ));
    }
    for raw in [device, address, &signature.declaration] {
        if raw.starts_with("ns=") && !raw.starts_with("ns=0;") {
            return Err(invalid("Method identifiers require namespace URIs"));
        }
    }
    let id = opcua_method_identity(&signature.server_uri, device, address);
    let entry = Entry {
        native_id: id,
        parent: device.clone(),
        label: name.clone(),
        key: Some(key.clone()),
        purpose: EntryKind::Action,
        data_type: None,
        unit: None,
        readable: false,
        writable: true,
        configuration: serde_json::to_value(target)?,
        sample: None,
        unavailable: None,
    };
    validate_entry(&entry)?;
    Ok(entry)
}

/// Convert the compact cells twice, once for all-or-nothing validation and once within a transfer page.
pub(super) fn candidate(protocol: Protocol, row: &Row) -> NGResult<Entry> {
    let [role, device, name, key, kind, unit, access, address, config] = &row.fields;
    match role.as_str() {
        "method" if protocol == Protocol::OpcUa => return method(row),
        "point" => {}
        _ => {
            return Err(invalid(
                "unsupported engineering row role for this protocol",
            ))
        }
    }
    if protocol == Protocol::Iec104 && !device.is_empty() && unsigned(device, 65534)? == 0 {
        return Err(invalid("invalid common address"));
    }
    let code = i16::try_from(unsigned(kind, 14)?)?;
    let mode = if access.is_empty() {
        AccessMode::Read
    } else {
        AccessMode::try_from(i16::try_from(unsigned(access, 2)?)?)?
    };
    let driver_config = point_configuration(protocol, address, config)?;
    declaration(
        protocol,
        Declaration {
            name: name.clone(),
            key: key.clone(),
            unit: (!unit.is_empty()).then(|| unit.clone()),
            device: (!device.is_empty()).then(|| device.clone()),
            driver_config,
            data_type: DataType::try_from(code).map_err(|_| invalid("unsupported data type"))?,
            access_mode: Some(mode),
        },
    )
}
