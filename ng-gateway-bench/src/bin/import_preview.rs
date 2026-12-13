#![forbid(unsafe_code)]
use anyhow::Result as AnyhowResult;
use tracing::Level;
#[path = "support/template_metadata.rs"]
mod template_metadata;

use clap::Parser;
use ng_gateway_sdk::ui_schema::{
    workbook::TemplateReadLimits, FieldError, FlattenEntity, ParsedDriverTemplate, ValidatedRow,
    ValidationCode,
};
use serde_json::{Map, Value};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{Cursor, Read},
    time::Instant,
};

/// Benchmark tool for Excel import preview performance.
///
/// This binary is intended to reproduce and measure the CPU cost of:
/// - parsing an `.xlsx` file
/// - converting rows into JSON maps
/// - validating + normalizing rows using UI schema rules
/// - performing additional device-level consistency checks (DevicePoints)
///
/// The schema JSON comes from the linked southward driver’s compiled metadata.
#[derive(Debug, Parser)]
#[command(author, version, about)]
struct Cli {
    /// Path to the `.xlsx` file.
    #[arg(
        long,
        default_value = "generated/modbus-point-tables/modbus-device-points-scenario-3.xlsx"
    )]
    xlsx: String,
}

fn main() -> AnyhowResult<()> {
    tracing_subscriber::fmt().with_max_level(Level::INFO).init();

    let cli = Cli::parse();
    let xlsx_path = cli.xlsx;

    let t0 = Instant::now();
    let (driver_type, schemas) = template_metadata::driver_schemas()?;
    let t_schemas = t0.elapsed();

    let t1 = Instant::now();
    let limits = TemplateReadLimits::default();
    let mut file = File::open(&xlsx_path)?.take(limits.max_file_bytes as u64 + 1);
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() <= limits.max_file_bytes,
        "workbook file byte limit exceeded"
    );
    let t_read = t1.elapsed();

    let entity = FlattenEntity::DevicePoints;

    // Parse + validate meta + validate rows (this matches the web preview path).
    let t2 = Instant::now();
    let ParsedDriverTemplate {
        metadata,
        template,
        rows,
    } = schemas.parse_template(Cursor::new(bytes), driver_type, entity, &limits, || Ok(()))?;
    let t_parse = t2.elapsed();

    let t3 = Instant::now();
    let total = rows.len();
    let validation =
        template.validate_and_normalize_rows(rows, &metadata.locale, &limits, || Ok(()))?;
    let field_invalid = validation.summary.invalid;
    let field_errors = validation.error_count;
    let (valids, warn_count) = (validation.rows, validation.summary.warn);
    let group_errors = validate_device_group_consistency(&valids);
    let t_validate = t3.elapsed();
    let group_invalid = group_errors
        .iter()
        .map(|error| error.row)
        .collect::<HashSet<_>>()
        .len();

    tracing::info!(
        driver_type = driver_type,
        xlsx = xlsx_path,
        total_rows = total,
        valid = total.saturating_sub(field_invalid + group_invalid),
        invalid = field_invalid + group_invalid,
        warn = warn_count,
        field_errors = field_errors,
        schemas_ms = t_schemas.as_millis(),
        read_ms = t_read.as_millis(),
        parse_ms = t_parse.as_millis(),
        validate_ms = t_validate.as_millis(),
        "import preview benchmark done"
    );

    Ok(())
}

/// Validate device-level consistency constraints for `FlattenEntity::DevicePoints`.
///
/// This is identical in spirit to the web `preview` validation:
/// - `device_name` required
/// - per `device_name`, `device_type` must be consistent
/// - per `device_name`, `device_driver_config` must be consistent
fn validate_device_group_consistency(rows: &[ValidatedRow]) -> Vec<FieldError> {
    struct DeviceRef {
        device_type: Option<String>,
        device_driver_config: Value,
    }

    let mut refs: HashMap<String, DeviceRef> = HashMap::new();
    let mut errors: Vec<FieldError> = Vec::new();

    for row in rows {
        let device_name = row
            .values
            .get("device_name")
            .and_then(|v| v.as_str())
            .unwrap_or_default();

        if device_name.is_empty() {
            errors.push(FieldError {
                row: row.row_index,
                field: "device_name".to_string(),
                code: ValidationCode::Required,
                message: "device_name is required".to_string(),
            });
            continue;
        }

        let current_device_type = row.values.get("device_type").and_then(|v| v.as_str());
        let current_device_config = row.values.get("device_driver_config");

        if let Some(existing) = refs.get(device_name) {
            let ref_device_type = existing.device_type.as_deref();
            if current_device_type != ref_device_type {
                errors.push(FieldError {
                    row: row.row_index,
                    field: "device_type".to_string(),
                    code: ValidationCode::TypeMismatch,
                    message: format!(
                        "device_type mismatch: expected {:?}, got {:?} for device {}",
                        ref_device_type, current_device_type, device_name
                    ),
                });
            }

            let config_mismatch = match current_device_config {
                Some(v) => v != &existing.device_driver_config,
                None => !matches!(
                    existing.device_driver_config,
                    Value::Object(ref m) if m.is_empty()
                ),
            };
            if config_mismatch {
                errors.push(FieldError {
                    row: row.row_index,
                    field: "device_driver_config".to_string(),
                    code: ValidationCode::TypeMismatch,
                    message: format!("device_driver_config mismatch for device {}", device_name),
                });
            }
        } else {
            let ref_device_type = current_device_type.map(|s| s.to_string());
            let ref_device_config = current_device_config
                .cloned()
                .unwrap_or(Value::Object(Map::new()));
            refs.insert(
                device_name.to_string(),
                DeviceRef {
                    device_type: ref_device_type,
                    device_driver_config: ref_device_config,
                },
            );
        }
    }

    errors
}
