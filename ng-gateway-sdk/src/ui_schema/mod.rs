use regex::{Error as RegexError, Regex};
use workbook::Purpose;
#[cfg(test)]
#[path = "../../tests/unit/ui_schema/cell.rs"]
mod cell_tests;
#[cfg(test)]
#[path = "../../tests/unit/ui_schema/rules.rs"]
mod rule_tests;
#[cfg(test)]
#[path = "../../tests/unit/ui_schema/union.rs"]
mod union_tests;
pub mod workbook;

use self::workbook::TemplateReadLimits;
use calamine::{Data as CData, Range, Reader, Xlsx};
use rust_xlsxwriter::{
    workbook::Workbook, Color, DataValidation, DataValidationErrorStyle, DataValidationRule,
    Format, FormatPattern, Formula,
};
// Dedicated UI condition/operator types; decoupled from legacy metadata
use crate::{error::DriverError, sdk::SDK_BOOT_CONTRACT, southward::types::AccessMode};
use ng_gateway_models::value::data_type::DataType;
use serde::{de::Error as DeserializeError, Deserialize, Deserializer, Serialize};
use serde_json::{map::Entry, Map, Number, Value as Json};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    fmt::{Display, Error as FmtError, Formatter},
    io::{Read as IoRead, Seek as IoSeek, Write as IoWrite},
    mem,
    path::Path,
    sync::Arc,
};

/// Inline i18n helper for driver metadata (UiSchema)
///
/// This macro builds `UiText` values embedded in `DriverSchemas` to provide
/// localized strings without requiring a separate translation bundle. It is
/// intended for labels, descriptions, placeholders, help text, and enum item
/// labels used by the dynamic forms in the UI.
///
/// What it returns
/// - `UiText::Localized` when you pass a map or language aliases
/// - `UiText::Simple` when you pass a plain string
/// - `UiText::Key` when you pass a dictionary key
///
/// When to use what
/// - Prefer `Localized` for authoring-time strings that ship with the schema.
///   Always include an English fallback (e.g. `en-US`).
/// - Use `Key` only if you plan to resolve from a site-level dictionary (stage 2).
///   Keep keys namespaced, e.g. `driver.modbus.connection.port`.
/// - Use `Simple` for quick prototypes or when localization is not needed.
///
/// Supported forms
/// - Map style (explicit locales):
///   `ui_text!({ "en-US" => "Port", "zh-CN" => "端口" })`
/// - Alias style (convenience for common locales):
///   `ui_text!(en = "Port", zh = "端口")`
///   Aliases: `en` -> `en-US`, `zh`/`zh_cn` -> `zh-CN`.
/// - Key style (dictionary indirection):
///   `ui_text!(key = "driver.modbus.connection.port")`
/// - Plain string:
///   `ui_text!("Port")`
///
/// JSON shape (serde tagged enum with `kind`):
/// - Localized:
///   `{ "kind": "Localized", "locales": { "en-US": "Port", "zh-CN": "端口" } }`
/// - Simple:
///   `{ "kind": "Simple", "value": "Port" }`
/// - Key:
///   `{ "kind": "Key", "key": "driver.modbus.connection.port" }`
///
/// UI behavior and fallbacks
/// - The UI resolves `UiText` using the active locale with a fallback chain:
///   current-locale -> base-language -> `en-US` -> `zh-CN` -> any available.
/// - `Key` currently resolves to its key string; site-level dictionaries may
///   override it in a future phase.
///
/// Best practices
/// - Use BCP-47 language tags (e.g., `en-US`, `zh-CN`).
/// - Always provide `en-US`; add other locales as needed.
/// - Keep dictionary keys stable and namespaced.
/// - Use this only for driver form metadata; do not reuse for logs/errors.
#[macro_export]
macro_rules! ui_text {
    // Map style: ui_text!({ "en-US" => "Port", "zh-CN" => "端口" })
    ({ $($key:expr => $val:expr),+ $(,)? }) => {{
        let mut m = ::std::collections::BTreeMap::new();
        $( m.insert($key.to_string(), $val.to_string()); )+
        $crate::ui_schema::UiText::Localized { locales: m }
    }};

    // Aliases: ui_text!(en = "Port", zh = "端口")
    ( en = $en:expr $(, zh = $zh:expr )? $(, zh_cn = $zhcn:expr )? ) => {{
        let mut m = ::std::collections::BTreeMap::new();
        m.insert("en-US".to_string(), $en.to_string());
        $( m.insert("zh-CN".to_string(), $zh.to_string()); )?
        $( m.insert("zh-CN".to_string(), $zhcn.to_string()); )?
        $crate::ui_schema::UiText::Localized { locales: m }
    }};

    // Plain string: ui_text!("Port")
    ($s:expr) => {{
        $crate::ui_schema::UiText::Simple { value: $s.to_string() }
    }};
}

/// Constraints on the targets a driver can configure. These never confer write authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlRestriction {
    /// The native profile supports observation only.
    ReadOnly,
    /// Writes require driver-specific point bindings instead of generic actions.
    PointsOnly,
}

/// Installed form and workbook metadata, shared by built-in and external drivers.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DriverSchemas {
    pub channel: Vec<Node>,
    pub device: Vec<Node>,
    pub point: Vec<Node>,
    pub action: Vec<Node>,
    /// An omitted restriction leaves admission to the driver. Empty parameter
    /// fields are valid for a driver whose actions need no extra configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_restriction: Option<ControlRestriction>,
}

pub type PluginConfigSchemas = Vec<Node>;

impl DriverSchemas {
    /// Check the requested entity before issuing or parsing an import template.
    pub fn check_template(&self, entity: FlattenEntity) -> Result<(), DriverError> {
        if entity == FlattenEntity::Action && self.control_restriction.is_some() {
            return Err(DriverError::CapabilityNotSupported {
                capability_id: entity.to_string(),
            });
        }
        Ok(())
    }

    /// Parse one workbook using its qualified metadata before choosing localized headers or enums.
    /// Rows remain unvalidated until the caller applies this returned template's row rules.
    pub fn parse_template<R, F>(
        &self,
        mut reader: R,
        driver_type: &str,
        entity: FlattenEntity,
        limits: &TemplateReadLimits,
        mut check: F,
    ) -> Result<ParsedDriverTemplate, DriverError>
    where
        R: IoRead + IoSeek,
        F: FnMut() -> Result<(), DriverError>,
    {
        self.check_template(entity)?;
        workbook::preflight(&mut reader, limits, Purpose::Template, &mut check)?;
        let mut workbook = Xlsx::new(reader)
            .map_err(|error| DriverError::ExecutionError(format!("xlsx open: {error}")))?;
        let metadata = TemplateMetadata::try_from(&mut workbook)?;
        metadata.validate(driver_type, entity)?;
        check()?;
        let template = self.build_template(entity, &metadata.locale);
        if template.columns.len() > limits.max_columns as usize {
            return Err(DriverError::ResourceExhausted {
                resource: "workbook template columns".into(),
            });
        }
        let name = workbook
            .sheet_names()
            .first()
            .cloned()
            .ok_or_else(|| DriverError::ValidationError("missing import worksheet".into()))?;
        let range = workbook::range(&mut workbook, &name, limits, &mut check)?;
        let rows = template.read_rows_from_range(&metadata.locale, range, limits, &mut check)?;
        check()?;
        Ok(ParsedDriverTemplate {
            metadata,
            template,
            rows,
        })
    }

    pub fn build_template(&self, entity: FlattenEntity, locale: &str) -> DriverEntityTemplate {
        let mut columns = Vec::new();
        let mut discriminators = Vec::new();

        match entity {
            FlattenEntity::DevicePoints => {
                // Build combined template: device base + device driver + point base + point driver
                // 1) Device base columns
                self.push_base_columns(FlattenEntity::Device, locale, &mut columns);

                // 2) Device driver config columns (with prefix device_driver_config.)
                Self::flatten_nodes(
                    &self.device,
                    "device_driver_config.",
                    locale,
                    &mut columns,
                    &mut discriminators,
                    None,
                );

                // 3) Point base columns
                self.push_base_columns(FlattenEntity::Point, locale, &mut columns);

                // 4) Point driver config columns (with prefix driver_config.)
                Self::flatten_nodes(
                    &self.point,
                    "driver_config.",
                    locale,
                    &mut columns,
                    &mut discriminators,
                    None,
                );
            }
            _ => {
                let (nodes, prefix) = match entity {
                    FlattenEntity::Device => (&self.device, "driver_config."),
                    FlattenEntity::Point => (&self.point, "driver_config."),
                    FlattenEntity::Action => (&self.action, "driver_config."),
                    FlattenEntity::DevicePoints => unreachable!(),
                };

                // 1) Prepend base columns per entity (localized)
                self.push_base_columns(entity, locale, &mut columns);
                Self::flatten_nodes(
                    nodes,
                    prefix,
                    locale,
                    &mut columns,
                    &mut discriminators,
                    None,
                );
            }
        }

        // Resolve after all fields are flattened, independently of authoring order.
        // An existing typed field is the sole source for its discriminator.
        for discriminator in &discriminators {
            if !columns.iter().any(|column| {
                column.key == discriminator.key.as_ref()
                    && UnionCondition::same_scope(&column.union_condition, &discriminator.condition)
            }) {
                let items = discriminator
                    .values
                    .iter()
                    .map(|key| EnumItem {
                        key: key.clone(),
                        label: UiText::Simple {
                            value: key.as_str().map_or_else(|| key.to_string(), str::to_owned),
                        },
                    })
                    .collect::<Vec<_>>();
                let localized = UiDataType::localize_enum_items(&items, locale);
                columns.push(FlattenColumn {
                    key: discriminator.key.to_string(),
                    label: discriminator.label.clone(),
                    data_type: UiDataType::Enum { items },
                    rules: None,
                    when: None,
                    union_condition: discriminator.condition.as_ref().map(Arc::clone),
                    enum_items_localized: Some(localized),
                });
            }
        }

        let mut labels = BTreeMap::new();
        for column in &columns {
            *labels.entry(column.label.as_str()).or_insert(0_usize) += 1;
        }
        let ambiguous_headers: Vec<String> = labels
            .into_iter()
            .filter(|(_, count)| *count > 1)
            .map(|(label, _)| label.to_owned())
            .collect();
        if !ambiguous_headers.is_empty() {
            // A prefix absent from every original label prevents a generated header
            // from aliasing an existing label, including deliberately bracketed names.
            let mut salt = 0_usize;
            let mut marker = format!("#{salt}:");
            while columns
                .iter()
                .any(|column| column.label.starts_with(&marker))
            {
                // Distinct finite prefixes require at most columns.len() + 1 trials.
                salt += 1;
                marker = format!("#{salt}:");
            }
            for (index, column) in columns.iter_mut().enumerate() {
                if ambiguous_headers.contains(&column.label) {
                    column.label =
                        format!("{marker}{}: {} [{}]", index + 1, column.label, column.key);
                }
            }
        }
        DriverEntityTemplate {
            columns,
            discriminators,
            ambiguous_headers,
        }
    }

    fn flatten_nodes(
        nodes: &[Node],
        prefix: &str,
        locale: &str,
        out: &mut Vec<FlattenColumn>,
        discriminators: &mut Vec<UnionDiscriminator>,
        condition: Option<&Arc<UnionCondition>>,
    ) {
        for node in nodes {
            match node {
                Node::Field(field) => {
                    let enum_items_localized = match &field.data_type {
                        UiDataType::Enum { items } => {
                            Some(UiDataType::localize_enum_items(items, locale))
                        }
                        _ => None,
                    };
                    out.push(FlattenColumn {
                        key: format!("{prefix}{}", field.path),
                        label: field.label.resolve(locale),
                        data_type: field.data_type.clone(),
                        rules: field.rules.clone(),
                        when: field.when.as_ref().map(|rules| {
                            rules
                                .iter()
                                .cloned()
                                .map(|mut rule| {
                                    if !matches!(
                                        rule.target.as_str(),
                                        "access_mode" | "data_type" | "param_data_type"
                                    ) {
                                        rule.target = format!("{prefix}{}", rule.target);
                                    }
                                    rule
                                })
                                .collect()
                        }),
                        union_condition: condition.map(Arc::clone),
                        enum_items_localized,
                    });
                }
                Node::Group(group) => Self::flatten_nodes(
                    &group.children,
                    prefix,
                    locale,
                    out,
                    discriminators,
                    condition,
                ),
                Node::Union(union) => {
                    let key: Arc<str> = Arc::from(format!("{prefix}{}", union.discriminator));
                    discriminators.push(UnionDiscriminator {
                        key: Arc::clone(&key),
                        label: union.discriminator.clone(),
                        condition: condition.map(Arc::clone),
                        values: union
                            .mapping
                            .iter()
                            .map(|case| case.case_value.clone())
                            .collect(),
                    });
                    for case in &union.mapping {
                        let branch = Arc::new(UnionCondition {
                            discriminator: Arc::clone(&key),
                            case_value: case.case_value.clone(),
                            parent: condition.map(Arc::clone),
                        });
                        Self::flatten_nodes(
                            &case.children,
                            prefix,
                            locale,
                            out,
                            discriminators,
                            Some(&branch),
                        );
                    }
                }
            }
        }
    }

