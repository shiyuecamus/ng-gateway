use crate::types::{BcdFormat, DataBits, Dl645FunctionCode, Dl645Parity, Dl645Version, StopBits};
use ng_gateway_models::value::data_type::DataType;
use ng_gateway_sdk::{
    ui_schema::{
        DriverSchemas, EnumItem, Field, Group, Node, Operator, ParameterRole, ParameterVariant,
        RuleValue, Rules, ScaledMaximum, UiDataType, UiText, Union, UnionCase, When, WhenEffect,
    },
    ui_text,
};
use serde_json::json;

/// Build static metadata for DL/T 645 driver configuration.
///
/// This metadata describes how the UI should render forms for channel/device/
/// point/action configuration. The first version focuses on essential fields
/// only and can be expanded later without breaking binary compatibility.
pub(super) fn build_metadata() -> DriverSchemas {
    DriverSchemas {
        channel: build_channel_nodes(),
        device: build_device_nodes(),
        point: build_point_nodes(),
        action: build_action_nodes(),
        control_restriction: None,
    }
}

fn build_channel_nodes() -> Vec<Node> {
    vec![
        // Protocol version (common for all connection types)
        Node::Field(Box::new(Field {
            path: "version".into(),
            label: ui_text!(en = "Protocol Version", zh = "协议版本"),
            data_type: UiDataType::Enum {
                items: vec![
                    EnumItem {
                        key: json!(Dl645Version::V1997 as i16),
                        label: ui_text!(en = "DL/T 645-1997", zh = "DL/T 645-1997"),
                    },
                    EnumItem {
                        key: json!(Dl645Version::V2007 as i16),
                        label: ui_text!(en = "DL/T 645-2007", zh = "DL/T 645-2007"),
                    },
                ],
            },
            default_value: Some(json!(Dl645Version::V2007 as i16)),
            order: Some(1),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: Some(ui_text!(
                        en = "Protocol version is required",
                        zh = "协议版本是必填项"
                    )),
                }),
                ..Default::default()
            }),
            when: None,
        })),
        // Connection kind selector
        Node::Field(Box::new(Field {
            path: "connection.kind".into(),
            label: ui_text!(en = "Connection Type", zh = "连接方式"),
            data_type: UiDataType::Enum {
                items: vec![
                    EnumItem {
                        key: json!("serial"),
                        label: ui_text!(en = "Serial", zh = "串口"),
                    },
                    EnumItem {
                        key: json!("tcp"),
                        label: ui_text!(en = "TCP", zh = "TCP"),
                    },
                ],
            },
            default_value: Some(json!("serial")),
            order: Some(4),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::Value(true)),
                ..Default::default()
            }),
            when: None,
        })),
        // Serial / TCP specific settings
        Node::Union(Union {
            order: Some(5),
            discriminator: "connection.kind".into(),
            mapping: vec![
                // Serial case
                UnionCase {
                    case_value: json!("serial"),
                    children: vec![
                        Node::Field(Box::new(Field {
                            path: "connection.port".into(),
                            label: ui_text!(en = "Serial Port", zh = "串口"),
                            data_type: UiDataType::String,
                            default_value: None,
                            order: Some(1),
                            ui: None,
                            rules: Some(Rules {
                                required: Some(RuleValue::WithMessage {
                                    value: true,
                                    message: Some(ui_text!(
                                        en = "Serial port is required",
                                        zh = "串口是必填项"
                                    )),
                                }),
                                ..Default::default()
                            }),
                            when: None,
                        })),
                        Node::Field(Box::new(Field {
                            path: "connection.baudRate".into(),
                            label: ui_text!(en = "Baud Rate", zh = "波特率"),
                            data_type: UiDataType::Integer,
                            default_value: Some(json!(2400)),
                            order: Some(2),
                            ui: None,
                            rules: Some(Rules {
                                required: Some(RuleValue::Value(true)),
                                min: Some(RuleValue::Value(300.0)),
                                max: Some(RuleValue::Value(4_000_000.0)),
                                ..Default::default()
                            }),
                            when: None,
                        })),
                        Node::Field(Box::new(Field {
                            path: "connection.dataBits".into(),
                            label: ui_text!(en = "Data Bits", zh = "数据位"),
                            data_type: UiDataType::Enum {
                                items: vec![
                                    EnumItem {
                                        key: json!(DataBits::Five as i16),
                                        label: ui_text!(en = "5", zh = "5"),
                                    },
                                    EnumItem {
                                        key: json!(DataBits::Six as i16),
                                        label: ui_text!(en = "6", zh = "6"),
                                    },
                                    EnumItem {
                                        key: json!(DataBits::Seven as i16),
                                        label: ui_text!(en = "7", zh = "7"),
                                    },
                                    EnumItem {
                                        key: json!(DataBits::Eight as i16),
                                        label: ui_text!(en = "8", zh = "8"),
                                    },
                                ],
                            },
                            default_value: Some(json!(DataBits::Eight as i16)),
                            order: Some(3),
                            ui: None,
                            rules: Some(Rules {
                                required: Some(RuleValue::Value(true)),
                                ..Default::default()
                            }),
                            when: None,
                        })),
                        Node::Field(Box::new(Field {
                            path: "connection.stopBits".into(),
                            label: ui_text!(en = "Stop Bits", zh = "停止位"),
                            data_type: UiDataType::Enum {
                                items: vec![
                                    EnumItem {
                                        key: json!(StopBits::One as i16),
                                        label: ui_text!(en = "1", zh = "1"),
                                    },
                                    EnumItem {
                                        key: json!(StopBits::Two as i16),
                                        label: ui_text!(en = "2", zh = "2"),
                                    },
                                ],
                            },
                            default_value: Some(json!(StopBits::One as i16)),
                            order: Some(4),
                            ui: None,
                            rules: Some(Rules {
                                required: Some(RuleValue::Value(true)),
                                ..Default::default()
                            }),
                            when: None,
                        })),
                        Node::Field(Box::new(Field {
                            path: "connection.parity".into(),
                            label: ui_text!(en = "Parity", zh = "校验位"),
                            data_type: UiDataType::Enum {
                                items: vec![
                                    EnumItem {
                                        key: json!(Dl645Parity::None as i16),
                                        label: ui_text!(en = "None", zh = "无"),
                                    },
                                    EnumItem {
                                        key: json!(Dl645Parity::Odd as i16),
                                        label: ui_text!(en = "Odd", zh = "奇校验"),
                                    },
                                    EnumItem {
                                        key: json!(Dl645Parity::Even as i16),
                                        label: ui_text!(en = "Even", zh = "偶校验"),
                                    },
                                ],
                            },
                            default_value: Some(json!(Dl645Parity::Even as i16)),
                            order: Some(5),
                            ui: None,
                            rules: Some(Rules {
                                required: Some(RuleValue::Value(true)),
                                ..Default::default()
                            }),
                            when: None,
                        })),
                    ],
                },
                // TCP case
                UnionCase {
                    case_value: json!("tcp"),
                    children: vec![
                        Node::Field(Box::new(Field {
                            path: "connection.host".into(),
                            label: ui_text!(en = "TCP Host", zh = "TCP 主机"),
                            data_type: UiDataType::String,
                            default_value: None,
                            order: Some(1),
                            ui: None,
                            rules: Some(Rules {
                                required: Some(RuleValue::WithMessage {
                                    value: true,
                                    message: Some(ui_text!(
                                        en = "TCP host is required",
                                        zh = "TCP 主机是必填项"
                                    )),
                                }),
                                ..Default::default()
                            }),
                            when: None,
                        })),
                        Node::Field(Box::new(Field {
                            path: "connection.port".into(),
                            label: ui_text!(en = "TCP Port", zh = "TCP 端口"),
                            data_type: UiDataType::Integer,
                            default_value: Some(json!(5001)),
                            order: Some(2),
                            ui: None,
                            rules: Some(Rules {
                                required: Some(RuleValue::Value(true)),
                                min: Some(RuleValue::Value(1.0)),
                                max: Some(RuleValue::Value(65535.0)),
                                ..Default::default()
                            }),
                            when: None,
                        })),
                    ],
                },
            ],
        }),
        // Advanced settings
        Node::Group(Group {
            id: "advanced".into(),
            label: ui_text!(en = "Advanced Settings", zh = "高级设置"),
            description: None,
            collapsible: true,
            order: Some(6),
            children: vec![
                resource_field(
                    "maxResponseFrames",
                    ui_text!(en = "Logical Response Frames", zh = "逻辑响应帧数上限"),
                    8,
                    256,
                ),
                resource_field(
                    "maxResponseBytes",
                    ui_text!(en = "Logical Value Bytes", zh = "逻辑响应字节上限"),
                    1600,
                    51200,
                ),
                resource_field(
                    "maxNoiseBytes",
                    ui_text!(en = "Discarded Noise Bytes", zh = "累计噪声字节上限"),
                    1024,
                    65536,
                ),
                resource_field(
                    "maxPendingRequests",
                    ui_text!(en = "Pending Bus Requests", zh = "总线等待请求数上限"),
                    32,
                    1024,
                ),
                Node::Field(Box::new(Field {
                    path: "wakeupPreamble".into(),
                    label: ui_text!(en = "Wakeup Preamble", zh = "前置唤醒码"),
                    data_type: UiDataType::Any,
                    default_value: Some(json!([0xFE, 0xFE, 0xFE, 0xFE])),
                    order: Some(5),
                    ui: None,
                    rules: None,
                    when: None,
                })),
            ],
        }),
    ]
}

