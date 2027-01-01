use ng_gateway_sdk::{
    ui_schema::{
        DriverSchemas, EnumItem, Field, Node, RuleValue, Rules, UiDataType, Union, UnionCase,
    },
    ui_text,
};
use ng_proto_s7::address::Address;
use serde_json::json;

use crate::types::CpuType;

/// Build static metadata once to be embedded as JSON for the gateway UI/config
pub(super) fn build_metadata() -> DriverSchemas {
    DriverSchemas {
        channel: build_channel_nodes(),
        device: build_device_nodes(),
        point: build_point_nodes(),
        action: build_point_nodes(),
        control_restriction: None,
    }
}

/// Build channel-level configuration nodes for the S7 driver.
fn build_channel_nodes() -> Vec<Node> {
    vec![
            Node::Field(Box::new(Field {
                path: "cpu".into(),
                label: ui_text!(en = "CPU Type", zh = "CPU 类型"),
                data_type: UiDataType::Enum {
                    items: vec![
                        EnumItem {
                            key: json!(CpuType::S7200 as u16),
                            label: ui_text!(en = "S7200", zh = "S7200")
                        },
                        EnumItem {
                            key: json!(CpuType::S7200Smart as u16),
                            label: ui_text!(en = "S7200Smart", zh = "S7200Smart")
                        },
                        EnumItem {
                            key: json!(CpuType::S7300 as u16),
                            label: ui_text!(en = "S7300", zh = "S7300")
                        },
                        EnumItem {
                            key: json!(CpuType::S7400 as u16),
                            label: ui_text!(en = "S7400", zh = "S7400")
                        },
                        EnumItem {
                            key: json!(CpuType::S71200 as u16),
                            label: ui_text!(en = "S1200", zh = "S1200")
                        },
                        EnumItem {
                            key: json!(CpuType::S71500 as u16),
                            label: ui_text!(en = "S1500", zh = "S1500")
                        },
                        EnumItem {
                            key: json!(CpuType::Logo0BA8 as u16),
                            label: ui_text!(en = "Logo0BA8", zh = "Logo0BA8")
                        },
                    ],
                },
                default_value: Some(json!(CpuType::S71500 as u16)),
                order: Some(1),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::WithMessage {
                        value: true,
                        message: Some(ui_text!(en = "CPU Type is required", zh = "CPU 类型是必填项"))
                    }),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "host".into(),
                label: ui_text!(en = "Host", zh = "主机"),
                data_type: UiDataType::String,
                default_value: None,
                order: Some(2),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::WithMessage {
                        value: true,
                        message: Some(ui_text!(en = "Host is required", zh = "主机是必填项"))
                    }),
                    pattern: Some(RuleValue::WithMessage {
                        value: "^(?:(?:[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?)(?:\\.(?:[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?))*|(?:(?:25[0-5]|2[0-4]\\d|1\\d\\d|[1-9]?\\d)\\.){3}(?:25[0-5]|2[0-4]\\d|1\\d\\d|[1-9]?\\d))$".to_string(),
                        message: Some(ui_text!(en = "Enter a valid IPv4 address or hostname (no schema/port)", zh = "请输入有效的 IPv4 或主机名（不含协议和端口）")),
                    }),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "port".into(),
                label: ui_text!(en = "Port", zh = "端口"),
                data_type: UiDataType::Integer,
                default_value: Some(json!(102)),
                order: Some(3),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::WithMessage {
                        value: true,
                        message: Some(ui_text!(en = "Port is required", zh = "端口是必填项"))
                    }),
                    min: Some(RuleValue::WithMessage {
                        value: 1.0,
                        message: Some(ui_text!(en = "Port must be > 0", zh = "端口必须大于0"))
                    }),
                    max: Some(RuleValue::WithMessage {
                        value: 65535.0,
                        message: Some(ui_text!(en = "Port must be < 65536", zh = "端口必须小于65536"))
                    }),
                    ..Default::default()
                }),
                when: None,
            })),
            // TSAP selector
            Node::Field(Box::new(Field {
                path: "tsap.kind".into(),
                label: ui_text!(en = "TSAP Mode", zh = "TSAP 模式"),
                data_type: UiDataType::Enum {
                    items: vec![
                        EnumItem {
                            key: json!("rackSlot"),
                            label: ui_text!(en = "Rack/Slot", zh = "机架/插槽")
                        },
                        EnumItem {
                            key: json!("tsap"),
                            label: ui_text!(en = "Explicit TSAP", zh = "显式 TSAP")
                        },
                    ],
                },
                default_value: Some(json!("rackSlot")),
                order: Some(4),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::WithMessage {
                        value: true,
                        message: None
                    }),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Union(Union {
                order: Some(5),
                discriminator: "tsap.kind".into(),
                mapping: vec![
                    UnionCase {
                        case_value: json!("rackSlot"),
                        children: vec![
                            Node::Field(Box::new(Field {
                                path: "tsap.rack".into(),
                                label: ui_text!(en = "Rack", zh = "机架"),
                                data_type: UiDataType::Integer,
                                default_value: Some(json!(0)),
                                order: Some(1),
                                ui: None,
                                rules: Some(Rules {
                                    required: Some(RuleValue::WithMessage {
                                        value: true,
                                        message: Some(ui_text!(en = "Rack is required", zh = "机架是必填项"))
                                    }),
                                    min: Some(RuleValue::WithMessage {
                                        value: 0.0,
                                        message: None
                                    }),
                                     max: Some(RuleValue::WithMessage {
                                        value: 7.0,
                                        message: None
                                    }),
                                    ..Default::default()
                                }),
                                when: None,
                            })),
                            Node::Field(Box::new(Field {
                                path: "tsap.slot".into(),
                                label: ui_text!(en = "Slot", zh = "插槽"),
                                data_type: UiDataType::Integer,
                                default_value: Some(json!(1)),
                                order: Some(2),
                                ui: None,
                                rules: Some(Rules {
                                    required: Some(RuleValue::WithMessage {
                                        value: true,
                                        message: Some(ui_text!(en = "Slot is required", zh = "插槽是必填项"))
                                    }),
                                    min: Some(RuleValue::WithMessage {
                                        value: 0.0,
                                        message: None
                                    }),
                                    max: Some(RuleValue::WithMessage {
                                        value: 31.0,
                                        message: None
                                    }),
                                    ..Default::default()
                                }),
                                when: None,
                            })),
                        ],
                    },
                    UnionCase {
                        case_value: json!("tsap"),
                        children: vec![
                            Node::Field(Box::new(Field {
                                path: "tsap.src".into(),
                                label: ui_text!(en = "TSAP SRC", zh = "TSAP 源"),
                                data_type: UiDataType::Integer,
                                default_value: None,
                                order: Some(1),
                                ui: None,
                                rules: Some(Rules {
                                    required: Some(RuleValue::WithMessage {
                                        value: true,
                                        message: Some(ui_text!(en = "TSAP SRC is required", zh = "TSAP 源是必填项"))
                                    }),
                                    min: Some(RuleValue::WithMessage {
                                        value: 0.0,
                                        message: None
                                    }),
                                    max: Some(RuleValue::Value(65535.0)),
                                    ..Default::default()
                                }),
                                when: None,
                            })),
                            Node::Field(Box::new(Field {
                                path: "tsap.dst".into(),
                                label: ui_text!(en = "TSAP DST", zh = "TSAP 目标"),
                                data_type: UiDataType::Integer,
                                default_value: None,
                                order: Some(2),
                                ui: None,
                                rules: Some(Rules {
                                    required: Some(RuleValue::WithMessage {
                                        value: true,
                                        message: Some(ui_text!(en = "TSAP DST is required", zh = "TSAP 目标是必填项"))
                                    }),
                                    min: Some(RuleValue::WithMessage {
                                        value: 0.0,
                                        message: None
                                    }),
                                    max: Some(RuleValue::WithMessage {
                                        value: 65535.0,
                                        message: None
                                    }),
                                    ..Default::default()
                                }),
                                when: None,
                            })),
                        ],
                    },
                ],
            }),
            // Preferred negotiation values
            Node::Field(Box::new(Field {
                path: "preferredPduSize".into(),
                label: ui_text!(en = "Preferred PDU Size", zh = "PDU 大小"),
                data_type: UiDataType::Integer,
                default_value: Some(json!(960)),
                order: Some(6),
                ui: None,
                rules: Some(Rules {
                    min: Some(RuleValue::Value(240.0)),
                    max: Some(RuleValue::Value(8192.0)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "preferredAmqCaller".into(),
                label: ui_text!(en = "Preferred AMQ Caller", zh = "AMQ Caller"),
                data_type: UiDataType::Integer,
                default_value: Some(json!(8)),
                order: Some(7),
                ui: None,
                rules: Some(Rules {
                    min: Some(RuleValue::Value(1.0)),
                    max: Some(RuleValue::Value(255.0)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "preferredAmqCallee".into(),
                label: ui_text!(en = "Preferred AMQ Callee", zh = "AMQ Callee"),
                data_type: UiDataType::Integer,
                default_value: Some(json!(80)),
                order: Some(8),
                ui: None,
                rules: Some(Rules {
                    min: Some(RuleValue::Value(1.0)),
                    max: Some(RuleValue::Value(255.0)),
                    ..Default::default()
                }),
                when: None,
            })),
        ]
}

/// Build device-level configuration nodes for the S7 driver.
fn build_device_nodes() -> Vec<Node> {
    vec![]
}

/// Points and action parameters use the same address parser.
fn build_point_nodes() -> Vec<Node> {
    vec![Node::Field(Box::new(Field {
        path: "address".into(),
        label: ui_text!(en = "S7 Address", zh = "S7 地址"),
        data_type: UiDataType::String,
        default_value: None,
        order: Some(1),
        ui: None,
        rules: Some(Rules {
            required: Some(RuleValue::WithMessage {
                value: true,
                message: Some(ui_text!(en = "Address is required", zh = "地址是必填项")),
            }),
            pattern: Some(RuleValue::WithMessage {
                value: Address::input_pattern(),
                message: Some(ui_text!(
                    en = "Invalid S7 address or element extent",
                    zh = "S7 地址或数据范围无效"
                )),
            }),
            ..Default::default()
        }),
        when: None,
    }))]
}

#[cfg(test)]
mod import_profile_tests {
    use super::build_metadata;
    use ng_gateway_sdk::ui_schema::{
        workbook::TemplateReadLimits, FlattenEntity, ValidateRowContext,
    };
    use ng_proto_s7::address::Address;
    use serde_json::json;
    use std::{error::Error as StdError, io::Cursor};

    #[test]
    fn imported_and_native_addresses_keep_the_full_element_in_range(
    ) -> Result<(), Box<dyn StdError>> {
        let schema = build_metadata();
        for entity in [FlattenEntity::Point, FlattenEntity::Action] {
            let template = schema.build_template(entity, "en-US");
            let field = template
                .get_column("driver_config.address")
                .ok_or("missing address")?;
            for (input, valid) in [
                ("DB1.DBX8.3", true),
                ("DB1.DBX8.8", false),
                ("DB1.INT0.1", false),
                ("DB0.B0", false),
                ("DB64000.2097151.7", true),
                ("DB64001.0", false),
                (" diX12.0 ", true),
                ("v0.1", true),
                ("M+1", true),
                ("QBYTE5", true),
                ("DPW2097150", true),
                ("DPW2097151", false),
                ("C2097151", true),
                ("T2097152", false),
                ("DB1.WSTRING2096640", true),
                ("DB1.WSTRING2096641", false),
                ("DB1.DTL2097140", true),
                ("DB1.DTL2097141", false),
                ("DB01.DBX0", false),
                ("DB01.DBX0.07", true),
            ] {
                let row = json!({"driver_config":{"address":input}});
                let ctx = ValidateRowContext {
                    row_index: 0,
                    locale: "en-US",
                    values: row.as_object().ok_or("invalid test input")?,
                };
                assert_eq!(input.parse::<Address>().is_ok(), valid, "native {input}");
                assert_eq!(
                    matches!(field.validate(&ctx), Ok(Some(_))),
                    valid,
                    "template {input}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn retained_4096_point_workbook_remains_valid_with_current_s7_metadata_and_web_profile(
    ) -> Result<(), Box<dyn StdError>> {
        let limits: TemplateReadLimits =
            serde_json::from_str(include_str!("../tests/fixtures/import-profile.json"))?;
        let schemas = build_metadata();
        let parsed = schemas.parse_template(
            Cursor::new(include_bytes!("../tests/fixtures/import-point-4096.xlsx").as_slice()),
            "s7",
            FlattenEntity::Point,
            &limits,
            || Ok(()),
        )?;
        assert_eq!(parsed.metadata.locale, "en-US");
        assert_eq!(parsed.rows.len(), 4096);
        let validation = parsed.template.validate_and_normalize_rows(
            parsed.rows,
            "en-US",
            &limits,
            || Ok(()),
        )?;
        assert_eq!(validation.summary.total, 4096);
        assert_eq!(validation.summary.valid, 4096);
        assert_eq!(validation.summary.invalid, 0);
        assert_eq!(validation.error_count, 0);
        assert!(validation.errors.is_empty());
        Ok(())
    }
}