    /// Push base columns for each entity before driver schema columns.
    /// This ensures template headers place common fields first and support localization.
    fn push_base_columns(&self, entity: FlattenEntity, locale: &str, out: &mut Vec<FlattenColumn>) {
        match entity {
            FlattenEntity::Device => {
                // device_name
                out.push(FlattenColumn {
                    key: "device_name".to_string(),
                    label: Self::loc(locale, "设备名称", "Device Name"),
                    data_type: UiDataType::String,
                    rules: Some(Rules {
                        required: Some(RuleValue::Value(true)),
                        ..Default::default()
                    }),
                    when: None,
                    union_condition: None,
                    enum_items_localized: None,
                });
                // device_type (readonly in many flows, but exported for clarity)
                out.push(FlattenColumn {
                    key: "device_type".to_string(),
                    label: Self::loc(locale, "设备类型", "Device Type"),
                    data_type: UiDataType::String,
                    rules: Some(Rules {
                        required: Some(RuleValue::Value(true)),
                        ..Default::default()
                    }),
                    when: None,
                    union_condition: None,
                    enum_items_localized: None,
                });
            }
            FlattenEntity::Point => {
                // name
                out.push(FlattenColumn {
                    key: "name".to_string(),
                    label: Self::loc(locale, "名称", "Name"),
                    data_type: UiDataType::String,
                    rules: Some(Rules {
                        required: Some(RuleValue::Value(true)),
                        ..Default::default()
                    }),
                    when: None,
                    union_condition: None,
                    enum_items_localized: None,
                });
                // key
                out.push(FlattenColumn {
                    key: "key".to_string(),
                    label: Self::loc(locale, "键名", "Key"),
                    data_type: UiDataType::String,
                    rules: Some(Rules {
                        required: Some(RuleValue::Value(true)),
                        ..Default::default()
                    }),
                    when: None,
                    union_condition: None,
                    enum_items_localized: None,
                });
                // type (DataPointType)
                out.push(FlattenColumn {
                    key: "type".to_string(),
                    label: Self::loc(locale, "类型", "Type"),
                    data_type: UiDataType::Enum {
                        items: Self::enum_items_datapoint_type(locale),
                    },
                    rules: Some(Rules {
                        required: Some(RuleValue::Value(true)),
                        ..Default::default()
                    }),
                    when: None,
                    union_condition: None,
                    enum_items_localized: None,
                });
                // data_type (DataType)
                out.push(FlattenColumn {
                    key: "data_type".to_string(),
                    label: Self::loc(locale, "数据类型", "Data Type"),
                    data_type: UiDataType::Enum {
                        items: Self::enum_items_data_type(locale),
                    },
                    rules: Some(Rules {
                        required: Some(RuleValue::Value(true)),
                        ..Default::default()
                    }),
                    when: None,
                    union_condition: None,
                    enum_items_localized: None,
                });
                // access_mode (AccessMode)
                out.push(FlattenColumn {
                    key: "access_mode".to_string(),
                    label: Self::loc(locale, "访问模式", "Access Mode"),
                    data_type: UiDataType::Enum {
                        items: self.enum_items_access_mode(),
                    },
                    rules: Some(Rules {
                        required: Some(RuleValue::Value(true)),
                        ..Default::default()
                    }),
                    when: None,
                    union_condition: None,
                    enum_items_localized: None,
                });
                // unit
                out.push(FlattenColumn {
                    key: "unit".to_string(),
                    label: Self::loc(locale, "单位", "Unit"),
                    data_type: UiDataType::String,
                    rules: None,
                    when: None,
                    union_condition: None,
                    enum_items_localized: None,
                });
                // min_value, max_value
                for (k, l_en, l_zh) in [
                    ("min_value", "Min Value", "最小值"),
                    ("max_value", "Max Value", "最大值"),
                ] {
                    out.push(FlattenColumn {
                        key: k.to_string(),
                        label: Self::loc(locale, l_zh, l_en),
                        data_type: UiDataType::Any,
                        rules: None,
                        when: None,
                        union_condition: None,
                        enum_items_localized: None,
                    });
                }

                // transform_* (logical datatype + affine transform)
                out.push(FlattenColumn {
                    key: "transform_data_type".to_string(),
                    label: Self::loc(locale, "逻辑数据类型", "Logical Data Type"),
                    data_type: UiDataType::Enum {
                        items: Self::enum_items_data_type(locale),
                    },
                    rules: None,
                    when: None,
                    union_condition: None,
                    enum_items_localized: None,
                });
                for (k, l_en, l_zh, dt) in [
                    (
                        "transform_scale",
                        "Transform Scale",
                        "缩放比例",
                        UiDataType::Float,
                    ),
                    (
                        "transform_offset",
                        "Transform Offset",
                        "偏移量",
                        UiDataType::Float,
                    ),
                    (
                        "transform_negate",
                        "Transform Negate",
                        "取反",
                        UiDataType::Boolean,
                    ),
                ] {
                    out.push(FlattenColumn {
                        key: k.to_string(),
                        label: Self::loc(locale, l_zh, l_en),
                        data_type: dt,
                        rules: None,
                        when: None,
                        union_condition: None,
                        enum_items_localized: None,
                    });
                }
            }
            FlattenEntity::Action => {
                // One row per parameter. Include action-level fields first.
                out.push(FlattenColumn {
                    key: "action_name".to_string(),
                    label: Self::loc(locale, "动作名称", "Action Name"),
                    data_type: UiDataType::String,
                    rules: Some(Rules {
                        required: Some(RuleValue::Value(true)),
                        ..Default::default()
                    }),
                    when: None,
                    union_condition: None,
                    enum_items_localized: None,
                });
                out.push(FlattenColumn {
                    key: "command".to_string(),
                    label: Self::loc(locale, "命令", "Command"),
                    data_type: UiDataType::String,
                    rules: Some(Rules {
                        required: Some(RuleValue::Value(true)),
                        ..Default::default()
                    }),
                    when: None,
                    union_condition: None,
                    enum_items_localized: None,
                });
                // Parameter-level base fields
                out.push(FlattenColumn {
                    key: "param_name".to_string(),
                    label: Self::loc(locale, "参数名称", "Param Name"),
                    data_type: UiDataType::String,
                    rules: Some(Rules {
                        required: Some(RuleValue::Value(true)),
                        ..Default::default()
                    }),
                    when: None,
                    union_condition: None,
                    enum_items_localized: None,
                });
                out.push(FlattenColumn {
                    key: "param_key".to_string(),
                    label: Self::loc(locale, "参数键名", "Param Key"),
                    data_type: UiDataType::String,
                    rules: Some(Rules {
                        required: Some(RuleValue::Value(true)),
                        ..Default::default()
                    }),
                    when: None,
                    union_condition: None,
                    enum_items_localized: None,
                });
                out.push(FlattenColumn {
                    key: "param_data_type".to_string(),
                    label: Self::loc(locale, "数据类型", "Param Data Type"),
                    data_type: UiDataType::Enum {
                        items: Self::enum_items_data_type(locale),
                    },
                    rules: Some(Rules {
                        required: Some(RuleValue::Value(true)),
                        ..Default::default()
                    }),
                    when: None,
                    union_condition: None,
                    enum_items_localized: None,
                });
                out.push(FlattenColumn {
                    key: "param_required".to_string(),
                    label: Self::loc(locale, "是否必填", "Required"),
                    data_type: UiDataType::Boolean,
                    rules: Some(Rules {
                        required: Some(RuleValue::Value(true)),
                        ..Default::default()
                    }),
                    when: None,
                    union_condition: None,
                    enum_items_localized: None,
                });
                out.push(FlattenColumn {
                    key: "param_default_value".to_string(),
                    label: Self::loc(locale, "默认值", "Default Value"),
                    data_type: UiDataType::Any,
                    rules: None,
                    when: None,
                    union_condition: None,
                    enum_items_localized: None,
                });
                out.push(FlattenColumn {
                    key: "param_min_value".to_string(),
                    label: Self::loc(locale, "最小值", "Min Value"),
                    data_type: UiDataType::Any,
                    rules: None,
                    when: None,
                    union_condition: None,
                    enum_items_localized: None,
                });
                out.push(FlattenColumn {
                    key: "param_max_value".to_string(),
                    label: Self::loc(locale, "最大值", "Max Value"),
                    data_type: UiDataType::Any,
                    rules: None,
                    when: None,
                    union_condition: None,
                    enum_items_localized: None,
                });

                // param_transform_* (logical datatype + affine transform)
                out.push(FlattenColumn {
                    key: "param_transform_data_type".to_string(),
                    label: Self::loc(locale, "逻辑数据类型", "Logical Data Type"),
                    data_type: UiDataType::Enum {
                        items: Self::enum_items_data_type(locale),
                    },
                    rules: None,
                    when: None,
                    union_condition: None,
                    enum_items_localized: None,
                });
                for (k, l_en, l_zh, dt) in [
                    (
                        "param_transform_scale",
                        "Transform Scale",
                        "缩放比例",
                        UiDataType::Float,
                    ),
                    (
                        "param_transform_offset",
                        "Transform Offset",
                        "偏移量",
                        UiDataType::Float,
                    ),
                    (
                        "param_transform_negate",
                        "Transform Negate",
                        "取反",
                        UiDataType::Boolean,
                    ),
                ] {
                    out.push(FlattenColumn {
                        key: k.to_string(),
                        label: Self::loc(locale, l_zh, l_en),
                        data_type: dt,
                        rules: None,
                        when: None,
                        union_condition: None,
                        enum_items_localized: None,
                    });
                }
            }
            FlattenEntity::DevicePoints => {
                // DevicePoints is handled specially in build_template() by calling
                // push_base_columns separately for Device and Point entities.
                // This branch should never be reached.
                unreachable!("DevicePoints should not call push_base_columns directly")
            }
        }
    }

    /// Localize helper for column labels
    fn loc(locale: &str, zh_cn: &str, en: &str) -> String {
        if locale.eq_ignore_ascii_case("zh-CN") || locale.eq_ignore_ascii_case("zh") {
            zh_cn.to_string()
        } else {
            en.to_string()
        }
    }

    /// Build localized enum items for DataPointType
    fn enum_items_datapoint_type(_locale: &str) -> Vec<EnumItem> {
        vec![
            EnumItem {
                key: Json::from(0),
                label: UiText::Localized {
                    locales: BTreeMap::from([
                        ("zh-CN".to_string(), "属性".to_string()),
                        ("en".to_string(), "Attribute".to_string()),
                    ]),
                },
            },
            EnumItem {
                key: Json::from(1),
                label: UiText::Localized {
                    locales: BTreeMap::from([
                        ("zh-CN".to_string(), "遥测".to_string()),
                        ("en".to_string(), "Telemetry".to_string()),
                    ]),
                },
            },
        ]
    }

    /// Build localized enum items for AccessMode
    fn enum_items_access_mode(&self) -> Vec<EnumItem> {
        let readonly = self.control_restriction == Some(ControlRestriction::ReadOnly);
        [
            (0, "Read", "只读"),
            (1, "Write", "只写"),
            (2, "Read/Write", "读写"),
        ]
        .into_iter()
        .filter(|(mode, _, _)| !readonly || *mode == 0)
        .map(|(mode, en, zh)| EnumItem {
            key: Json::from(mode),
            label: UiText::Localized {
                locales: BTreeMap::from([
                    ("zh-CN".to_string(), zh.to_owned()),
                    ("en".to_string(), en.to_owned()),
                ]),
            },
        })
        .collect()
    }

    /// Build localized enum items for DataType
    fn enum_items_data_type(_locale: &str) -> Vec<EnumItem> {
        vec![
            (0, "Boolean", "Boolean"),
            (1, "Int8", "Int8"),
            (2, "UInt8", "UInt8"),
            (3, "Int16", "Int16"),
            (4, "UInt16", "UInt16"),
            (5, "Int32", "Int32"),
            (6, "UInt32", "UInt32"),
            (7, "Int64", "Int64"),
            (14, "Int128", "Int128"),
            (8, "UInt64", "UInt64"),
            (9, "Float32", "Float32"),
            (10, "Float64", "Float64"),
            (11, "String", "String"),
            (12, "Binary", "Binary"),
            (13, "Timestamp", "Timestamp"),
        ]
        .into_iter()
        .map(|(k, zh, en)| EnumItem {
            key: Json::from(k),
            label: UiText::Localized {
                locales: BTreeMap::from([
                    ("zh-CN".to_string(), zh.to_string()),
                    ("en".to_string(), en.to_string()),
                ]),
            },
        })
        .collect()
    }
}

/// Metadata written into hidden `__meta__` sheet alongside the data sheet.
///
/// This metadata binds a workbook to the boot contract and its driver.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemplateMetadata {
    /// Driver type identifier, e.g. "modbus", "s7"
    pub driver_type: String,
    /// Optional driver version string
    pub driver_version: Option<String>,
    /// Exact boot contract.
    pub boot_contract: String,
    /// Entity kind: "device" | "point" | "action"
    pub entity: String,
    /// Locale for header labels, e.g. "zh-CN" | "en-US"
    pub locale: String,
}

impl TemplateMetadata {
    fn from_range(range: &Range<CData>) -> Result<Self, DriverError> {
        let mut rows = range.rows();
        let header = rows.next().ok_or_else(|| {
            DriverError::ExecutionError("Template metadata sheet is empty".into())
        })?;
        if header.len() != 2
            || !matches!(&header[0], CData::String(value) if value == "key")
            || !matches!(&header[1], CData::String(value) if value == "value")
        {
            return Err(DriverError::ExecutionError(
                "Template metadata header is invalid".into(),
            ));
        }
        let mut map = BTreeMap::new();
        for row in rows {
            if row.len() != 2 {
                return Err(DriverError::ExecutionError(
                    "Template metadata row is invalid".into(),
                ));
            }
            let key = row[0].to_string();
            if key.trim().is_empty() || map.insert(key.clone(), row[1].to_string()).is_some() {
                return Err(DriverError::ExecutionError(format!(
                    "Duplicate or empty template metadata field: {key}"
                )));
            }
        }
        Self::from_map(map)
    }

    fn from_map(map: BTreeMap<String, String>) -> Result<Self, DriverError> {
        for key in map.keys() {
            if !matches!(
                key.as_str(),
                "driver_type" | "driver_version" | "boot_contract" | "entity" | "locale"
            ) {
                return Err(DriverError::ExecutionError(format!(
                    "Unknown template metadata field: {key}"
                )));
            }
        }
        let required = |key: &str| {
            map.get(key)
                .filter(|value| !value.trim().is_empty())
                .cloned()
                .ok_or_else(|| {
                    DriverError::ExecutionError(format!("Missing template metadata field: {key}"))
                })
        };
        let metadata = Self {
            driver_type: required("driver_type")?,
            driver_version: map
                .get("driver_version")
                .cloned()
                .filter(|value| !value.is_empty()),
            boot_contract: required("boot_contract")?,
            entity: required("entity")?,
            locale: required("locale")?,
        };
        metadata.validate_boot_contract()?;
        Ok(metadata)
    }

    fn validate_boot_contract(&self) -> Result<(), DriverError> {
        if self.boot_contract != SDK_BOOT_CONTRACT {
            return Err(DriverError::ExecutionError(
                "Template boot contract mismatch".into(),
            ));
        }
        Ok(())
    }

    pub fn validate(
        &self,
        expected_driver_type: &str,
        expected_entity: FlattenEntity,
    ) -> Result<(), DriverError> {
        self.validate_boot_contract()?;
        if self.driver_type != expected_driver_type {
            return Err(DriverError::ExecutionError(format!(
                "Driver type mismatch: expected {}, got {}",
                expected_driver_type, self.driver_type
            )));
        }

        let entity_str = expected_entity.to_string().to_ascii_lowercase();
        if self.entity != entity_str {
            return Err(DriverError::ExecutionError(format!(
                "Entity mismatch: expected {}, got {}",
                entity_str, self.entity
            )));
        }

        Ok(())
    }
}