fn build_device_nodes() -> Vec<Node> {
    vec![
        Node::Field(Box::new(Field {
            path: "address".into(),
            label: ui_text!(en = "Meter Address", zh = "电表地址"),
            data_type: UiDataType::String,
            default_value: None,
            order: Some(1),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: Some(ui_text!(
                        en = "Meter address is required",
                        zh = "电表地址是必填项"
                    )),
                }),
                pattern: Some(RuleValue::WithMessage {
                    value: "^[0-9]{12}$".to_string(),
                    message: Some(ui_text!(
                        en = "Meter address must be 12 digits",
                        zh = "电表地址必须为 12 位数字"
                    )),
                }),
                ..Default::default()
            }),
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "password".into(),
            label: ui_text!(en = "Password", zh = "密码"),
            data_type: UiDataType::String,
            default_value: None,
            order: Some(2),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: Some(ui_text!(en = "Password is required", zh = "密码是必填项")),
                }),
                pattern: Some(RuleValue::WithMessage {
                    value: "^0[0-9][0-9A-Fa-f]{6}$".to_string(),
                    message: Some(ui_text!(
                        en = "Password requires PA/P0/P1/P2 in transmission order with PA 00–09",
                        zh = "密码须按PA/P0/P1/P2传输顺序填写8位十六进制数字，PA 仅限 00–09"
                    )),
                }),
                ..Default::default()
            }),
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "operatorCode".into(),
            label: ui_text!(en = "Operator Code", zh = "操作员代码"),
            data_type: UiDataType::String,
            default_value: Some(json!("00000000")),
            order: Some(3),
            ui: None,
            rules: Some(Rules {
                pattern: Some(RuleValue::WithMessage {
                    value: "^[0-9A-Fa-f]{8}$".to_string(),
                    message: Some(ui_text!(
                        en = "Operator code requires C0/C1/C2/C3 as eight hex digits",
                        zh = "操作员代码须按C0/C1/C2/C3顺序填写8位十六进制数字"
                    )),
                }),
                ..Default::default()
            }),
            when: None,
        })),
    ]
}