impl<R> TryFrom<&mut Xlsx<R>> for TemplateMetadata
where
    R: IoRead + IoSeek,
{
    type Error = DriverError;

    /// Read and qualify the exact metadata sheet without reopening the workbook.
    fn try_from(workbook: &mut Xlsx<R>) -> Result<Self, Self::Error> {
        // The metadata grammar has five fields and its two-column header. Refuse
        // sparse coordinates before constructing even this small dense Range.
        let limits = TemplateReadLimits {
            max_rows: 6,
            max_columns: 2,
            max_cells: 12,
            ..Default::default()
        };
        let range =
            workbook::range(workbook, "__meta__", &limits, &mut || Ok(())).map_err(|error| {
                match error {
                    DriverError::ResourceExhausted { .. } => DriverError::ValidationError(
                        "template metadata exceeds its fixed field/header shape".into(),
                    ),
                    error => error,
                }
            })?;
        Self::from_range(&range)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum Node {
    Field(Box<Field>),
    Group(Group),
    Union(Union),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Group {
    pub id: String,
    pub label: UiText,
    pub description: Option<UiText>,
    pub collapsible: bool,
    pub order: Option<i32>,
    pub children: Vec<Node>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Union {
    pub order: Option<i32>,
    pub discriminator: String,
    pub mapping: Vec<UnionCase>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnionCase {
    pub case_value: Json,
    pub children: Vec<Node>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Field {
    pub path: String,
    pub label: UiText,
    pub data_type: UiDataType,
    pub default_value: Option<Json>,
    pub order: Option<i32>,
    pub ui: Option<UiProps>,
    pub rules: Option<Rules>,
    pub when: Option<Vec<When>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum UiDataType {
    String,
    Integer,
    Float,
    Boolean,
    Enum { items: Vec<EnumItem> },
    Any,
}

impl UiDataType {
    /// Localize the enum items into (key,label) pairs using the same locale strategy
    pub fn localize_enum_items(items: &[EnumItem], locale: &str) -> Vec<(Json, String)> {
        items.iter().map(|i| i.localize(locale)).collect()
    }

    /// Find enum key by its localized label. Falls back to raw key string match.
    pub fn enum_key_by_label(items: &[EnumItem], locale: &str, label: &str) -> Option<Json> {
        items
            .iter()
            .find(|i| i.label.resolve(locale) == label)
            .map(|i| i.key.clone())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EnumItem {
    pub key: Json,
    pub label: UiText,
}

impl EnumItem {
    /// Numeric XLSX cells may be floating representations of exact integer keys.
    /// Compare only losslessly representable values, then keep this declared key's type.
    fn matches_key(declared: &Json, candidate: &Json) -> bool {
        let (Json::Number(key), Json::Number(value)) = (declared, candidate) else {
            return declared == candidate;
        };
        if key == value {
            return true;
        }
        let (integer, floating) = match (key.is_f64(), value.is_f64()) {
            (false, true) => (key, value),
            (true, false) => (value, key),
            _ => return false,
        };
        let Some(floating) = floating
            .as_f64()
            .filter(|value| value.is_finite() && value.fract() == 0.0)
        else {
            return false;
        };
        if let Some(integer) = integer.as_i64() {
            // Upper bounds are exclusive because each integer MAX rounds up in binary64.
            floating >= i64::MIN as f64
                && floating < -(i64::MIN as f64)
                && floating as i64 == integer
        } else if let Some(integer) = integer.as_u64() {
            floating >= 0.0 && floating < u64::MAX as f64 && floating as u64 == integer
        } else {
            false
        }
    }

    /// Localize the enum item into (key,label) pairs using the same locale strategy
    pub fn localize(&self, locale: &str) -> (Json, String) {
        (self.key.clone(), self.label.resolve(locale))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UiProps {
    pub placeholder: Option<UiText>,
    pub help: Option<UiText>,
    pub prefix: Option<String>,
    pub suffix: Option<String>,
    pub col_span: Option<u8>,
    pub read_only: Option<bool>,
    pub disabled: Option<bool>,
}

/// Inclusive integer limit derived from another field of the same model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScaledMaximum {
    pub field: String,
    pub multiplier: u8,
}

/// One legal point representation for an enumerated driver option.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PointVariant {
    pub key: u8,
    pub access_mode: AccessMode,
    pub data_types: Vec<DataType>,
}

/// Representation and grouping of one enumerated action parameter.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParameterVariant {
    /// Original native selector value.
    pub key: u8,
    /// Wire types accepted by this selector.
    pub data_types: Vec<DataType>,
    /// Scope of parameter validation within one action.
    pub role: ParameterRole,
}

/// Cross-field obligations attached to the action selector, in local config paths.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ParameterRole {
    /// Permit the ordinary data transform.
    Value,
    /// Reject numeric scale, offset and negation.
    Literal,
    /// Require one procedure and unique addresses within each output family.
    Output { index: String, procedure: String },
    /// Require a single explicit confirmation at the fixed station address.
    Confirmation { index: String },
}

/// A procedure belongs to one command, including nonadjacent parameter rows.
pub struct OutputSelection<M> {
    procedure: Option<M>,
    addresses: BTreeSet<(u8, u16)>,
    confirmation: bool,
}
impl<M> Default for OutputSelection<M> {
    fn default() -> Self {
        Self {
            procedure: None,
            addresses: BTreeSet::new(),
            confirmation: false,
        }
    }
}
impl<M: Eq> OutputSelection<M> {
    /// Reject a second procedure or the same output family and index twice.
    pub fn output(&mut self, family: u8, index: u16, procedure: M) -> bool {
        if self.confirmation
            || self
                .procedure
                .as_ref()
                .is_some_and(|prior| *prior != procedure)
            || !self.addresses.insert((family, index))
        {
            return false;
        }
        self.procedure = Some(procedure);
        true
    }
    /// Never infer confirmation from a default or combine it with another command.
    pub fn confirmation(&mut self, index: u16, required: bool, has_default: bool) -> bool {
        if self.confirmation || self.procedure.is_some() || index != 0 || !required || has_default {
            return false;
        }
        self.confirmation = true;
        true
    }
}

/// Literal protocol units cannot be trimmed or silently normalized.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct UnitLimit {
    pub bytes: u16,
}

impl UnitLimit {
    /// Match the original UTF-8 octets, including surrounding whitespace.
    pub fn accepts(self, unit: &str) -> bool {
        !unit.is_empty()
            && unit.len() <= usize::from(self.bytes)
            && unit.trim() == unit
            && !unit.chars().any(char::is_control)
    }
}

/// The values supported by a specific channel service profile.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelValues {
    /// Valid enum keys, without the translated labels.
    Choices(Vec<Json>),
    /// Inclusive integer intervals, including disjoint selectors.
    Intervals(Vec<[u32; 2]>),
}

/// A channel field can be constrained by another channel field. The driver
/// supplies every supported selector explicitly, including the default.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelProfile {
    pub field: String,
    pub cases: Vec<(Json, ChannelValues)>,
    pub message: UiText,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Rules {
    /// Channel-only constraints. Channel configuration has no spreadsheet row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_profile: Option<ChannelProfile>,
    /// Reject noncanonical source text instead of silently changing a business key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_text: Option<UiText>,
    /// The sibling field and the bound use the same exact integer scale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scaled_maximum: Option<ScaledMaximum>,
    /// Literal, nonempty native unit with an exact UTF-8 byte bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit_limit: Option<UnitLimit>,
    /// Supported base data types and access modes per enum option.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub point_variants: Option<Vec<PointVariant>>,
    /// Supported input representations and grouping per operation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameter_variants: Option<Vec<ParameterVariant>>,
    /// Whether the field is required. Prefer set here over Field.required
    pub required: Option<RuleValue<bool>>,
    /// Numeric bounds for Integer/Float
    #[serde(default, deserialize_with = "read_numeric_rule")]
    pub min: Option<RuleValue<f64>>,
    #[serde(default, deserialize_with = "read_numeric_rule")]
    pub max: Option<RuleValue<f64>>,
    /// String length bounds
    pub min_length: Option<RuleValue<u32>>,
    pub max_length: Option<RuleValue<u32>>,
    /// Regex pattern for strings
    pub pattern: Option<RuleValue<String>>,
}

fn read_numeric_rule<'de, D>(deserializer: D) -> Result<Option<RuleValue<f64>>, D::Error>
where
    D: Deserializer<'de>,
{
    // Keep serde_json's number representation through untagged buffering.
    // A workspace consumer can enable arbitrary_precision for this dependency.
    let rule = Option::<RuleValue<Number>>::deserialize(deserializer)?;
    let finite = |value: Number| -> Result<f64, D::Error> {
        value
            .as_f64()
            .ok_or_else(|| DeserializeError::custom("numeric rule is outside the finite f64 range"))
    };
    match rule {
        None => Ok(None),
        Some(RuleValue::Value(value)) => Ok(Some(RuleValue::Value(finite(value)?))),
        Some(RuleValue::WithMessage { value, message }) => Ok(Some(RuleValue::WithMessage {
            value: finite(value)?,
            message,
        })),
    }
}

/// RuleValue allows a raw value or an object with value and message.
/// This maximizes wire compatibility with frontend needs (custom error messages).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RuleValue<T> {
    /// Primitive value, e.g., 10
    Value(T),
    /// Object form with error message, e.g., { value: 10, message: UiText }
    WithMessage { value: T, message: Option<UiText> },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct When {
    pub target: String,
    pub operator: Operator,
    pub value: Json,
    pub effect: WhenEffect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Operator {
    Eq,
    Neq,
    Gt,
    Gte,
    Lt,
    Lte,
    Contains,
    Prefix,
    Suffix,
    Regex,
    In,
    NotIn,
    Between,
    NotBetween,
    NotNull,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WhenEffect {
    /// Control whether the node is rendered (mounted) in the UI (removes DOM when false).
    ///
    /// Best practice:
    /// - Use `If`/`IfNot` for structural gating (e.g. union cases), so hidden fields do not
    ///   participate in validation and do not submit values.
    /// - Use `Visible`/`Invisible` for CSS visibility only (keeps DOM and preserves values).
    If,
    /// The inverse of `If` (a convenience effect for readability).
    IfNot,
    Visible,
    Invisible,
    Enable,
    Disable,
    Require,
    Optional,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum UiText {
    Simple { value: String },
    Localized { locales: BTreeMap<String, String> },
}

impl From<String> for UiText {
    fn from(value: String) -> Self {
        UiText::Simple { value }
    }
}

impl From<&str> for UiText {
    fn from(value: &str) -> Self {
        UiText::Simple {
            value: value.to_string(),
        }
    }
}

impl UiText {
    /// Resolve the exact locale, then its primary language when available.
    pub fn resolve(&self, locale: &str) -> String {
        match self {
            UiText::Simple { value } => value.clone(),
            UiText::Localized { locales } => locales
                .get(locale)
                .or_else(|| {
                    locale
                        .split_once('-')
                        .and_then(|(language, _)| locales.get(language))
                })
                .cloned()
                .unwrap_or_default(),
        }
    }
}

/// Entity kinds for building flattened plans
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlattenEntity {
    Device,
    Point,
    Action,
    DevicePoints,
}

impl Display for FlattenEntity {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), FmtError> {
        match self {
            FlattenEntity::Device => write!(f, "device"),
            FlattenEntity::Point => write!(f, "point"),
            FlattenEntity::Action => write!(f, "action"),
            FlattenEntity::DevicePoints => write!(f, "device-points"),
        }
    }
}

impl TryFrom<&str> for FlattenEntity {
    type Error = DriverError;
    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value.to_ascii_lowercase().as_str() {
            "device" => Ok(FlattenEntity::Device),
            "point" => Ok(FlattenEntity::Point),
            "action" => Ok(FlattenEntity::Action),
            "device-points" => Ok(FlattenEntity::DevicePoints),
            _ => Err(DriverError::InvalidEntity(value.to_string())),
        }
    }
}

/// Context of a single row used for field validation.
#[derive(Debug)]
pub struct ValidateRowContext<'a> {
    /// 0-based row index in the sheet/template
    pub row_index: usize,
    /// Current locale (e.g., "zh-CN")
    pub locale: &'a str,
    /// Map of fully-qualified keys to values (e.g., "driver_config.host")
    pub values: &'a Map<String, Json>,
}

/// One immutable selected case, retaining every outer branch owner.
#[derive(Debug, Clone)]
pub struct UnionCondition {
    /// Original selector path shared by all cases in this union.
    pub discriminator: Arc<str>,
    /// Native declared scalar key, without lossy numeric conversion.
    pub case_value: Json,
    /// Every outer branch must also be active.
    pub parent: Option<Arc<UnionCondition>>,
}
impl UnionCondition {
    /// Bound every ancestry key/value visit before processing the first data row.
    fn work(mut current: Option<&Self>) -> Result<usize, DriverError> {
        let mut total = 0_usize;
        while let Some(gate) = current {
            let value = serde_json::to_vec(&gate.case_value)
                .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
            total = total
                .checked_add(gate.discriminator.len())
                .and_then(|n| n.checked_add(value.len()))
                .and_then(|n| n.checked_add(1))
                .ok_or_else(|| DriverError::ResourceExhausted {
                    resource: "workbook union work".into(),
                })?;
            current = gate.parent.as_deref();
        }
        Ok(total)
    }
    /// Compare scope ownership without copying or interpreting its metadata.
    fn same_scope(left: &Option<Arc<Self>>, right: &Option<Arc<Self>>) -> bool {
        match (left, right) {
            (None, None) => true,
            (Some(left), Some(right)) => Arc::ptr_eq(left, right),
            _ => false,
        }
    }
    /// Visit the original ancestry without recursive stack growth.
    fn matches(&self, values: &Map<String, Json>) -> bool {
        let mut current = Some(self);
        while let Some(gate) = current {
            if !DriverEntityTemplate::get_value_by_path(values, &gate.discriminator)
                .is_some_and(|value| EnumItem::matches_key(&gate.case_value, value))
            {
                return false;
            }
            current = gate.parent.as_deref();
        }
        true
    }
}

/// One union's actual typed selector and the scope in which it is required.
#[derive(Debug, Clone)]
pub struct UnionDiscriminator {
    /// Native driver key; independent selectors never share a wire alias.
    pub key: Arc<str>,
    /// Original unprefixed header when the selector has no explicit typed field.
    pub label: String,
    /// A nested selector is required only when its parent scope is active.
    pub condition: Option<Arc<UnionCondition>>,
    /// Complete declared case keys; unknown tags cannot silently discard all fields.
    pub values: Vec<Json>,
}

/// A single flattened column derived from DriverSchemas.
#[derive(Debug, Clone)]
pub struct FlattenColumn {
    /// Fully-qualified machine key, e.g. "driver_config.host" or "inputs.ioa"
    pub key: String,
    /// Localized human-readable header text resolved with locale
    pub label: String,
    /// UI data type as declared by schema
    pub data_type: UiDataType,
    /// Validation rules attached to this field (if any)
    pub rules: Option<Rules>,
    /// When conditions (raw) that affect visibility/requirement
    pub when: Option<Vec<When>>,
    /// Complete immutable branch ancestry; shared metadata never discards an outer gate.
    pub union_condition: Option<Arc<UnionCondition>>,
    /// Localized enum items for UI/Excel dropdowns (key,label)
    pub enum_items_localized: Option<Vec<(Json, String)>>,
}

impl FlattenColumn {
    /// Decode an active native cell without dropping an unsupported nonempty scalar.
    fn read_cell(
        &self,
        cell: &CData,
        locale: &str,
        row: usize,
    ) -> Result<Option<Json>, DriverError> {
        if matches!(
            cell,
            CData::DateTime(_) | CData::DateTimeIso(_) | CData::DurationIso(_)
        ) && matches!(
            self.data_type,
            UiDataType::Integer | UiDataType::Float | UiDataType::Boolean
        ) {
            return Err(DriverError::ValidationError(format!("invalid Excel cell at row {row}, field '{}': date/duration is not a numeric or Boolean scalar",self.key)));
        }
        // Preserve the original cell kind for logical range binding. Excel
        // numeric cells cannot establish the exact text of a wide integer.
        if matches!(
            self.key.as_str(),
            "min_value" | "max_value" | "param_min_value" | "param_max_value"
        ) {
            return match cell {
                CData::Empty => Ok(None),
                CData::String(text) if text.is_empty() => Ok(None),
                CData::String(text) => Ok(Some(Json::String(text.clone()))),
                CData::Int(n) => Ok(Some(Json::from(*n))),
                CData::Float(n) if n.is_finite() => Ok(Some(Json::from(*n))),
                _ => Err(DriverError::ValidationError(format!(
                    "row {row}: invalid numeric bound for {}",
                    self.key
                ))),
            };
        }
        Ok(DriverEntityTemplate::map_cell_to_json(cell, self, locale))
    }
    fn evaluate_when(op: &Operator, lhs: Option<&Json>, rhs: &Json) -> bool {
        match op {
            Operator::NotNull => lhs.is_some() && !matches!(lhs, Some(Json::Null)),
            Operator::Eq => Self::compare(lhs, rhs, |o| o == 0),
            Operator::Neq => Self::compare(lhs, rhs, |o| o != 0),
            Operator::Gt => Self::compare(lhs, rhs, |o| o > 0),
            Operator::Gte => Self::compare(lhs, rhs, |o| o >= 0),
            Operator::Lt => Self::compare(lhs, rhs, |o| o < 0),
            Operator::Lte => Self::compare(lhs, rhs, |o| o <= 0),
            Operator::Contains => Self::contains(lhs, rhs),
            Operator::Prefix => Self::prefix(lhs, rhs),
            Operator::Suffix => Self::suffix(lhs, rhs),
            Operator::Regex => Self::regex(lhs, rhs),
            Operator::In => Self::in_list(lhs, rhs, true),
            Operator::NotIn => Self::in_list(lhs, rhs, false),
            Operator::Between => Self::between(lhs, rhs, true),
            Operator::NotBetween => Self::between(lhs, rhs, false),
        }
    }

    fn loosely_equal(a: &Json, b: &Json) -> bool {
        match (a, b) {
            (Json::String(x), Json::String(y)) => x == y,
            (Json::Bool(x), Json::Bool(y)) => x == y,
            (Json::Number(x), Json::Number(y)) => x.to_string() == y.to_string(),
            _ => a == b,
        }
    }

    fn compare<F>(lhs: Option<&Json>, rhs: &Json, f: F) -> bool
    where
        F: FnOnce(i8) -> bool,
    {
        if let Some(l) = lhs {
            if let (Some(a), Some(b)) = (Self::to_f64(l), Self::to_f64(rhs)) {
                return f(a
                    .partial_cmp(&b)
                    .map(|o| match o {
                        Ordering::Less => -1,
                        Ordering::Equal => 0,
                        Ordering::Greater => 1,
                    })
                    .unwrap_or(1));
            }
            if let (Some(a), Some(b)) = (Self::to_string(l), Self::to_string(rhs)) {
                return f(a.cmp(&b) as i8);
            }
            if let (Some(a), Some(b)) = (Self::to_bool(l), Self::to_bool(rhs)) {
                return f((a as i8) - (b as i8));
            }
        }
        false
    }

    fn to_f64(v: &Json) -> Option<f64> {
        match v {
            Json::Number(n) => n.as_f64(),
            Json::String(s) => s.parse::<f64>().ok(),
            Json::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            _ => None,
        }
    }

    fn to_string(v: &Json) -> Option<String> {
        match v {
            Json::String(s) => Some(s.clone()),
            Json::Number(n) => Some(n.to_string()),
            Json::Bool(b) => Some(b.to_string()),
            _ => None,
        }
    }

    fn to_bool(v: &Json) -> Option<bool> {
        match v {
            Json::Bool(b) => Some(*b),
            Json::String(s) => match s.as_str() {
                "true" | "1" | "yes" | "on" => Some(true),
                "false" | "0" | "no" | "off" => Some(false),
                _ => None,
            },
            Json::Number(n) => Some(n.as_f64().unwrap_or(0.0) != 0.0),
            _ => None,
        }
    }

    fn contains(lhs: Option<&Json>, rhs: &Json) -> bool {
        match (lhs, rhs) {
            (Some(Json::String(a)), Json::String(b)) => a.contains(b),
            (Some(Json::Array(arr)), _) => arr.iter().any(|v| Self::loosely_equal(v, rhs)),
            _ => false,
        }
    }

    fn prefix(lhs: Option<&Json>, rhs: &Json) -> bool {
        match (lhs, rhs) {
            (Some(Json::String(a)), Json::String(b)) => a.starts_with(b),
            _ => false,
        }
    }

    fn suffix(lhs: Option<&Json>, rhs: &Json) -> bool {
        match (lhs, rhs) {
            (Some(Json::String(a)), Json::String(b)) => a.ends_with(b),
            _ => false,
        }
    }

    fn regex(lhs: Option<&Json>, rhs: &Json) -> bool {
        // Only support string target and string pattern for performance and clarity
        let (target, pattern_spec) = match (lhs, rhs) {
            (Some(Json::String(s)), Json::String(p)) => (s, p),
            _ => return false,
        };

        // Support two styles:
        // 1) Raw pattern or inline flags:    "^abc$", "(?i)^abc$"
        // 2) JS-like delimiter with flags:  "/^abc$/i", "/foo.bar/msx"
        fn build_regex(spec: &str) -> Option<Regex> {
            if spec.starts_with('/') {
                // Find last '/' as delimiter end; allow pattern to contain '/'
                if let Some(end) = spec.rfind('/') {
                    if end > 0 {
                        let pat = &spec[1..end];
                        let flags = &spec[end + 1..];
                        let mut mods = String::new();
                        for ch in flags.chars() {
                            match ch {
                                // Supported flags mapped to Rust regex inline flags
                                'i' | 'm' | 's' | 'x' => mods.push(ch),
                                // Silently ignore unsupported flags to stay lenient
                                _ => {}
                            }
                        }
                        let final_pat = if mods.is_empty() {
                            pat.to_string()
                        } else {
                            format!("(?{}){}", mods, pat)
                        };
                        return Regex::new(&final_pat).ok();
                    }
                }
            }
            // Fallback: accept inline-flag patterns or plain patterns
            Regex::new(spec).ok()
        }

        if let Some(re) = build_regex(pattern_spec) {
            re.is_match(target)
        } else {
            false
        }
    }

    fn in_list(lhs: Option<&Json>, rhs: &Json, positive: bool) -> bool {
        let mut found = false;
        match (lhs, rhs) {
            (Some(lv), Json::Array(arr)) => {
                for v in arr {
                    if Self::loosely_equal(lv, v) {
                        found = true;
                        break;
                    }
                }
            }
            (Some(lv), Json::String(s)) => {
                // comma separated
                for part in s.split(',') {
                    if Self::to_string(lv).as_deref() == Some(part.trim()) {
                        found = true;
                        break;
                    }
                }
            }
            _ => {}
        }
        if positive {
            found
        } else {
            !found
        }
    }

    fn between(lhs: Option<&Json>, rhs: &Json, positive: bool) -> bool {
        if let (Some(a), Json::Array(arr)) = (lhs, rhs) {
            if arr.len() == 2 {
                if let (Some(v), Some(min), Some(max)) = (
                    Self::to_f64(a),
                    Self::to_f64(&arr[0]),
                    Self::to_f64(&arr[1]),
                ) {
                    let ok = v >= min && v <= max;
                    return if positive { ok } else { !ok };
                }
            }
        }
        false
    }

    /// Validate and normalize a single cell for this column with full row context.
    ///
    /// Behavior per requirements:
    /// - Locale uses '.' as decimal separator strictly
    /// - Ordinary strings are trimmed. Literal fields validate the original cell.
    /// - Enum matching is case-insensitive on both labels and string keys
    /// - Arrays are not supported
    /// - Structural conditions reject supplied inactive data. Required overrides apply only to active fields.
    pub fn validate(&self, ctx: &ValidateRowContext<'_>) -> Result<Option<Json>, FieldError> {
        let pattern = self.pattern().map_err(|_| FieldError {
            row: ctx.row_index + 2,
            field: self.key.clone(),
            code: ValidationCode::Pattern,
            message: format!("{} has an invalid validation pattern", self.label),
        })?;
        self.validate_cell(ctx, pattern.as_ref())
    }

    fn pattern(&self) -> Result<Option<Regex>, RegexError> {
        self.rules
            .as_ref()
            .and_then(|r| r.pattern.as_ref())
            .map(|rule| match rule {
                RuleValue::Value(text) | RuleValue::WithMessage { value: text, .. } => {
                    Regex::new(text)
                }
            })
            .transpose()
    }

    fn validate_cell(
        &self,
        ctx: &ValidateRowContext<'_>,
        pattern: Option<&Regex>,
    ) -> Result<Option<Json>, FieldError> {
        // Required after applying `when` overrides
        let required = self.resolve_required(ctx);

        // Union case gating
        if !self.union_applicable(ctx) {
            return Ok(None);
        }

        let enabled = self.when.iter().flatten().all(|condition| {
            let applies = || {
                Self::evaluate_when(
                    &condition.operator,
                    DriverEntityTemplate::get_value_by_path(ctx.values, &condition.target),
                    &condition.value,
                )
            };
            match condition.effect {
                WhenEffect::If => applies(),
                WhenEffect::IfNot => !applies(),
                _ => true,
            }
        });
        if !enabled {
            if self
                .read_and_trim_value(ctx, false)?
                .is_some_and(|value| !value.is_null())
            {
                return Err(FieldError {
                    row: ctx.row_index + 2,
                    field: self.key.clone(),
                    code: ValidationCode::TypeMismatch,
                    message: format!("{} is inactive for the selected configuration", self.label),
                });
            }
            return Ok(None);
        }
        let raw_opt = self.read_and_trim_value(ctx, required)?;
        let raw = match raw_opt {
            Some(v) => v,
            None => return Ok(None),
        };

        // Normalize to target type
        let normalized = self.normalize_value_for_type(&raw, ctx)?;

        // Apply rule-based validations
        self.validate_rules_on(&normalized, ctx)?;
        if let Some(pattern) = pattern {
            if Self::to_string(&normalized).is_some_and(|value| !pattern.is_match(&value)) {
                return Err(FieldError {
                    row: ctx.row_index + 2,
                    field: self.key.clone(),
                    code: ValidationCode::Pattern,
                    message: format!("{} does not match pattern", self.label),
                });
            }
        }

        Ok(Some(normalized))
    }

    fn resolve_required(&self, ctx: &ValidateRowContext<'_>) -> bool {
        let mut required = match &self.rules.as_ref().and_then(|r| r.required.as_ref()) {
            Some(RuleValue::Value(v)) => *v,
            Some(RuleValue::WithMessage { value, .. }) => *value,
            None => false,
        };
        if let Some(list) = &self.when {
            for w in list.iter() {
                if Self::evaluate_when(
                    &w.operator,
                    DriverEntityTemplate::get_value_by_path(ctx.values, &w.target),
                    &w.value,
                ) {
                    match w.effect {
                        WhenEffect::Require => required = true,
                        WhenEffect::Optional => required = false,
                        _ => {}
                    }
                }
            }
        }
        required
    }

    fn union_applicable(&self, ctx: &ValidateRowContext<'_>) -> bool {
        self.union_condition
            .as_deref()
            .is_none_or(|gate| gate.matches(ctx.values))
    }

    fn read_and_trim_value(
        &self,
        ctx: &ValidateRowContext<'_>,
        required: bool,
    ) -> Result<Option<Json>, FieldError> {
        match DriverEntityTemplate::get_value_by_path(ctx.values, &self.key) {
            Some(v) => {
                if let Json::String(s) = v {
                    if self.rules.as_ref().is_some_and(|rules| {
                        rules.unit_limit.is_some() || rules.canonical_text.is_some()
                    }) {
                        return Ok(Some(v.clone()));
                    }
                    let trimmed = s.trim();
                    if trimmed.is_empty() {
                        if required {
                            return Err(FieldError {
                                row: ctx.row_index + 2,
                                field: self.key.clone(),
                                code: ValidationCode::Required,
                                message: format!("{} is required", self.label),
                            });
                        } else {
                            return Ok(None);
                        }
                    }
                    // For Any, we keep trimming but not parsing here; parsing happens in normalize
                    Ok(Some(Json::String(trimmed.to_string())))
                } else {
                    Ok(Some(v.clone()))
                }
            }
            None => {
                if required {
                    Err(FieldError {
                        row: ctx.row_index + 2,
                        field: self.key.clone(),
                        code: ValidationCode::Required,
                        message: format!("{} is required", self.label),
                    })
                } else {
                    Ok(None)
                }
            }
        }
    }

    fn normalize_value_for_type(
        &self,
        value: &Json,
        ctx: &ValidateRowContext<'_>,
    ) -> Result<Json, FieldError> {
        let normalized = match &self.data_type {
            UiDataType::String => match value {
                Json::String(s) => Json::String(s.clone()),
                _ => match Self::to_string(value) {
                    Some(s) => Json::String(s),
                    None => {
                        return Err(FieldError {
                            row: ctx.row_index + 2,
                            field: self.key.clone(),
                            code: ValidationCode::TypeMismatch,
                            message: format!("{} type mismatch (string)", self.label),
                        })
                    }
                },
            },
            UiDataType::Integer => match value {
                Json::Number(n) if n.as_i64().is_some() => value.clone(),
                Json::String(s) => match s.parse::<i64>() {
                    Ok(n) => Json::from(n),
                    Err(_) => {
                        return Err(FieldError {
                            row: ctx.row_index + 2,
                            field: self.key.clone(),
                            code: ValidationCode::TypeMismatch,
                            message: format!("{} type mismatch (integer)", self.label),
                        })
                    }
                },
                _ => {
                    return Err(FieldError {
                        row: ctx.row_index + 2,
                        field: self.key.clone(),
                        code: ValidationCode::TypeMismatch,
                        message: format!("{} type mismatch (integer)", self.label),
                    })
                }
            },
            UiDataType::Float => match value {
                Json::Number(n) if n.as_f64().is_some() => value.clone(),
                Json::String(s) => match s.parse::<f64>() {
                    Ok(n) if n.is_finite() => Json::from(n),
                    _ => {
                        return Err(FieldError {
                            row: ctx.row_index + 2,
                            field: self.key.clone(),
                            code: ValidationCode::TypeMismatch,
                            message: format!("{} type mismatch (float)", self.label),
                        })
                    }
                },
                _ => {
                    return Err(FieldError {
                        row: ctx.row_index + 2,
                        field: self.key.clone(),
                        code: ValidationCode::TypeMismatch,
                        message: format!("{} type mismatch (float)", self.label),
                    })
                }
            },
            UiDataType::Boolean => match value {
                Json::Bool(_) => value.clone(),
                Json::String(s) => match s.to_ascii_lowercase().as_str() {
                    "true" | "1" | "yes" | "on" | "y" | "t" | "是" => Json::Bool(true),
                    "false" | "0" | "no" | "off" | "n" | "f" | "否" => Json::Bool(false),
                    _ => {
                        return Err(FieldError {
                            row: ctx.row_index + 2,
                            field: self.key.clone(),
                            code: ValidationCode::TypeMismatch,
                            message: format!("{} type mismatch (boolean)", self.label),
                        })
                    }
                },
                _ => {
                    return Err(FieldError {
                        row: ctx.row_index + 2,
                        field: self.key.clone(),
                        code: ValidationCode::TypeMismatch,
                        message: format!("{} type mismatch (boolean)", self.label),
                    })
                }
            },
            UiDataType::Enum { items } => {
                if let Some(item) = items
                    .iter()
                    .find(|item| EnumItem::matches_key(&item.key, value))
                {
                    item.key.clone()
                } else {
                    match value {
                        Json::String(s) => {
                            let s_lower = s.to_ascii_lowercase();
                            if let Some((k, _)) =
                                self.enum_items_localized.as_ref().and_then(|pairs| {
                                    pairs
                                        .iter()
                                        .find(|(_, l)| l.to_ascii_lowercase() == s_lower)
                                })
                            {
                                k.clone()
                            } else {
                                let hit = items.iter().find(|it| match &it.key {
                                    Json::String(ks) => ks.eq_ignore_ascii_case(s),
                                    Json::Number(n) => n.to_string().eq_ignore_ascii_case(s),
                                    Json::Bool(b) => b.to_string().eq_ignore_ascii_case(s),
                                    _ => false,
                                });
                                if let Some(h) = hit {
                                    h.key.clone()
                                } else {
                                    return Err(FieldError {
                                        row: ctx.row_index + 2,
                                        field: self.key.clone(),
                                        code: ValidationCode::TypeMismatch,
                                        message: format!("{} not in enum", self.label),
                                    });
                                }
                            }
                        }
                        _ => {
                            return Err(FieldError {
                                row: ctx.row_index + 2,
                                field: self.key.clone(),
                                code: ValidationCode::TypeMismatch,
                                message: format!("{} not in enum", self.label),
                            })
                        }
                    }
                }
            }
            UiDataType::Any => value.clone(),
        };
        Ok(normalized)
    }

    fn validate_rules_on(
        &self,
        normalized: &Json,
        ctx: &ValidateRowContext<'_>,
    ) -> Result<(), FieldError> {
        if let Some(rules) = &self.rules {
            let field_error = |code, reason: &str| FieldError {
                row: ctx.row_index + 2,
                field: self.key.clone(),
                code,
                message: format!("{} {reason}", self.label),
            };
            if rules.canonical_text.is_some()
                && !normalized
                    .as_str()
                    .is_some_and(|s| !s.is_empty() && s.trim() == s)
            {
                return Err(field_error(
                    ValidationCode::Pattern,
                    "requires nonempty text without surrounding whitespace",
                ));
            }
            if let Some(limit) = rules.unit_limit {
                if !normalized.as_str().is_some_and(|s| limit.accepts(s)) {
                    return Err(field_error(
                        ValidationCode::Length,
                        "requires a literal native unit within its UTF-8 byte limit",
                    ));
                }
            }
            if let Some(limit) = &rules.scaled_maximum {
                let owner = self
                    .key
                    .rsplit_once('.')
                    .and_then(|(parent, _)| {
                        DriverEntityTemplate::get_value_by_path(ctx.values, parent)
                    })
                    .and_then(Json::as_object)
                    .unwrap_or(ctx.values);
                let maximum = owner
                    .get(&limit.field)
                    .and_then(Json::as_u64)
                    .and_then(|width| width.checked_mul(u64::from(limit.multiplier)));
                if !maximum
                    .zip(normalized.as_u64())
                    .is_some_and(|(max, value)| value <= max)
                {
                    return Err(field_error(
                        ValidationCode::Range,
                        "exceeds the declared field width",
                    ));
                }
            }
            if let Some(variants) = &rules.point_variants {
                let access = ctx.values.get("access_mode").and_then(Json::as_i64);
                let kind = ctx.values.get("data_type").and_then(Json::as_i64);
                if !variants.iter().any(|variant| {
                    normalized.as_u64() == Some(u64::from(variant.key))
                        && access == Some(variant.access_mode as i64)
                        && variant.data_types.iter().any(|ty| kind == Some(*ty as i64))
                }) {
                    return Err(field_error(
                        ValidationCode::TypeMismatch,
                        "does not support the selected access mode and data type",
                    ));
                }
            }
            if matches!(self.data_type, UiDataType::Integer | UiDataType::Float) {
                if let Some(v) = FlattenColumn::to_f64(normalized) {
                    if let Some(rule) = &rules.min {
                        let minv = match rule {
                            RuleValue::Value(x) => *x,
                            RuleValue::WithMessage { value, .. } => *value,
                        };
                        if v < minv {
                            return Err(FieldError {
                                row: ctx.row_index + 2,
                                field: self.key.clone(),
                                code: ValidationCode::Range,
                                message: format!("{} < min {}", self.label, minv),
                            });
                        }
                    }
                    if let Some(rule) = &rules.max {
                        let maxv = match rule {
                            RuleValue::Value(x) => *x,
                            RuleValue::WithMessage { value, .. } => *value,
                        };
                        if v > maxv {
                            return Err(FieldError {
                                row: ctx.row_index + 2,
                                field: self.key.clone(),
                                code: ValidationCode::Range,
                                message: format!("{} > max {}", self.label, maxv),
                            });
                        }
                    }
                }
            }

            if matches!(self.data_type, UiDataType::String | UiDataType::Enum { .. }) {
                if let Some(s) = FlattenColumn::to_string(normalized) {
                    if let Some(rule) = &rules.min_length {
                        let minl = match rule {
                            RuleValue::Value(x) => *x as usize,
                            RuleValue::WithMessage { value, .. } => *value as usize,
                        };
                        if s.chars().count() < minl {
                            return Err(FieldError {
                                row: ctx.row_index + 2,
                                field: self.key.clone(),
                                code: ValidationCode::Length,
                                message: format!("{} length < {}", self.label, minl),
                            });
                        }
                    }
                    if let Some(rule) = &rules.max_length {
                        let maxl = match rule {
                            RuleValue::Value(x) => *x as usize,
                            RuleValue::WithMessage { value, .. } => *value as usize,
                        };
                        if s.chars().count() > maxl {
                            return Err(FieldError {
                                row: ctx.row_index + 2,
                                field: self.key.clone(),
                                code: ValidationCode::Length,
                                message: format!("{} length > {}", self.label, maxl),
                            });
                        }
                    }
                }
            }

            // For Any: apply numeric or string rules based on the runtime value type
            if matches!(self.data_type, UiDataType::Any) {
                if let Some(v) = FlattenColumn::to_f64(normalized) {
                    if let Some(rule) = &rules.min {
                        let minv = match rule {
                            RuleValue::Value(x) => *x,
                            RuleValue::WithMessage { value, .. } => *value,
                        };
                        if v < minv {
                            return Err(FieldError {
                                row: ctx.row_index + 2,
                                field: self.key.clone(),
                                code: ValidationCode::Range,
                                message: format!("{} < min {}", self.label, minv),
                            });
                        }
                    }
                    if let Some(rule) = &rules.max {
                        let maxv = match rule {
                            RuleValue::Value(x) => *x,
                            RuleValue::WithMessage { value, .. } => *value,
                        };
                        if v > maxv {
                            return Err(FieldError {
                                row: ctx.row_index + 2,
                                field: self.key.clone(),
                                code: ValidationCode::Range,
                                message: format!("{} > max {}", self.label, maxv),
                            });
                        }
                    }
                }

                if let Some(s) = FlattenColumn::to_string(normalized) {
                    if let Some(rule) = &rules.min_length {
                        let minl = match rule {
                            RuleValue::Value(x) => *x as usize,
                            RuleValue::WithMessage { value, .. } => *value as usize,
                        };
                        if s.chars().count() < minl {
                            return Err(FieldError {
                                row: ctx.row_index + 2,
                                field: self.key.clone(),
                                code: ValidationCode::Length,
                                message: format!("{} length < {}", self.label, minl),
                            });
                        }
                    }
                    if let Some(rule) = &rules.max_length {
                        let maxl = match rule {
                            RuleValue::Value(x) => *x as usize,
                            RuleValue::WithMessage { value, .. } => *value as usize,
                        };
                        if s.chars().count() > maxl {
                            return Err(FieldError {
                                row: ctx.row_index + 2,
                                field: self.key.clone(),
                                code: ValidationCode::Length,
                                message: format!("{} length > {}", self.label, maxl),
                            });
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// A flattened view for a specific entity, ready for template generation or import validation
#[derive(Debug, Clone)]
pub struct DriverEntityTemplate {
    /// All columns (including union discriminator and case fields)
    pub columns: Vec<FlattenColumn>,
    /// Typed selectors and their original parent scope, ordered before descendant selectors.
    pub discriminators: Vec<UnionDiscriminator>,
    /// Unqualified colliding labels are rejected rather than mapped to an arbitrary field.
    /// Generated templates replace only these labels with unique qualified headers.
    pub ambiguous_headers: Vec<String>,
}

/// Metadata-qualified locale, localized schema and raw rows from one workbook read.
#[derive(Debug)]
pub struct ParsedDriverTemplate {
    /// Exact driver/entity/boot metadata already checked against the requested route.
    pub metadata: TemplateMetadata,
    /// Header and enum rules built from this workbook's metadata locale.
    pub template: DriverEntityTemplate,
    /// Parsed source rows; callers still perform complete row and domain validation.
    pub rows: Vec<TemplateRow>,
}

/// Original worksheet position and raw values, before row validation.
#[derive(Debug, Clone)]
pub struct TemplateRow {
    /// One-based physical Excel row, retaining gaps and an offset header.
    pub row_index: usize,
    /// Raw mapped values awaiting this entity template's complete validation.
    pub values: Map<String, Json>,
}

impl DriverEntityTemplate {
    /// Validate every row under its original physical position and bounded diagnostic owner.
    pub fn validate_and_normalize_rows<F>(
        &self,
        rows: Vec<TemplateRow>,
        locale: &str,
        limits: &TemplateReadLimits,
        mut check: F,
    ) -> Result<RowValidation, DriverError>
    where
        F: FnMut() -> Result<(), DriverError>,
    {
        limits.validate()?;
        self.check_validation_work(rows.len(), limits)?;
        // Compile per admitted column, never per cell. Do not accept a malformed
        // driver expression by silently omitting its validation.
        let patterns = self
            .columns
            .iter()
            .map(|column| {
                check()?;
                column.pattern().map_err(|_| {
                    DriverError::ConfigurationError(format!(
                        "invalid validation pattern for {}",
                        column.key
                    ))
                })
            })
            .collect::<Result<Vec<_>, DriverError>>()?;
        let selector_columns = self.selector_columns()?;
        let selector_indices = selector_columns.iter().copied().collect::<BTreeSet<_>>();
        let total = rows.len();
        let mut valids = Vec::new();
        valids
            .try_reserve_exact(total)
            .map_err(|_| DriverError::ResourceExhausted {
                resource: "validated workbook row storage".into(),
            })?;
        let mut diagnostics = FieldDiagnostics::default();
        for row in rows {
            check()?;
            let row_index = row.row_index;
            if !(2..=limits.max_rows as usize).contains(&row_index) {
                return Err(DriverError::ValidationError(
                    "invalid physical worksheet row".into(),
                ));
            }
            let mut normalized_row = row.values;
            let mut row_has_error = false;
            // Selectors normalize before their children, regardless of sheet/column order.
            for (discriminator, index) in self.discriminators.iter().zip(&selector_columns) {
                check()?;
                if discriminator
                    .condition
                    .as_deref()
                    .is_some_and(|gate| !gate.matches(&normalized_row))
                {
                    continue;
                }
                let column = &self.columns[*index];
                let context = ValidateRowContext {
                    row_index: row_index.saturating_sub(2),
                    locale,
                    values: &normalized_row,
                };
                let value = column.validate_cell(&context, patterns[*index].as_ref());
                match value {
                    Ok(Some(value))
                        if discriminator
                            .values
                            .iter()
                            .any(|key| EnumItem::matches_key(key, &value)) =>
                    {
                        Self::insert_nested(&mut normalized_row, &column.key, value);
                    }
                    result => {
                        let error = match result {
                            Err(error) => error,
                            Ok(value) => FieldError {
                                row: row_index,
                                field: column.key.clone(),
                                code: if value.is_some() {
                                    ValidationCode::DiscriminatorMismatch
                                } else {
                                    ValidationCode::DiscriminatorMissing
                                },
                                message: format!(
                                    "missing or unknown discriminator: {}",
                                    column.key
                                ),
                            },
                        };
                        diagnostics.push(error, limits)?;
                        row_has_error = true;
                        let _ = Self::remove_by_path(&mut normalized_row, &column.key);
                    }
                }
            }
            let mut active = BTreeSet::new();
            for column in &self.columns {
                let context = ValidateRowContext {
                    row_index: row_index.saturating_sub(2),
                    locale,
                    values: &normalized_row,
                };
                if column.union_applicable(&context) && !active.insert(column.key.as_str()) {
                    return Err(DriverError::ConfigurationError(format!(
                        "multiple active template columns own field '{}'",
                        column.key
                    )));
                }
            }
            // A field retires only when no active column owns that property.
            for column in &self.columns {
                if !active.contains(column.key.as_str()) {
                    let _ = Self::remove_by_path(&mut normalized_row, &column.key);
                }
            }
            for (index, column) in self.columns.iter().enumerate() {
                check()?;
                if !active.contains(column.key.as_str()) || selector_indices.contains(&index) {
                    continue;
                }
                // An inactive alias of an active key never validates or removes that key.
                let context = ValidateRowContext {
                    row_index: row_index.saturating_sub(2),
                    locale,
                    values: &normalized_row,
                };
                if !column.union_applicable(&context) {
                    continue;
                }
                let present = Self::get_value_by_path(&normalized_row, &column.key);
                match column.validate_cell(&context, patterns[index].as_ref()) {
                    Ok(Some(value)) => {
                        if present != Some(&value) {
                            Self::insert_nested(&mut normalized_row, &column.key, value);
                        }
                    }
                    Ok(None) => {
                        let _ = Self::remove_by_path(&mut normalized_row, &column.key);
                    }
                    Err(error) => {
                        diagnostics.push(error, limits)?;
                        row_has_error = true;
                    }
                }
            }
            if !row_has_error {
                valids.push(ValidatedRow {
                    row_index,
                    values: normalized_row,
                });
            }
        }
        self.validate_parameters(&mut valids, &mut diagnostics, limits, &mut check)?;
        check()?;
        Ok(RowValidation {
            summary: ValidationSummary {
                total,
                valid: valids.len(),
                invalid: total - valids.len(),
                warn: 0,
            },
            rows: valids,
            errors: diagnostics.values,
            error_count: diagnostics.count,
        })
    }

    /// Resolve the same action grouping used by the review boundary. Keys and modes
    /// borrow normalized rows; no additional owned configuration graph is constructed.
    fn validate_parameters<F>(
        &self,
        rows: &mut Vec<ValidatedRow>,
        diagnostics: &mut FieldDiagnostics,
        limits: &TemplateReadLimits,
        check: &mut F,
    ) -> Result<(), DriverError>
    where
        F: FnMut() -> Result<(), DriverError>,
    {
        let Some((selector, variants)) = self
            .columns
            .iter()
            .find_map(|c| Some((&c.key, c.rules.as_ref()?.parameter_variants.as_ref()?)))
        else {
            return Ok(());
        };
        let mut groups: BTreeMap<(&str, &str), OutputSelection<&str>> = BTreeMap::new();
        let mut invalid = Vec::new();
        for (position, row) in rows.iter().enumerate() {
            check()?;
            let values = &row.values;
            let accepted = (|| {
                let key = Self::get_value_by_path(values, selector)?.as_u64()?;
                let variant = variants.iter().find(|v| u64::from(v.key) == key)?;
                let ty = values.get("param_data_type")?.as_i64()?;
                if !variant.data_types.iter().any(|t| *t as i64 == ty) {
                    return None;
                }
                let name = values.get("action_name")?.as_str()?;
                let command = values.get("command")?.as_str()?;
                let config = values.get("driver_config")?.as_object()?;
                let address = |path: &str| u16::try_from(config.get(path)?.as_u64()?).ok();
                let present = |field: &str| values.get(field).is_some_and(|v| !v.is_null());
                Some(match &variant.role {
                    ParameterRole::Value => true,
                    ParameterRole::Literal => {
                        !present("param_transform_scale")
                            && !present("param_transform_offset")
                            && values.get("param_transform_negate").and_then(Json::as_bool)
                                != Some(true)
                    }
                    ParameterRole::Output { index, procedure } => {
                        groups.entry((name, command)).or_default().output(
                            variant.key,
                            address(index)?,
                            config.get(procedure)?.as_str()?,
                        )
                    }
                    ParameterRole::Confirmation { index } => {
                        groups.entry((name, command)).or_default().confirmation(
                            address(index)?,
                            values.get("param_required")?.as_bool()?,
                            present("param_default_value"),
                        )
                    }
                })
            })();
            if accepted != Some(true) {
                diagnostics.push(FieldError{row:row.row_index, field:selector.clone(),code:ValidationCode::TypeMismatch,
                    message:"invalid parameter type, transform, confirmation or output address/procedure".into()},limits)?;
                invalid
                    .try_reserve(1)
                    .map_err(|_| DriverError::ResourceExhausted {
                        resource: "action validation rows".into(),
                    })?;
                invalid.push(position);
            }
        }
        drop(groups);
        if !invalid.is_empty() {
            let mut rejected = invalid.into_iter().peekable();
            let mut index = 0;
            rows.retain(|_| {
                let keep = rejected.next_if_eq(&index).is_none();
                index += 1;
                keep
            });
        }
        Ok(())
    }

    fn check_validation_work(
        &self,
        rows: usize,
        limits: &TemplateReadLimits,
    ) -> Result<(), DriverError> {
        if rows > limits.max_rows.saturating_sub(1) as usize
            || self.columns.len() > limits.max_columns as usize
            || self.discriminators.len() > limits.max_columns as usize
        {
            return Err(DriverError::ResourceExhausted {
                resource: "workbook rows or columns".into(),
            });
        }
        let resource = || DriverError::ResourceExhausted {
            resource: "workbook row validation work".into(),
        };
        let discriminator_work =
            self.discriminators
                .iter()
                .try_fold(0_usize, |sum, discriminator| {
                    let values = serde_json::to_vec(&discriminator.values)
                        .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
                    discriminator
                        .key
                        .len()
                        .checked_add(values.len())
                        .and_then(|n| n.checked_mul(3))
                        .and_then(|n| sum.checked_add(n))
                        .ok_or_else(resource)
                })?;
        let visits = self
            .columns
            .iter()
            .try_fold(discriminator_work, |sum, column| {
                if column.key.len() > limits.max_cell_bytes
                    || column.label.len() > limits.max_cell_bytes
                {
                    return Err(DriverError::ResourceExhausted {
                        resource: "workbook template column bytes".into(),
                    });
                }
                let rules = serde_json::to_vec(&(&column.rules, &column.when))
                    .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
                let variants = column.enum_items_localized.as_ref().map_or(0, |items| {
                    items.iter().fold(0_usize, |bytes, (_, label)| {
                        bytes.saturating_add(label.len() + 1)
                    })
                });
                let gates = UnionCondition::work(column.union_condition.as_deref())?;
                column
                    .key
                    .len()
                    .checked_add(column.label.len())
                    .and_then(|n| n.checked_add(rules.len()))
                    .and_then(|n| n.checked_add(variants))
                    .and_then(|n| n.checked_add(gates))
                    .and_then(|n| n.checked_mul(2))
                    .and_then(|n| n.checked_add(1))
                    .and_then(|n| sum.checked_add(n))
                    .ok_or_else(resource)
            })?;
        let lookup = self
            .columns
            .len()
            .checked_mul(discriminator_work)
            .ok_or_else(resource)?;
        if rows
            .checked_mul(visits)
            .and_then(|work| work.checked_add(lookup))
            .is_none_or(|work| work > limits.max_validation_work)
        {
            return Err(resource());
        }
        Ok(())
    }

    /// Resolve each selector to exactly one typed column in its original parent scope.
    fn selector_columns(&self) -> Result<Vec<usize>, DriverError> {
        self.discriminators
            .iter()
            .map(|discriminator| {
                self.columns
                    .iter()
                    .position(|column| {
                        column.key == discriminator.key.as_ref()
                            && UnionCondition::same_scope(
                                &column.union_condition,
                                &discriminator.condition,
                            )
                    })
                    .ok_or_else(|| {
                        DriverError::ConfigurationError("union selector has no typed column".into())
                    })
            })
            .collect()
    }

    /// Find a column by its machine key
    pub fn get_column(&self, key: &str) -> Option<&FlattenColumn> {
        self.columns.iter().find(|c| c.key == key)
    }

    /// Read rows from a range
    fn read_rows_from_range<F>(
        &self,
        locale: &str,
        range: Range<CData>,
        limits: &TemplateReadLimits,
        check: &mut F,
    ) -> Result<Vec<TemplateRow>, DriverError>
    where
        F: FnMut() -> Result<(), DriverError>,
    {
        let resource = |name: &str| DriverError::ResourceExhausted {
            resource: name.into(),
        };
        self.check_validation_work(range.height().saturating_sub(1), limits)?;
        let first_row = range.start().map_or(0, |position| position.0 as usize);
        let mut rows_iter = range.rows();
        // read header row
        let header = match rows_iter.next() {
            Some(r) => r,
            None => {
                return Err(DriverError::ValidationError(
                    "import worksheet is missing its header row".into(),
                ))
            }
        };

        // Build column index mapping: header label -> plan index
        let mut header_to_idx = Vec::with_capacity(header.len());
        for cell in header {
            let h = cell.to_string();
            if self.ambiguous_headers.contains(&h) {
                return Err(DriverError::ValidationError(format!(
                    "ambiguous import header: {h}; download the current template with qualified headers"
                )));
            }
            let idx = self.columns.iter().position(|c| c.label == h);
            header_to_idx.push(idx);
        }
        for index in 0..header_to_idx.len() {
            if let Some(column) = header_to_idx[index] {
                if header_to_idx[..index].contains(&Some(column)) {
                    return Err(DriverError::ValidationError(format!(
                        "duplicate import header: {}",
                        self.columns[column].label
                    )));
                }
            }
        }
        if header_to_idx.iter().all(Option::is_none) {
            return Err(DriverError::ValidationError(
                "import worksheet has no recognized headers for its metadata locale and entity"
                    .into(),
            ));
        }

        let selector_columns = self.selector_columns()?;
        let selector_indices = selector_columns.iter().copied().collect::<BTreeSet<_>>();
        let mut out = Vec::new();
        out.try_reserve_exact(range.height().saturating_sub(1))
            .map_err(|_| resource("workbook row storage"))?;
        let mut mapped_bytes = 0_usize;
        for (offset, row) in rows_iter.enumerate() {
            check()?;
            let row_index = first_row + offset + 2;
            let mut cells = vec![None; self.columns.len()];
            let mut has_any = false;
            for (index, cell) in row.iter().enumerate() {
                if let Some(Some(column)) = header_to_idx.get(index) {
                    cells[*column] = Some(cell);
                    has_any |= !matches!(cell, CData::Empty)
                        && !matches!(cell,CData::String(value) if value.trim().is_empty());
                    // Invalid native number/error records remain file errors in every recognized column.
                    if matches!(cell, CData::Error(_))
                        || matches!(cell,CData::Float(value) if !value.is_finite())
                    {
                        return Err(DriverError::ValidationError(format!("invalid Excel cell at row {row_index}, field '{}': Excel error or non-finite number",self.columns[*column].key)));
                    }
                }
            }
            if !has_any {
                continue;
            }
            let mut selections = Map::new();
            for (discriminator, index) in self.discriminators.iter().zip(&selector_columns) {
                check()?;
                if discriminator
                    .condition
                    .as_deref()
                    .is_some_and(|gate| !gate.matches(&selections))
                {
                    continue;
                }
                let column = &self.columns[*index];
                if let Some(cell) = cells[*index] {
                    if let Some(value) = column.read_cell(cell, locale, row_index)? {
                        let value = match value {
                            Json::String(value) => Json::String(value.trim().to_owned()),
                            value => value,
                        };
                        let context = ValidateRowContext {
                            row_index: row_index.saturating_sub(2),
                            locale,
                            values: &selections,
                        };
                        // Preserve invalid selectors for the canonical validator's bounded diagnostic.
                        let value = match column.normalize_value_for_type(&value, &context) {
                            Ok(value) => value,
                            Err(_) => value,
                        };
                        Self::insert_nested(&mut selections, &column.key, value);
                    }
                }
            }
            let mut obj = Map::new();
            let mut active = BTreeSet::new();
            for (index, column) in self.columns.iter().enumerate() {
                check()?;
                let context = ValidateRowContext {
                    row_index: row_index.saturating_sub(2),
                    locale,
                    values: &selections,
                };
                if !column.union_applicable(&context) {
                    continue;
                }
                if !active.insert(column.key.as_str()) {
                    return Err(DriverError::ConfigurationError(format!(
                        "multiple active template columns own field '{}'",
                        column.key
                    )));
                }
                let value = if selector_indices.contains(&index) {
                    Self::get_value_by_path(&selections, &column.key).cloned()
                } else {
                    match cells[index] {
                        Some(cell) => column.read_cell(cell, locale, row_index)?,
                        None => None,
                    }
                };
                if let Some(value) = value {
                    mapped_bytes = mapped_bytes
                        .checked_add(column.key.len())
                        .and_then(|n| {
                            Self::mapped_value_bytes(&value).and_then(|bytes| n.checked_add(bytes))
                        })
                        .ok_or_else(|| resource("workbook mapped bytes"))?;
                    if mapped_bytes > limits.max_mapped_bytes {
                        return Err(resource("workbook mapped bytes"));
                    }
                    obj.insert(column.key.clone(), value);
                }
            }
            Self::fold_special_prefixes(&mut obj);
            out.push(TemplateRow {
                row_index,
                values: obj,
            });
        }
        Ok(out)
    }

    /// Count application JSON data only; opaque tree/allocator control blocks remain unmeasured.
    fn mapped_value_bytes(value: &Json) -> Option<usize> {
        let own = mem::size_of::<Json>();
        match value {
            Json::String(value) => own.checked_add(value.capacity()),
            Json::Number(value) => own.checked_add(value.to_string().len()),
            Json::Array(values) => values.iter().try_fold(own, |sum, value| {
                sum.checked_add(Self::mapped_value_bytes(value)?)
            }),
            Json::Object(values) => values.iter().try_fold(own, |sum, (key, value)| {
                sum.checked_add(key.capacity())?
                    .checked_add(Self::mapped_value_bytes(value)?)
            }),
            _ => Some(own),
        }
    }

    /// Map a single Excel cell (calamine::Data) to a serde_json::Value according to UiDataType.
    ///
    /// Behavior:
    /// - Empty -> None (skip)
    /// - String: trim and skip if empty
    /// - Enum: accept localized label (String); or raw key when types match (String/Number/Bool)
    /// - Boolean: prefer Data::Bool; numeric non-zero => true; string aliases supported
    /// - Integer/Float: prefer numeric cells; fallback parse from string; bool -> 1/0
    /// - Integer conversion is exact; nonempty invalid scalar text reaches field validation
    /// - Any: preserve native cell types; for String use parse_any_str for rich parsing
    fn map_cell_to_json(cell: &CData, col: &FlattenColumn, locale: &str) -> Option<Json> {
        // Normalize Empty and whitespace-only strings to None
        match cell {
            CData::Empty => return None,
            CData::String(s) if s.trim().is_empty() => return None,
            _ => {}
        }

        match &col.data_type {
            UiDataType::String => Some(match cell {
                CData::String(s) => Json::String(s.clone()),
                CData::Int(n) => Json::String(n.to_string()),
                CData::Float(f) => Json::String(f.to_string()),
                CData::Bool(b) => Json::String(b.to_string()),
                CData::DateTimeIso(s) => Json::String(s.clone()),
                CData::DateTime(dt) => Json::String(dt.to_string()),
                CData::DurationIso(s) => Json::String(s.clone()),
                CData::Error(_) => Json::String(cell.to_string()),
                CData::Empty => return None,
            }),

            UiDataType::Integer => match cell {
                CData::Int(n) => Some(Json::from(*n)),
                // i64::MAX rounds to 2^63 as f64, so the upper comparison is strict.
                CData::Float(f)
                    if f.is_finite()
                        && f.fract() == 0.0
                        && *f >= i64::MIN as f64
                        && *f < -(i64::MIN as f64) =>
                {
                    Some(Json::from(*f as i64))
                }
                CData::Float(f) => Some(Json::from(*f)),
                CData::Bool(b) => Some(Json::from(if *b { 1i64 } else { 0i64 })),
                CData::String(s) => {
                    let st = s.trim();
                    if let Ok(n) = st.parse::<i64>() {
                        Some(Json::from(n))
                    } else {
                        Some(Json::String(s.clone()))
                    }
                }
                _ => None,
            },

            UiDataType::Float => match cell {
                CData::Float(f) => Some(Json::from(*f)),
                CData::Int(n) => Some(Json::from(*n as f64)),
                CData::Bool(b) => Some(Json::from(if *b { 1.0 } else { 0.0 })),
                CData::String(s) => {
                    let st = s.trim();
                    match st.parse::<f64>() {
                        Ok(n) if n.is_finite() => Some(Json::from(n)),
                        _ => Some(Json::String(s.clone())),
                    }
                }
                _ => None,
            },

            UiDataType::Boolean => match cell {
                CData::Bool(b) => Some(Json::Bool(*b)),
                CData::Int(n) => Some(Json::Bool(*n != 0)),
                CData::Float(f) => Some(Json::Bool(*f != 0.0)),
                CData::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                    "true" | "1" | "yes" | "on" | "y" | "t" | "是" => Some(Json::Bool(true)),
                    "false" | "0" | "no" | "off" | "n" | "f" | "否" => Some(Json::Bool(false)),
                    _ => Some(Json::String(s.clone())),
                },
                _ => None,
            },

            UiDataType::Enum { items } => {
                // 1) label match for String
                if let CData::String(s) = cell {
                    if let Some(k) = UiDataType::enum_key_by_label(items.as_slice(), locale, s) {
                        return Some(k);
                    }
                }
                // 2) direct key match for non-string cells or string-as-key
                let candidate = match cell {
                    CData::Int(n) => Json::from(*n),
                    CData::Float(f) => Json::from(*f),
                    CData::Bool(b) => Json::from(*b),
                    CData::String(s) => Json::String(s.clone()),
                    _ => Json::String(cell.to_string()),
                };
                // Unmatched nonempty cells remain visible to field validation;
                // they must not be relabelled as missing or silently removed.
                Some(
                    items
                        .iter()
                        .find(|item| EnumItem::matches_key(&item.key, &candidate))
                        .map_or(candidate, |item| item.key.clone()),
                )
            }

            UiDataType::Any => Some(match cell {
                CData::Int(n) => Json::from(*n),
                CData::Float(f) => Json::from(*f),
                CData::Bool(b) => Json::from(*b),
                CData::String(s) => {
                    if let Some(v) = Self::parse_any_str(s) {
                        v
                    } else {
                        Json::String(s.clone())
                    }
                }
                CData::DateTimeIso(s) => Json::String(s.clone()),
                CData::DateTime(dt) => Json::String(dt.to_string()),
                CData::DurationIso(s) => Json::String(s.clone()),
                CData::Error(_) => Json::String(cell.to_string()),
                CData::Empty => return None,
            }),
        }
    }

    /// Build a workbook for the template
    fn build_template_workbook(&self, locale: &str) -> Result<Workbook, DriverError> {
        let mut workbook = Workbook::new();

        // Pre-compute enum list labels and formulas without creating worksheets yet.
        let mut enum_list_formulas = vec![None; self.columns.len()];
        for (i, col) in self.columns.iter().enumerate() {
            if let UiDataType::Enum { items } = &col.data_type {
                let localized = UiDataType::localize_enum_items(items, locale);
                let list = localized.into_iter().map(|(_, l)| l).collect::<Vec<_>>();
                if !list.is_empty() {
                    let col_letter = Self::excel_col_letter(i);
                    let start_row = 1; // A1-based
                    let end_row = list.len();
                    let formula = format!(
                        "'__lists__'!${}${}:${}${}",
                        col_letter, start_row, col_letter, end_row
                    );
                    enum_list_formulas[i] = Some(formula);
                }
            }
        }

        // Create the main worksheet first to ensure there is a visible sheet.
        {
            let worksheet = workbook.add_worksheet();
            // Header format: bold, larger font, with a distinctive background fill
            let header_format = Format::new()
                .set_bold()
                .set_font_size(12.0)
                .set_background_color(Color::RGB(0xE6F7FF))
                .set_pattern(FormatPattern::Solid);
            for (i, col) in self.columns.iter().enumerate() {
                worksheet
                    .write_string_with_format(0, i as u16, &col.label, &header_format)
                    .map_err(|e| DriverError::ExecutionError(format!("xlsx write header: {e}")))?;
            }

            for (i, col) in self.columns.iter().enumerate() {
                match &col.data_type {
                    UiDataType::Enum { items: _ } => {
                        if let Some(formula_range) = &enum_list_formulas[i] {
                            let dv = DataValidation::new()
                                .allow_list_formula(Formula::new(formula_range))
                                .set_error_title("Invalid value".to_string())
                                .map_err(|e| {
                                    DriverError::ExecutionError(format!("xlsx validation: {e}"))
                                })?
                                .set_error_message("Please select a valid value".to_string())
                                .map_err(|e| {
                                    DriverError::ExecutionError(format!("xlsx validation: {e}"))
                                })?
                                .set_error_style(DataValidationErrorStyle::Warning);
                            worksheet
                                .add_data_validation(1, i as u16, 50000, i as u16, &dv)
                                .map_err(|e| {
                                    DriverError::ExecutionError(format!("xlsx validation: {e}"))
                                })?;
                        }
                    }
                    UiDataType::Integer => {
                        let (min_opt, max_opt) = col
                            .rules
                            .as_ref()
                            .map(|r| {
                                let minf = r.min.as_ref().map(|rv| match rv {
                                    RuleValue::Value(v) => *v,
                                    RuleValue::WithMessage { value, .. } => *value,
                                });
                                let maxf = r.max.as_ref().map(|rv| match rv {
                                    RuleValue::Value(v) => *v,
                                    RuleValue::WithMessage { value, .. } => *value,
                                });
                                (minf, maxf)
                            })
                            .unwrap_or((None, None));

                        // Excel whole-number formulas preserve unsigned 32-bit timing
                        // limits and relative width references without narrowing to i32.
                        let lower = min_opt.map(|v| Formula::new(v.ceil().to_string()));
                        let mut upper = max_opt.map(|v| Formula::new(v.floor().to_string()));
                        if let Some(scale) =
                            col.rules.as_ref().and_then(|r| r.scaled_maximum.as_ref())
                        {
                            let prefix = col.key.rsplit_once('.').map_or("", |(base, _)| base);
                            let key = if prefix.is_empty() {
                                scale.field.clone()
                            } else {
                                format!("{prefix}.{}", scale.field)
                            };
                            let source = self
                                .columns
                                .iter()
                                .position(|field| field.key == key)
                                .ok_or_else(|| {
                                    DriverError::ConfigurationError(format!(
                                        "missing dependent column {key}"
                                    ))
                                })?;
                            let derived = format!(
                                "${}2*{}",
                                Self::excel_col_letter(source),
                                scale.multiplier
                            );
                            upper = Some(Formula::new(match max_opt {
                                Some(limit) => format!("MIN({},{derived})", limit.floor()),
                                None => derived,
                            }));
                        }
                        let rule = match (lower, upper) {
                            (Some(min), Some(max)) => DataValidationRule::Between(min, max),
                            (Some(min), None) => DataValidationRule::GreaterThanOrEqualTo(min),
                            (None, Some(max)) => DataValidationRule::LessThanOrEqualTo(max),
                            _ => DataValidationRule::Between(
                                Formula::new(i32::MIN.to_string()),
                                Formula::new(i32::MAX.to_string()),
                            ),
                        };
                        let dv = DataValidation::new()
                            .allow_whole_number_formula(rule)
                            .set_error_title("Invalid integer".to_string())
                            .map_err(|e| {
                                DriverError::ExecutionError(format!("xlsx validation: {e}"))
                            })?
                            .set_error_message("Please enter a valid integer".to_string())
                            .map_err(|e| {
                                DriverError::ExecutionError(format!("xlsx validation: {e}"))
                            })?
                            .set_error_style(DataValidationErrorStyle::Warning);
                        worksheet
                            .add_data_validation(1, i as u16, 50000, i as u16, &dv)
                            .map_err(|e| {
                                DriverError::ExecutionError(format!("xlsx validation: {e}"))
                            })?;
                    }
                    UiDataType::Float => {
                        // 从规则中提取 min/max（若存在），直接使用 f64 规则
                        let (min_opt, max_opt) = col
                            .rules
                            .as_ref()
                            .map(|r| {
                                let minv = r.min.as_ref().map(|rv| match rv {
                                    RuleValue::Value(v) => *v,
                                    RuleValue::WithMessage { value, .. } => *value,
                                });
                                let maxv = r.max.as_ref().map(|rv| match rv {
                                    RuleValue::Value(v) => *v,
                                    RuleValue::WithMessage { value, .. } => *value,
                                });
                                (minv, maxv)
                            })
                            .unwrap_or((None, None));

                        let rule = match (min_opt, max_opt) {
                            (Some(minv), Some(maxv)) if minv.is_finite() && maxv.is_finite() => {
                                DataValidationRule::Between(minv, maxv)
                            }
                            (Some(minv), None) if minv.is_finite() => {
                                DataValidationRule::GreaterThanOrEqualTo(minv)
                            }
                            (None, Some(maxv)) if maxv.is_finite() => {
                                DataValidationRule::LessThanOrEqualTo(maxv)
                            }
                            _ => DataValidationRule::Between(f64::MIN, f64::MAX),
                        };

                        let dv = DataValidation::new()
                            .allow_decimal_number(rule)
                            .set_error_title("Invalid number".to_string())
                            .map_err(|e| {
                                DriverError::ExecutionError(format!("xlsx validation: {e}"))
                            })?
                            .set_error_message("Please enter a valid number".to_string())
                            .map_err(|e| {
                                DriverError::ExecutionError(format!("xlsx validation: {e}"))
                            })?
                            .set_error_style(DataValidationErrorStyle::Warning);
                        worksheet
                            .add_data_validation(1, i as u16, 50000, i as u16, &dv)
                            .map_err(|e| {
                                DriverError::ExecutionError(format!("xlsx validation: {e}"))
                            })?;
                    }
                    UiDataType::Boolean => {
                        let dv = DataValidation::new()
                            .allow_list_strings(&["true", "false"])
                            .map_err(|e| {
                                DriverError::ExecutionError(format!("xlsx validation: {e}"))
                            })?
                            .set_error_title("Invalid boolean".to_string())
                            .map_err(|e| {
                                DriverError::ExecutionError(format!("xlsx validation: {e}"))
                            })?
                            .set_error_message("Please enter a valid boolean".to_string())
                            .map_err(|e| {
                                DriverError::ExecutionError(format!("xlsx validation: {e}"))
                            })?
                            .set_error_style(DataValidationErrorStyle::Warning);
                        worksheet
                            .add_data_validation(1, i as u16, 50000, i as u16, &dv)
                            .map_err(|e| {
                                DriverError::ExecutionError(format!("xlsx validation: {e}"))
                            })?;
                    }
                    _ => {}
                }
            }
        }

        // After main sheet exists, create and hide the __lists__ sheet and write labels.
        {
            let lists_ws = workbook.add_worksheet();
            let _ = lists_ws.set_hidden(true).set_name("__lists__");
            // Compute and write labels on the fly to avoid storing them upfront.
            for (i, col) in self.columns.iter().enumerate() {
                if let UiDataType::Enum { items } = &col.data_type {
                    let localized = UiDataType::localize_enum_items(items, locale);
                    if localized.is_empty() {
                        continue;
                    }
                    for (ri, (_, label)) in localized.into_iter().enumerate() {
                        lists_ws
                            .write_string(ri as u32, i as u16, &label)
                            .map_err(|e| {
                                DriverError::ExecutionError(format!("xlsx list write: {e}"))
                            })?;
                    }
                }
            }
        }

        Ok(workbook)
    }

    /// Convert a zero-based column index to Excel's A1 column letters.
    /// For example: 0 -> "A", 25 -> "Z", 26 -> "AA".
    fn excel_col_letter(mut idx: usize) -> String {
        // Excel columns are 1-based in their letter representation
        let mut letters: Vec<char> = Vec::with_capacity(3);
        idx += 1;
        while idx > 0 {
            // Convert to 0-based for the current digit then map to letter
            let rem = (idx - 1) % 26;
            letters.push((b'A' + rem as u8) as char);
            idx = (idx - 1) / 26;
        }
        letters.iter().rev().collect()
    }

    /// Append a hidden `__meta__` worksheet containing the given TemplateMetadata.
    fn append_meta_sheet(
        workbook: &mut Workbook,
        metadata: &TemplateMetadata,
    ) -> Result<(), DriverError> {
        metadata.validate_boot_contract()?;
        let meta_ws = workbook.add_worksheet();
        let _ = meta_ws.set_hidden(true).set_name("__meta__");

        // headers
        meta_ws
            .write_string(0u32, 0u16, "key")
            .map_err(|e| DriverError::ExecutionError(format!("xlsx meta header: {e}")))?;
        meta_ws
            .write_string(0u32, 1u16, "value")
            .map_err(|e| DriverError::ExecutionError(format!("xlsx meta header: {e}")))?;

        let items: [(&str, Option<String>); 5] = [
            ("driver_type", Some(metadata.driver_type.clone())),
            ("driver_version", metadata.driver_version.clone()),
            ("boot_contract", Some(metadata.boot_contract.clone())),
            ("entity", Some(metadata.entity.clone())),
            ("locale", Some(metadata.locale.clone())),
        ];

        for (idx, (k, v)) in items.iter().enumerate() {
            let r = (idx as u32) + 1;
            let key_str = k.to_string();
            meta_ws
                .write_string(r, 0u16, &key_str)
                .map_err(|e| DriverError::ExecutionError(format!("xlsx meta key: {e}")))?;
            let v_str = v.clone().unwrap_or_default();
            meta_ws
                .write_string(r, 1u16, v_str.as_str())
                .map_err(|e| DriverError::ExecutionError(format!("xlsx meta value: {e}")))?;
        }

        Ok(())
    }

    /// Build a workbook and append a hidden `__meta__` sheet containing TemplateMetadata,
    /// then return the serialized buffer.
    pub fn write_with_meta_to_buffer(
        &self,
        metadata: &TemplateMetadata,
    ) -> Result<Vec<u8>, DriverError> {
        let mut workbook = self.build_template_workbook(&metadata.locale)?;
        Self::append_meta_sheet(&mut workbook, metadata)?;

        workbook
            .save_to_buffer()
            .map_err(|e| DriverError::ExecutionError(format!("xlsx save buffer: {e}")))
    }

    /// Build a workbook and append a hidden `__meta__` sheet containing TemplateMetadata,
    /// then save to a file path.
    pub fn write_with_meta_to_file<P: AsRef<Path>>(
        &self,
        metadata: &TemplateMetadata,
        path: P,
    ) -> Result<(), DriverError> {
        let mut workbook = self.build_template_workbook(&metadata.locale)?;
        Self::append_meta_sheet(&mut workbook, metadata)?;

        workbook
            .save(path)
            .map_err(|e| DriverError::ExecutionError(format!("xlsx save: {e}")))
    }

    /// Build a workbook and append a hidden `__meta__` sheet containing TemplateMetadata,
    /// then save to a writer.
    pub fn write_with_meta_to_writer<W>(
        &self,
        metadata: &TemplateMetadata,
        writer: W,
    ) -> Result<(), DriverError>
    where
        W: IoWrite + IoSeek + Send,
    {
        let mut workbook = self.build_template_workbook(&metadata.locale)?;
        Self::append_meta_sheet(&mut workbook, metadata)?;

        workbook
            .save_to_writer(writer)
            .map_err(|e| DriverError::ExecutionError(format!("xlsx save writer: {e}")))
    }

    /// Parse a string into a JSON value for UiDataType::Any.
    ///
    /// Order of attempts:
    /// - null literal ("null")
    /// - boolean aliases (true/false, 1/0, yes/no, on/off, y/n, t/f, 是/否)
    /// - integer (i64)
    /// - float (f64)
    /// - JSON object/array (starts with '{' or '[')
    /// - quoted string (single or double quotes)
    /// - fallback to plain string
    fn parse_any_str(s: &str) -> Option<Json> {
        let st = s.trim();
        if st.is_empty() {
            return None;
        }
        if st.eq_ignore_ascii_case("null") {
            return Some(Json::Null);
        }
        match st.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" | "y" | "t" | "是" => return Some(Json::Bool(true)),
            "false" | "0" | "no" | "off" | "n" | "f" | "否" => return Some(Json::Bool(false)),
            _ => {}
        }
        if (st.starts_with('{') && st.ends_with('}')) || (st.starts_with('[') && st.ends_with(']'))
        {
            if let Ok(v) = serde_json::from_str::<Json>(st) {
                return Some(v);
            }
        }
        if ((st.starts_with('"') && st.ends_with('"'))
            || (st.starts_with('\'') && st.ends_with('\'')))
            && st.len() >= 2
        {
            let unquoted = &st[1..st.len() - 1];
            return Some(Json::String(unquoted.to_string()));
        }
        if let Ok(n) = st.parse::<i64>() {
            return Some(Json::from(n));
        }
        if let Ok(n) = st.parse::<u64>() {
            return Some(Json::from(n));
        }
        // An integer outside JSON's exact native integer range remains text. Only
        // explicitly fractional/exponent syntax may fall through to floating point.
        let digits = st.strip_prefix(['-', '+']).unwrap_or(st);
        if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return Some(Json::String(st.to_string()));
        }
        match st.parse::<f64>() {
            Ok(n) if n.is_finite() => Some(Json::from(n)),
            _ => Some(Json::String(st.to_string())),
        }
    }

    /// Fold keys with well-known prefixes into nested JSON objects. Unlimited depth is supported,
    /// e.g., "driver_config.connect.policy.timeout" becomes
    /// { "driver_config": { "connect": { "policy": { "timeout": v }}}}
    /// Also supports "device_driver_config." prefix for device+points combined templates.
    fn fold_special_prefixes(obj: &mut Map<String, Json>) {
        for prefix in ["driver_config.", "device_driver_config."] {
            let mut taken: Vec<(String, Json)> = Vec::new();
            // Collect and remove prefixed entries first to avoid borrow issues
            let keys: Vec<String> = obj
                .keys()
                .filter(|k| k.starts_with(prefix))
                .cloned()
                .collect();
            for k in keys {
                if let Some(v) = obj.remove(&k) {
                    taken.push((k, v));
                }
            }

            if taken.is_empty() {
                continue;
            }

            // Ensure root object exists
            let root_name = &prefix[..prefix.len() - 1]; // strip trailing dot
            let mut root = obj
                .remove(root_name)
                .and_then(|v| match v {
                    Json::Object(m) => Some(m),
                    _ => None,
                })
                .unwrap_or_default();

            for (full_key, value) in taken.into_iter() {
                // split after the prefix
                let remainder = &full_key[prefix.len()..];
                Self::insert_nested(&mut root, remainder, value);
            }

            obj.insert(root_name.to_string(), Json::Object(root));
        }
    }

    /// Insert a value into a nested object using dotted path (unlimited depth).
    fn insert_nested(root: &mut Map<String, Json>, path: &str, value: Json) {
        let mut current = root;
        let parts: Vec<&str> = path.split('.').collect();
        let mut to_insert = Some(value);
        for (i, part) in parts.iter().enumerate() {
            if i == parts.len() - 1 {
                if let Some(v) = to_insert.take() {
                    current.insert((*part).to_string(), v);
                }
            } else {
                current = Self::ensure_child_map(current, part);
            }
        }
    }

    /// Ensure a child key exists as an object and return its mutable map reference.
    fn ensure_child_map<'a>(
        parent: &'a mut Map<String, Json>,
        key: &str,
    ) -> &'a mut Map<String, Json> {
        // Ensure the entry is initialized as an object
        match parent.entry(key.to_string()) {
            Entry::Occupied(mut occ) => {
                if !matches!(occ.get(), Json::Object(_)) {
                    occ.insert(Json::Object(Map::new()));
                }
            }
            Entry::Vacant(vac) => {
                vac.insert(Json::Object(Map::new()));
            }
        }
        // Now safely get the mutable object reference
        match parent.get_mut(key) {
            Some(Json::Object(m)) => m,
            _ => unreachable!(),
        }
    }

    /// Get a value from a nested object using dotted path, e.g., "driver_config.ca".
    fn get_value_by_path<'a>(obj: &'a Map<String, Json>, path: &str) -> Option<&'a Json> {
        let mut current_map = obj;
        let mut iter = path.split('.').peekable();
        while let Some(seg) = iter.next() {
            let v = current_map.get(seg)?;
            if iter.peek().is_none() {
                return Some(v);
            }
            match v {
                Json::Object(m) => {
                    current_map = m;
                }
                _ => return None,
            }
        }
        None
    }

    /// Remove a value from a nested object using dotted path. Returns removed value if any.
    fn remove_by_path(obj: &mut Map<String, Json>, path: &str) -> Option<Json> {
        let mut current_map = obj;
        let mut iter = path.split('.').peekable();
        while let Some(seg) = iter.next() {
            if iter.peek().is_none() {
                return current_map.remove(seg);
            }
            let next = current_map.get_mut(seg)?;
            match next {
                Json::Object(m) => {
                    current_map = m;
                }
                _ => return None,
            }
        }
        None
    }
}

/// Validation status code for a single field in import flows.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ValidationCode {
    Required,
    TypeMismatch,
    Range,
    Length,
    Pattern,
    DiscriminatorMissing,
    DiscriminatorMismatch,
    InvisibleFilled,
    Unknown,
}

/// A single field-level error captured during validation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldError {
    pub row: usize,
    pub field: String,
    pub code: ValidationCode,
    pub message: String,
}

/// Overall summary stats for an import validation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ValidationSummary {
    pub total: usize,
    pub valid: usize,
    pub invalid: usize,
    pub warn: usize,
}

/// Complete validation statistics and only the bounded retained field-error projection.
#[derive(Debug)]
pub struct RowValidation {
    /// Rows without blocking errors, retaining original worksheet positions.
    pub rows: Vec<ValidatedRow>,
    /// Exact row-level totals independent of diagnostic truncation.
    pub summary: ValidationSummary,
    /// Bounded first diagnostics; an invalid row may have more than one field error.
    pub errors: Vec<FieldError>,
    /// Exact field-error count, even after count/bytes stop retaining diagnostics.
    pub error_count: usize,
}

#[derive(Default)]
struct FieldDiagnostics {
    values: Vec<FieldError>,
    count: usize,
    bytes: usize,
}

impl FieldDiagnostics {
    fn push(&mut self, error: FieldError, limits: &TemplateReadLimits) -> Result<(), DriverError> {
        let exhausted = || DriverError::ResourceExhausted {
            resource: "workbook error diagnostic bytes".into(),
        };
        self.count = self.count.checked_add(1).ok_or_else(exhausted)?;
        if self.values.len() >= limits.max_errors {
            return Ok(());
        }
        let bytes = mem::size_of::<FieldError>()
            .checked_add(error.field.capacity())
            .and_then(|n| n.checked_add(error.message.capacity()))
            .and_then(|n| self.bytes.checked_add(n))
            .ok_or_else(exhausted)?;
        if bytes > limits.max_error_bytes {
            if self.values.is_empty() {
                return Err(exhausted());
            }
            return Ok(());
        }
        self.values.try_reserve_exact(1).map_err(|_| exhausted())?;
        self.values.push(error);
        self.bytes = bytes;
        Ok(())
    }
}

/// Public response shape for import preview.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportValidationPreview {
    pub summary: ValidationSummary,
    pub error_preview: Vec<FieldError>,
    pub preview: Vec<Map<String, Json>>, // normalized rows (first N)
}

/// A row that passed validation (or only with warnings)
#[derive(Debug, Clone)]
pub struct ValidatedRow {
    pub row_index: usize,
    pub values: Map<String, Json>,
}

/// Domain mapping trait for converting a normalized `ValidatedRow` into a domain model.
///
/// Implementors should extract required fields from `row.values` and apply any
/// driver- or entity-specific defaults using the provided `context`.
pub trait FromValidatedRow: Sized {
    /// Create a domain object from a validated row and mapping context.
    fn from_validated_row(
        row: &ValidatedRow,
        context: &RowMappingContext,
    ) -> Result<Self, DriverError>;
}

/// Mapping context that provides ambient information for domain conversion.
#[derive(Debug, Clone)]
pub struct RowMappingContext {
    /// Optional entity id for association
    pub entity_id: i32,
    /// Driver type to propagate to domain models
    pub driver_type: String,
    /// Locale used during import (from template metadata)
    pub locale: String,
}

impl DriverEntityTemplate {
    /// Map validated rows to a domain vector using the provided mapping trait.
    pub fn map_to_domain<T>(
        &self,
        validated_rows: Vec<ValidatedRow>,
        context: RowMappingContext,
    ) -> Result<Vec<T>, DriverError>
    where
        T: FromValidatedRow,
    {
        validated_rows
            .iter()
            .map(|row| T::from_validated_row(row, &context))
            .collect()
    }
}

#[cfg(test)]
mod boot_template_tests {
    use super::{
        workbook::TemplateReadLimits, BTreeMap, DriverEntityTemplate, DriverError, DriverSchemas,
        EnumItem, Field, FlattenEntity, Json, Node, TemplateMetadata, UiDataType,
        ValidateRowContext, ValidationCode, Workbook,
    };
    use calamine::{Data, Reader, Xlsx};
    use serde_json::Map;
    use std::{error::Error, io::Cursor};

    impl DriverSchemas {
        /// Exercise distinct localized field and enum labels in every supported import shape.
        fn locale_fixture() -> Self {
            let field = |en: &str, zh: &str| {
                Node::Field(Box::new(Field {
                    path: "mode".into(),
                    label: crate::ui_text!(en = en, zh = zh),
                    data_type: UiDataType::Enum {
                        items: vec![EnumItem {
                            key: Json::String("native".into()),
                            label: crate::ui_text!(en = "Native", zh = "原生"),
                        }],
                    },
                    default_value: None,
                    order: None,
                    ui: None,
                    rules: None,
                    when: None,
                }))
            };
            Self {
                device: vec![field("Device Mode", "设备模式")],
                point: vec![field("Point Mode", "点位模式")],
                action: vec![field("Action Mode", "动作模式")],
                ..Self::default()
            }
        }

        /// Write real XLSX cells with independent content and metadata locales.
        fn workbook_fixture(
            &self,
            content_locale: &str,
            metadata: &TemplateMetadata,
            unknown_headers: bool,
        ) -> Result<Vec<u8>, Box<dyn Error>> {
            let entity = FlattenEntity::try_from(metadata.entity.as_str())?;
            let template = self.build_template(entity, content_locale);
            let mut workbook = template.build_template_workbook(content_locale)?;
            let sheet = workbook.worksheet_from_index(0)?;
            sheet.write_string(1, 0, "row")?;
            for (index, column) in template.columns.iter().enumerate() {
                let index = u16::try_from(index)?;
                if unknown_headers {
                    sheet.write_string(0, index, format!("unrecognized-{index}"))?;
                }
                if let Some((_, label)) = column
                    .enum_items_localized
                    .as_ref()
                    .and_then(|items| items.first())
                {
                    sheet.write_string(1, index, label)?;
                }
            }
            DriverEntityTemplate::append_meta_sheet(&mut workbook, metadata)?;
            Ok(workbook.save_to_buffer()?)
        }
    }

    fn metadata() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("driver_type".into(), "iec61850".into()),
            ("boot_contract".into(), "boot".into()),
            ("entity".into(), "point".into()),
            ("locale".into(), "zh-CN".into()),
        ])
    }

    #[test]
    fn template_requires_the_exact_boot_contract_and_shape() {
        assert!(TemplateMetadata::from_map(metadata()).is_ok());
        let mut missing = metadata();
        missing.remove("boot_contract");
        assert!(TemplateMetadata::from_map(missing).is_err());
        let mut old = metadata();
        old.insert("boot_contract".into(), "1.0".into());
        assert!(TemplateMetadata::from_map(old).is_err());
        let mut extra = metadata();
        extra.insert("schema_version".into(), "1.0".into());
        assert!(TemplateMetadata::from_map(extra).is_err());
    }

    /// The metadata locale selects both headers and enum labels before any source row is read.
    #[test]
    fn metadata_selects_header_and_enum_locale_for_every_import_entity(
    ) -> Result<(), Box<dyn Error>> {
        let schemas = DriverSchemas::locale_fixture();
        for entity in [
            FlattenEntity::Device,
            FlattenEntity::Point,
            FlattenEntity::Action,
            FlattenEntity::DevicePoints,
        ] {
            for locale in ["en-US", "zh-CN"] {
                let metadata = TemplateMetadata {
                    driver_type: "fixture".into(),
                    driver_version: Some("0.0.0-boot".into()),
                    boot_contract: "boot".into(),
                    entity: entity.to_string(),
                    locale: locale.into(),
                };
                let bytes = schemas.workbook_fixture(locale, &metadata, false)?;
                let parsed = schemas.parse_template(
                    Cursor::new(bytes),
                    "fixture",
                    entity,
                    &TemplateReadLimits::default(),
                    || Ok(()),
                )?;
                assert_eq!(parsed.metadata.locale, locale);
                assert_eq!(parsed.rows.len(), 1);
                let first = parsed
                    .template
                    .columns
                    .first()
                    .ok_or("missing base column")?;
                assert_eq!(
                    DriverEntityTemplate::get_value_by_path(&parsed.rows[0].values, &first.key),
                    Some(&Json::String("row".into()))
                );
                let mut enums = 0;
                for column in &parsed.template.columns {
                    if column.enum_items_localized.is_some() {
                        enums += 1;
                        assert_eq!(
                            DriverEntityTemplate::get_value_by_path(
                                &parsed.rows[0].values,
                                &column.key
                            ),
                            Some(&Json::String("native".into()))
                        );
                    }
                }
                assert!(enums > 0);
            }
        }
        Ok(())
    }

    /// Route or header mismatch must be an error rather than a successful zero-row preview.
    #[test]
    fn metadata_route_and_header_mismatches_cannot_silently_drop_import_rows(
    ) -> Result<(), Box<dyn Error>> {
        let schemas = DriverSchemas::locale_fixture();
        let mut metadata = TemplateMetadata {
            driver_type: "fixture".into(),
            driver_version: Some("0.0.0-boot".into()),
            boot_contract: "boot".into(),
            entity: "point".into(),
            locale: "en-US".into(),
        };
        let bytes = schemas.workbook_fixture("en-US", &metadata, false)?;
        assert!(matches!(
            schemas.parse_template(Cursor::new(bytes.clone()), "other", FlattenEntity::Point, &TemplateReadLimits::default(), || Ok(())),
            Err(DriverError::ExecutionError(message)) if message.contains("Driver type mismatch")
        ));
        assert!(matches!(
            schemas.parse_template(Cursor::new(bytes), "fixture", FlattenEntity::Action, &TemplateReadLimits::default(), || Ok(())),
            Err(DriverError::ExecutionError(message)) if message.contains("Entity mismatch")
        ));
        let bytes = schemas.workbook_fixture("en-US", &metadata, true)?;
        assert!(matches!(
            schemas.parse_template(Cursor::new(bytes), "fixture", FlattenEntity::Point, &TemplateReadLimits::default(), || Ok(())),
            Err(DriverError::ValidationError(message)) if message.contains("recognized headers")
        ));
        metadata.locale = "zh-CN".into();
        let bytes = schemas.workbook_fixture("en-US", &metadata, false)?;
        assert!(matches!(
            schemas.parse_template(Cursor::new(bytes), "fixture", FlattenEntity::Point, &TemplateReadLimits::default(), || Ok(())),
            Err(DriverError::ValidationError(message)) if message.contains("recognized headers")
        ));
        let mut empty = Workbook::new();
        empty.add_worksheet();
        DriverEntityTemplate::append_meta_sheet(&mut empty, &metadata)?;
        assert!(matches!(
            schemas.parse_template(Cursor::new(empty.save_to_buffer()?), "fixture", FlattenEntity::Point, &TemplateReadLimits::default(), || Ok(())),
            Err(DriverError::ValidationError(message)) if message.contains("header row")
        ));
        Ok(())
    }

    /// Standard numeric XLSX cells retain the declared integer enum keys in either locale.
    #[test]
    fn numeric_xlsx_enum_cells_keep_canonical_keys_and_required_zero() -> Result<(), Box<dyn Error>>
    {
        let schemas = DriverSchemas::default();
        for locale in ["en-US", "zh-CN"] {
            let template = schemas.build_template(FlattenEntity::Point, locale);
            let mut workbook = template.build_template_workbook(locale)?;
            let sheet = workbook.worksheet_from_index(0)?;
            for (index, column) in template.columns.iter().enumerate() {
                let index = u16::try_from(index)?;
                match column.key.as_str() {
                    "name" => {
                        sheet.write_string(1, index, "numeric")?;
                    }
                    "key" => {
                        sheet.write_string(1, index, "numeric-key")?;
                    }
                    "type" => {
                        sheet.write_number(1, index, 1.0)?;
                    }
                    "data_type" => {
                        sheet.write_number(1, index, 4.0)?;
                    }
                    "access_mode" => {
                        sheet.write_number(1, index, 0.0)?;
                    }
                    _ => {}
                }
            }
            let metadata = TemplateMetadata {
                driver_type: "fixture".into(),
                driver_version: None,
                boot_contract: "boot".into(),
                entity: "point".into(),
                locale: locale.into(),
            };
            DriverEntityTemplate::append_meta_sheet(&mut workbook, &metadata)?;
            let parsed = schemas.parse_template(
                Cursor::new(workbook.save_to_buffer()?),
                "fixture",
                FlattenEntity::Point,
                &TemplateReadLimits::default(),
                || Ok(()),
            )?;
            let validation = parsed.template.validate_and_normalize_rows(
                parsed.rows,
                locale,
                &TemplateReadLimits::default(),
                || Ok(()),
            )?;
            let (valid, errors) = (validation.rows, validation.errors);
            assert!(errors.is_empty(), "numeric enum XLSX errors: {errors:?}");
            assert_eq!(valid.len(), 1);
            for (key, expected) in [("type", 1), ("data_type", 4), ("access_mode", 0)] {
                assert_eq!(
                    valid[0].values.get(key).and_then(Json::as_i64),
                    Some(expected)
                );
            }
        }
        Ok(())
    }

    /// The normal English workbook exposes labels stored under the primary language tag.
    #[test]
    fn english_workbook_builtin_enum_labels_roundtrip() -> Result<(), Box<dyn Error>> {
        let locale = "en-US";
        let template = DriverSchemas::default().build_template(FlattenEntity::Point, locale);
        let mut workbook = template.build_template_workbook(locale)?;
        let mut exported = Xlsx::new(Cursor::new(workbook.save_to_buffer()?))?;
        let options = exported.worksheet_range("__lists__")?;
        for (key, index, label, code) in [
            ("type", 1, "Telemetry", 1),
            ("data_type", 0, "Boolean", 0),
            ("access_mode", 0, "Read", 0),
        ] {
            let (column_index, column) = template
                .columns
                .iter()
                .enumerate()
                .find(|(_, column)| column.key == key)
                .ok_or("missing built-in enum column")?;
            let cell = options
                .get_value((index, u32::try_from(column_index)?))
                .ok_or("missing built-in enum label")?;
            assert_eq!(cell, &Data::String(label.into()));
            assert_eq!(
                DriverEntityTemplate::map_cell_to_json(cell, column, locale),
                Some(Json::from(code))
            );
        }
        Ok(())
    }

    /// Numeric key equivalence cannot round large IDs, saturate at bounds or hide invalid cells.
    #[test]
    fn numeric_enum_matching_is_exact_and_unmatched_cells_are_type_errors(
    ) -> Result<(), Box<dyn Error>> {
        for (key, candidate, matches) in [
            (Json::from(0), Json::from(-0.0), true),
            (Json::from(4), Json::from(4.0), true),
            (Json::from(4.0), Json::from(4), true),
            (Json::from(4), Json::from(4.5), false),
            (
                Json::from(9_007_199_254_740_993_i64),
                Json::from(9_007_199_254_740_992.0),
                false,
            ),
            (Json::from(i64::MAX), Json::from(i64::MAX as f64), false),
            (Json::from(i64::MIN), Json::from(i64::MIN as f64), true),
            (Json::from(u64::MAX), Json::from(u64::MAX as f64), false),
            (Json::from(0), Json::Bool(false), false),
            (Json::from(1), Json::String("1".into()), false),
        ] {
            assert_eq!(EnumItem::matches_key(&key, &candidate), matches);
        }
        let template = DriverSchemas::default().build_template(FlattenEntity::Point, "en-US");
        let column = template
            .get_column("data_type")
            .ok_or("missing numeric enum column")?;
        for value in [4.5, 9999.0] {
            let mapped =
                DriverEntityTemplate::map_cell_to_json(&Data::Float(value), column, "en-US")
                    .ok_or("unmatched numeric cell was dropped")?;
            assert_eq!(mapped, Json::from(value));
            let values = Map::from_iter([(column.key.clone(), mapped)]);
            let context = ValidateRowContext {
                row_index: 0,
                locale: "en-US",
                values: &values,
            };
            let error = column
                .validate(&context)
                .err()
                .ok_or("invalid numeric enum was accepted")?;
            assert!(matches!(error.code, ValidationCode::TypeMismatch));
        }
        Ok(())
    }
}