fn build_point_nodes() -> Vec<Node> {
    data_fields(false)
}

fn build_action_nodes() -> Vec<Node> {
    let mut fields = vec![Node::Field(Box::new(Field {
        path: "functionCode".into(),
        label: ui_text!(en = "Function Code", zh = "功能码"),
        data_type: UiDataType::Enum {
            items: vec![
                EnumItem {
                    key: json!(Dl645FunctionCode::WriteData as i16),
                    label: ui_text!(en = "Write Data", zh = "写数据"),
                },
                EnumItem {
                    key: json!(Dl645FunctionCode::Freeze as i16),
                    label: ui_text!(en = "Freeze", zh = "冻结"),
                },
                EnumItem {
                    key: json!(Dl645FunctionCode::ClearMaxDemand as i16),
                    label: ui_text!(en = "Clear Max Demand", zh = "最大需量清零"),
                },
                EnumItem {
                    key: json!(Dl645FunctionCode::ClearMeter as i16),
                    label: ui_text!(en = "Clear Meter", zh = "电表清零"),
                },
                EnumItem {
                    key: json!(Dl645FunctionCode::ClearEvents as i16),
                    label: ui_text!(en = "Clear Events", zh = "事件清零"),
                },
            ],
        },
        default_value: None,
        order: Some(1),
        ui: None,
        rules: Some(Rules {
            parameter_variants: Some(
                [
                    Dl645FunctionCode::WriteData,
                    Dl645FunctionCode::Freeze,
                    Dl645FunctionCode::ClearMaxDemand,
                    Dl645FunctionCode::ClearMeter,
                    Dl645FunctionCode::ClearEvents,
                ]
                .into_iter()
                .map(|function| ParameterVariant {
                    key: function as u8,
                    data_types: (DataType::Boolean as i16..=DataType::Int128 as i16)
                        .filter_map(|n| DataType::try_from(n).ok())
                        .filter(|ty| function.accepts(*ty))
                        .collect(),
                    role: if function == Dl645FunctionCode::WriteData {
                        ParameterRole::Value
                    } else {
                        ParameterRole::Literal
                    },
                })
                .collect(),
            ),
            required: Some(RuleValue::Value(true)),
            ..Default::default()
        }),
        when: None,
    }))];
    fields.extend(data_fields(true));
    fields
}

/// Only the data sheets can supply physical write fields, for both points and actions.
fn data_fields(action: bool) -> Vec<Node> {
    let when = action.then(|| {
        vec![When {
            target: "functionCode".into(),
            operator: Operator::Eq,
            value: json!(Dl645FunctionCode::WriteData as i16),
            effect: WhenEffect::If,
        }]
    });
    let mut numeric = when.clone().unwrap_or_default();
    let kinds = (DataType::Boolean as i16..=DataType::Int128 as i16)
        .filter_map(|code| DataType::try_from(code).ok())
        .filter(DataType::is_numeric)
        .collect::<Vec<_>>();
    numeric.push(When {
        target: if action {
            "param_data_type"
        } else {
            "data_type"
        }
        .into(),
        operator: Operator::In,
        value: json!(kinds),
        effect: WhenEffect::If,
    });
    let required = Some(RuleValue::Value(true));
    let position = i32::from(action);
    vec![
        Node::Field(Box::new(Field {
            path: "di".into(),
            label: ui_text!(en = "Data Identifier (DI)", zh = "数据标识 DI"),
            data_type: UiDataType::String,
            default_value: None,
            order: Some(position + 1),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: Some(ui_text!(en = "DI is required", zh = "DI 是必填项")),
                }),
                pattern: Some(RuleValue::WithMessage {
                    value: "^(?:[0-9A-Fa-f]{4}|[0-9A-Fa-f]{8})$".to_string(),
                    message: Some(ui_text!(
                        en = "DI must be 4 or 8 hex characters",
                        zh = "DI 必须为 4 或 8 位十六进制数"
                    )),
                }),
                ..Default::default()
            }),
            when: when.clone(),
        })),
        Node::Field(Box::new(Field {
            path: "bcdBytes".into(),
            label: ui_text!(en = "Numeric BCD width (bytes)", zh = "数值 BCD 字节宽度"),
            data_type: UiDataType::Integer,
            default_value: None,
            order: Some(position + 2),
            ui: None,
            rules: Some(Rules {
                required: required.clone(),
                min: Some(RuleValue::Value(1.0)),
                max: Some(RuleValue::Value(f64::from(BcdFormat::MAX_BYTES))),
                ..Default::default()
            }),
            when: Some(numeric.clone()),
        })),
        Node::Field(Box::new(Field {
            path: "decimals".into(),
            label: ui_text!(en = "Numeric BCD decimal places", zh = "数值 BCD 小数位"),
            data_type: UiDataType::Integer,
            default_value: None,
            order: Some(position + 3),
            ui: None,
            rules: Some(Rules {
                required: required.clone(),
                scaled_maximum: Some(ScaledMaximum {
                    field: "bcdBytes".into(),
                    multiplier: BcdFormat::DIGITS_PER_BYTE,
                }),
                min: Some(RuleValue::Value(0.0)),
                max: Some(RuleValue::Value(f64::from(
                    BcdFormat::MAX_BYTES * BcdFormat::DIGITS_PER_BYTE,
                ))),
                ..Default::default()
            }),
            when: Some(numeric.clone()),
        })),
        Node::Field(Box::new(Field {
            path: "bcdSigned".into(),
            label: ui_text!(en = "Numeric BCD sign bit", zh = "数值 BCD 最高位含符号"),
            data_type: UiDataType::Enum {
                items: vec![
                    EnumItem {
                        key: json!(false),
                        label: ui_text!(en = "Unsigned", zh = "无符号"),
                    },
                    EnumItem {
                        key: json!(true),
                        label: ui_text!(en = "Signed", zh = "有符号"),
                    },
                ],
            },
            default_value: None,
            order: Some(position + 4),
            ui: None,
            rules: Some(Rules {
                required: required.clone(),
                ..Default::default()
            }),
            when: Some(numeric.clone()),
        })),
        Node::Field(Box::new(Field {
            path: "bcdUnit".into(),
            label: ui_text!(
                en = "Native BCD unit (1 for dimensionless)",
                zh = "数值 BCD 原生单位（无量纲填 1）"
            ),
            data_type: UiDataType::String,
            default_value: None,
            order: Some(position + 5),
            ui: None,
            rules: Some(Rules {
                required,
                unit_limit: Some(BcdFormat::UNIT),
                ..Default::default()
            }),
            when: Some(numeric),
        })),
    ]
}

fn resource_field(path: &str, label: UiText, default: usize, maximum: usize) -> Node {
    Node::Field(Box::new(Field {
        path: path.into(),
        label,
        data_type: UiDataType::Integer,
        default_value: Some(json!(default)),
        order: None,
        ui: None,
        rules: Some(Rules {
            min: Some(RuleValue::Value(1.0)),
            max: Some(RuleValue::Value(maximum as f64)),
            ..Default::default()
        }),
        when: None,
    }))
}
