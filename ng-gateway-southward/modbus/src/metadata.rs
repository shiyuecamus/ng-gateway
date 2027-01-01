use ng_gateway_sdk::{
    ui_schema::{
        DriverSchemas, EnumItem, Field, Node, RuleValue, Rules, UiDataType, UiProps, Union,
        UnionCase,
    },
    ui_text,
};
use ng_gateway_southward_transport::tcp::Endpoint;
use serde_json::json;

use crate::types::{DataBits, Endianness, ModbusFunctionCode, Parity, StopBits};

/// Build static metadata once to be embedded as JSON for the gateway UI/config.
pub(super) fn build_metadata() -> DriverSchemas {
    DriverSchemas {
        channel: build_channel_nodes(),
        device: build_device_nodes(),
        point: build_point_nodes(),
        action: build_action_nodes(),
        control_restriction: None,
    }
}

/// Build channel-level configuration nodes for the Modbus driver.
fn build_channel_nodes() -> Vec<Node> {
    vec![
            Node::Field(Box::new(Field {
                path: "connection.kind".into(), // write a parallel kind for UI discrimination
                label: ui_text!(en = "Connection Type", zh = "连接方式"),
                data_type: UiDataType::Enum {
                    items: vec![
                        EnumItem {
                            key: json!("tcp"),
                            label: ui_text!(en = "TCP", zh = "TCP"),
                        },
                        EnumItem {
                            key: json!("rtu"),
                            label: ui_text!(en = "RTU", zh = "RTU"),
                        },
                    ],
                },
                default_value: Some(json!("tcp")),
                order: Some(1),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::WithMessage {
                        value: true,
                        message: Some(ui_text!(
                            en = "Connection Type is required",
                            zh = "连接方式是必填项"
                        )),
                    }),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Union(Union {
                order: Some(2),
                discriminator: "connection.kind".into(),
                mapping: vec![
                    UnionCase {
                        case_value: json!("tcp"),
                        children: vec![
                            Node::Field(Box::new(Field {
                                path: "connection.host".into(),
                                label: ui_text!(en = "Host", zh = "主机"),
                                data_type: UiDataType::String,
                                default_value: None,
                                order: Some(1),
                                ui: Some(UiProps {
                                    help: Some(ui_text!(
                                        en = "IPv4, IPv6 with optional brackets/zone, or an ASCII hostname with an optional final root dot. Address syntax is checked before configuration is applied.",
                                        zh = "支持 IPv4、IPv6（可含方括号或作用域）及 ASCII 主机名（可带末尾根点）。地址语法会在配置应用前校验。"
                                    )),
                                    ..Default::default()
                                }),
                                rules: Some(Rules {
                                    required: Some(RuleValue::WithMessage {
                                        value: true,
                                        message: Some(ui_text!(en = "Host is required", zh = "主机是必填项")),
                                    }),
                                    min_length: Some(RuleValue::Value(1)),
                                    max_length: Some(RuleValue::WithMessage {
                                        value: Endpoint::MAX_HOST_BYTES as u32,
                                        message: Some(ui_text!(
                                            en = "Host must contain at most 254 ASCII characters",
                                            zh = "主机地址最多 254 个 ASCII 字符"
                                        )),
                                    }),
                                    // Client prefilters storage/characters; the server owns exact endpoint syntax.
                                    pattern: Some(RuleValue::WithMessage {
                                        value: r"^[A-Za-z0-9.:%_\[\]-]+$".to_string(),
                                        message: Some(ui_text!(
                                            en = "Use ASCII IPv4/IPv6 or hostname characters; enter the port separately",
                                            zh = "请输入 ASCII IP/主机名字符，端口请单独填写"
                                        )),
                                    }),
                                    ..Default::default()
                                }),
                                when: None,
                            })),
                            Node::Field(Box::new(Field {
                                path: "connection.port".into(),
                                label: ui_text!(en = "Port", zh = "端口"),
                                data_type: UiDataType::Integer,
                                rules: Some(Rules {
                                    required: Some(RuleValue::WithMessage {
                                        value: true,
                                        message: Some(ui_text!(
                                            en = "Port is required",
                                            zh = "端口是必填项"
                                        )),
                                    }),
                                    min: Some(RuleValue::WithMessage {
                                        value: 1.0,
                                        message: Some(ui_text!(
                                            en = "Port must be greater than 0",
                                            zh = "端口必须大于0"
                                        )),
                                    }),
                                    max: Some(RuleValue::WithMessage {
                                        value: 65535.0,
                                        message: Some(ui_text!(
                                            en = "Port must be less than 65536",
                                            zh = "端口必须小于65536"
                                        )),
                                    }),
                                    ..Default::default()
                                }),
                                default_value: Some(json!(502)),
                                order: Some(1),
                                ui: None,
                                when: None,
                            })),
                        ],
                    },
                    UnionCase {
                        case_value: json!("rtu"),
                        children: vec![
                            Node::Field(Box::new(Field {
                                path: "connection.port".into(),
                                label: ui_text!(en = "Serial Port", zh = "串口"),
                                data_type: UiDataType::String,
                                default_value: None,
                                order: Some(2),
                                ui: None,
                                rules: Some(Rules {
                                    required: Some(RuleValue::WithMessage {
                                        value: true,
                                        message: Some(ui_text!(
                                            en = "Serial Port is required",
                                            zh = "串口是必填项"
                                        )),
                                    }),
                                    min_length: Some(RuleValue::Value(1)),
                                    pattern: Some(RuleValue::WithMessage {
                                        value: r"^[^\x00]+$".into(),
                                        message: Some(ui_text!(en = "Serial port must not contain NUL characters", zh = "串口名称不能包含 NUL 字符")),
                                    }),
                                    ..Default::default()
                                }),
                                when: None,
                            })),
                            Node::Field(Box::new(Field {
                                path: "connection.baudRate".into(),
                                label: ui_text!(en = "Baud Rate", zh = "波特率"),
                                data_type: UiDataType::Integer,
                                default_value: Some(json!(9600)),
                                order: Some(3),
                                ui: None,
                                rules: Some(Rules {
                                    required: Some(RuleValue::WithMessage {
                                        value: true,
                                        message: Some(ui_text!(
                                            en = "Baud Rate is required",
                                            zh = "波特率是必填项"
                                        )),
                                    }),
                                    min: Some(RuleValue::WithMessage {
                                        value: 300.0,
                                        message: Some(ui_text!(
                                            en = "Baud Rate must be greater than 300",
                                            zh = "波特率必须大于300"
                                        )),
                                    }),
                                    max: Some(RuleValue::WithMessage {
                                        value: 4_000_000.0,
                                        message: Some(ui_text!(
                                            en = "Baud Rate must be less than 4000000",
                                            zh = "波特率必须小于4000000"
                                        )),
                                    }),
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
                                            key: json!(DataBits::Eight as u8),
                                            label: ui_text!(en = "8", zh = "8"),
                                        },
                                    ],
                                },
                                default_value: Some(json!(DataBits::Eight as u8)),
                                order: Some(4),
                                ui: None,
                                rules: Some(Rules {
                                    required: Some(RuleValue::WithMessage {
                                        value: true,
                                        message: Some(ui_text!(
                                            en = "Data Bits is required",
                                            zh = "数据位是必填项"
                                        )),
                                    }),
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
                                            key: json!(StopBits::One as u8),
                                            label: ui_text!(en = "1", zh = "1"),
                                        },
                                        EnumItem {
                                            key: json!(StopBits::Two as u8),
                                            label: ui_text!(en = "2", zh = "2"),
                                        },
                                    ],
                                },
                                default_value: Some(json!(StopBits::One as u8)),
                                order: Some(5),
                                ui: None,
                                rules: Some(Rules {
                                    required: Some(RuleValue::WithMessage {
                                        value: true,
                                        message: Some(ui_text!(
                                            en = "Stop Bits is required",
                                            zh = "停止位是必填项"
                                        )),
                                    }),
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
                                            key: json!(Parity::None as u8),
                                            label: ui_text!(en = "None", zh = "无"),
                                        },
                                        EnumItem {
                                            key: json!(Parity::Odd as u8),
                                            label: ui_text!(en = "Odd", zh = "奇校验"),
                                        },
                                        EnumItem {
                                            key: json!(Parity::Even as u8),
                                            label: ui_text!(en = "Even", zh = "偶校验"),
                                        },
                                    ],
                                },
                                default_value: Some(json!(Parity::Even as u8)),
                                order: Some(6),
                                ui: None,
                                rules: Some(Rules {
                                    required: Some(RuleValue::WithMessage {
                                        value: true,
                                        message: Some(ui_text!(
                                            en = "Parity is required",
                                            zh = "校验位是必填项"
                                        )),
                                    }),
                                    ..Default::default()
                                }),
                                when: None,
                            })),
                        ],
                    },
                ],
            }),
            Node::Field(Box::new(Field {
                path: "byteOrder".into(),
                label: ui_text!(en = "Byte Order", zh = "字节序"),
                data_type: UiDataType::Enum {
                    items: vec![
                        EnumItem {
                            key: json!(Endianness::BigEndian as u8),
                            label: ui_text!(en = "Big Endian", zh = "大端序"),
                        },
                        EnumItem {
                            key: json!(Endianness::LittleEndian as u8),
                            label: ui_text!(en = "Little Endian", zh = "小端序"),
                        },
                    ],
                },
                default_value: Some(json!(Endianness::BigEndian as u8)),
                order: Some(6),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::WithMessage {
                        value: true,
                        message: Some(ui_text!(
                            en = "Byte Order is required",
                            zh = "字节序是必填项"
                        )),
                    }),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "wordOrder".into(),
                label: ui_text!(en = "Word Order", zh = "字节序"),
                data_type: UiDataType::Enum {
                    items: vec![
                        EnumItem {
                            key: json!(Endianness::BigEndian as u8),
                            label: ui_text!(en = "Big Endian", zh = "大端序"),
                        },
                        EnumItem {
                            key: json!(Endianness::LittleEndian as u8),
                            label: ui_text!(en = "Little Endian", zh = "小端序"),
                        },
                    ],
                },
                default_value: Some(json!(Endianness::BigEndian as u8)),
                order: Some(7),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::WithMessage {
                        value: true,
                        message: Some(ui_text!(
                            en = "Word Order is required",
                            zh = "字节序是必填项"
                        )),
                    }),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "maxBatchRegisters".into(),
                label: ui_text!(en = "Max Registers Batch", zh = "最大寄存器批量"),
                data_type: UiDataType::Integer,
                default_value: Some(json!(120)),
                order: Some(8),
                ui: None,
                rules: Some(Rules {
                    min: Some(RuleValue::WithMessage {
                        value: 1.0,
                        message: Some(ui_text!(
                            en = "Register batch size must be greater than 0",
                            zh = "寄存器批量必须大于0"
                        )),
                    }),
                    max: Some(RuleValue::WithMessage {
                        value: 125.0,
                        message: Some(ui_text!(
                            en = "Register batch size must be less than or equal to 125",
                            zh = "寄存器批量必须小于等于125"
                        )),
                    }),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "maxGapRegisters".into(),
                label: ui_text!(en = "Max Registers Gap", zh = "最大寄存器间隙"),
                data_type: UiDataType::Integer,
                default_value: Some(json!(8)),
                order: Some(9),
                ui: None,
                rules: Some(Rules {
                    min: Some(RuleValue::WithMessage {
                        value: 0.0,
                        message: Some(ui_text!(
                            en = "Unbound register gap must be nonnegative",
                            zh = "未绑定寄存器间隙必须大于等于0"
                        )),
                    }),
                    max: Some(RuleValue::WithMessage {
                        value: 2000.0,
                        message: Some(ui_text!(
                            en = "Register merge gap must be less than 2000",
                            zh = "寄存器合并间隙必须小于2000"
                        )),
                    }),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "maxBatchBits".into(),
                label: ui_text!(en = "Max Bits Batch", zh = "最大位批量"),
                data_type: UiDataType::Integer,
                default_value: Some(json!(2000)),
                order: Some(10),
                ui: None,
                rules: Some(Rules {
                    min: Some(RuleValue::WithMessage {
                        value: 1.0,
                        message: Some(ui_text!(
                            en = "Bit batch size must be greater than 0",
                            zh = "位批量必须大于0"
                        )),
                    }),
                    max: Some(RuleValue::WithMessage {
                        value: 2000.0,
                        message: Some(ui_text!(
                            en = "Bit batch size must be less than or equal to 2000",
                            zh = "位批量必须小于等于2000"
                        )),
                    }),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "maxGapBits".into(),
                label: ui_text!(en = "Max Bits Gap", zh = "最大位间隙"),
                data_type: UiDataType::Integer,
                default_value: Some(json!(500)),
                order: Some(11),
                ui: None,
                rules: Some(Rules {
                    min: Some(RuleValue::WithMessage {
                        value: 0.0,
                        message: Some(ui_text!(
                            en = "Unbound bit gap must be nonnegative",
                            zh = "未绑定 bit 间隙必须大于等于0"
                        )),
                    }),
                    max: Some(RuleValue::WithMessage {
                        value: 2000.0,
                        message: Some(ui_text!(
                            en = "Bit merge gap must be less than 2000",
                            zh = "位合并间隙必须小于2000"
                        )),
                    }),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "maxPlanningInputs".into(), label: ui_text!(en = "Maximum Original Fields", zh = "最大原始字段数"),
                data_type: UiDataType::Integer, default_value: Some(json!(4096)),
                order: Some(12), ui: None,
                rules: Some(Rules { min: Some(RuleValue::Value(1.0)), ..Default::default() }), when: None,
            })),
            Node::Field(Box::new(Field {
                path: "maxPlanningReferences".into(), label: ui_text!(en = "Maximum PDU Field References", zh = "最大 PDU 字段引用数"),
                data_type: UiDataType::Integer, default_value: Some(json!(65536)),
                order: Some(13), ui: None,
                rules: Some(Rules { min: Some(RuleValue::Value(1.0)), ..Default::default() }), when: None,
            })),
            Node::Field(Box::new(Field {
                path: "maxCollectionBytes".into(), label: ui_text!(en = "Maximum Native Value Bytes", zh = "最大原始值字节数"),
                data_type: UiDataType::Integer, default_value: Some(json!(16777216)),
                order: Some(14), ui: None,
                rules: Some(Rules { min: Some(RuleValue::Value(1.0)), ..Default::default() }), when: None,
            })),
            Node::Field(Box::new(Field {
                path: "maxPendingOperations".into(), label: ui_text!(en = "Maximum Active And Waiting Operations", zh = "最大运行及等待操作数"),
                data_type: UiDataType::Integer, default_value: Some(json!(32)),
                order: Some(15), ui: None,
                rules: Some(Rules { min: Some(RuleValue::Value(1.0)), ..Default::default() }), when: None,
            })),
            Node::Field(Box::new(Field {
                path: "maxPendingBytes".into(), label: ui_text!(en = "Maximum Pending Native Bytes", zh = "最大等待及运行原始字节数"),
                data_type: UiDataType::Integer, default_value: Some(json!(33554432)),
                order: Some(16), ui: None,
                rules: Some(Rules { min: Some(RuleValue::Value(260.0)), ..Default::default() }), when: None,
            })),
        ]
}

/// Build device-level configuration nodes for the Modbus driver.
fn build_device_nodes() -> Vec<Node> {
    vec![Node::Field(Box::new(Field {
        path: "slaveId".into(),
        label: ui_text!(en = "Slave ID", zh = "从站ID"),
        data_type: UiDataType::Integer,
        default_value: None,
        order: Some(1),
        ui: None,
        rules: Some(Rules {
            required: Some(RuleValue::WithMessage {
                value: true,
                message: Some(ui_text!(en = "Slave ID is required", zh = "从站ID是必填项")),
            }),
            min: Some(RuleValue::WithMessage {
                value: 1.0,
                message: Some(ui_text!(
                    en = "Unit ID must be at least 1",
                    zh = "Unit ID 必须大于等于1"
                )),
            }),
            max: Some(RuleValue::WithMessage {
                value: 255.0,
                message: Some(ui_text!(
                    en = "TCP Unit ID is at most 255; RTU is at most 247",
                    zh = "TCP Unit ID 最大255；RTU 最大247"
                )),
            }),
            ..Default::default()
        }),
        when: None,
    }))]
}

/// Build point-level configuration nodes for the Modbus driver.
fn build_point_nodes() -> Vec<Node> {
    vec![
        Node::Field(Box::new(Field {
            path: "functionCode".into(),
            label: ui_text!(en = "Function Code", zh = "功能码"),
            data_type: UiDataType::Enum {
                items: vec![
                    EnumItem {
                        key: json!(ModbusFunctionCode::ReadCoils as u8),
                        label: ui_text!(en = "Read Coils", zh = "读线圈"),
                    },
                    EnumItem {
                        key: json!(ModbusFunctionCode::ReadDiscreteInputs as u8),
                        label: ui_text!(en = "Read Discrete Inputs", zh = "读离散输入"),
                    },
                    EnumItem {
                        key: json!(ModbusFunctionCode::ReadHoldingRegisters as u8),
                        label: ui_text!(en = "Read Holding Registers", zh = "读保持寄存器"),
                    },
                    EnumItem {
                        key: json!(ModbusFunctionCode::ReadInputRegisters as u8),
                        label: ui_text!(en = "Read Input Registers", zh = "读输入寄存器"),
                    },
                ],
            },
            default_value: None,
            order: Some(1),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: Some(ui_text!(
                        en = "Function Code is required",
                        zh = "功能码是必填项"
                    )),
                }),
                ..Default::default()
            }),
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "address".into(),
            label: ui_text!(en = "Address", zh = "地址"),
            data_type: UiDataType::Integer,
            default_value: None,
            order: Some(2),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: Some(ui_text!(en = "Address is required", zh = "地址是必填项")),
                }),
                min: Some(RuleValue::WithMessage {
                    value: 0.0,
                    message: Some(ui_text!(
                        en = "Address must be greater than 0",
                        zh = "地址必须大于0"
                    )),
                }),
                max: Some(RuleValue::WithMessage {
                    value: 65535.0,
                    message: Some(ui_text!(
                        en = "Address must be less than 65536",
                        zh = "地址必须小于65536"
                    )),
                }),
                ..Default::default()
            }),
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "quantity".into(),
            label: ui_text!(en = "Quantity", zh = "数量"),
            data_type: UiDataType::Integer,
            default_value: Some(json!(1)),
            order: Some(3),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: Some(ui_text!(en = "Quantity is required", zh = "数量是必填项")),
                }),
                min: Some(RuleValue::WithMessage {
                    value: 1.0,
                    message: Some(ui_text!(
                        en = "Quantity must be at least 1",
                        zh = "数量必须大于等于1"
                    )),
                }),
                max: Some(RuleValue::WithMessage {
                    value: 65535.0,
                    message: Some(ui_text!(
                        en = "Original field quantity must be at most 65535",
                        zh = "原始字段数量必须小于等于65535"
                    )),
                }),
                ..Default::default()
            }),
            when: None,
        })),
    ]
}

/// Build action-level configuration nodes for the Modbus driver.
fn build_action_nodes() -> Vec<Node> {
    vec![
        Node::Field(Box::new(Field {
            path: "functionCode".into(),
            label: ui_text!(en = "Function Code", zh = "功能码"),
            data_type: UiDataType::Enum {
                items: vec![
                    EnumItem {
                        key: json!(ModbusFunctionCode::WriteSingleCoil as u8),
                        label: ui_text!(en = "Write Single Coil", zh = "写单个线圈"),
                    },
                    EnumItem {
                        key: json!(ModbusFunctionCode::WriteSingleRegister as u8),
                        label: ui_text!(en = "Write Single Register", zh = "写单个寄存器"),
                    },
                    EnumItem {
                        key: json!(ModbusFunctionCode::WriteMultipleCoils as u8),
                        label: ui_text!(en = "Write Multiple Coils", zh = "写多个线圈"),
                    },
                    EnumItem {
                        key: json!(ModbusFunctionCode::WriteMultipleRegisters as u8),
                        label: ui_text!(en = "Write Multiple Registers", zh = "写多个寄存器"),
                    },
                ],
            },
            default_value: None,
            order: Some(1),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: Some(ui_text!(
                        en = "Function Code is required",
                        zh = "功能码是必填项"
                    )),
                }),
                ..Default::default()
            }),
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "address".into(),
            label: ui_text!(en = "Address", zh = "地址"),
            data_type: UiDataType::Integer,
            default_value: None,
            order: Some(2),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: Some(ui_text!(en = "Address is required", zh = "地址是必填项")),
                }),
                min: Some(RuleValue::WithMessage {
                    value: 0.0,
                    message: Some(ui_text!(
                        en = "Address must be greater than 0",
                        zh = "地址必须大于0"
                    )),
                }),
                max: Some(RuleValue::WithMessage {
                    value: 65535.0,
                    message: Some(ui_text!(
                        en = "Address must be less than 65536",
                        zh = "地址必须小于65536"
                    )),
                }),
                ..Default::default()
            }),
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "quantity".into(),
            label: ui_text!(en = "Quantity", zh = "数量"),
            data_type: UiDataType::Integer,
            default_value: Some(json!(1)),
            order: Some(3),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: Some(ui_text!(en = "Quantity is required", zh = "数量是必填项")),
                }),
                min: Some(RuleValue::WithMessage {
                    value: 1.0,
                    message: Some(ui_text!(
                        en = "Quantity must be greater than 1",
                        zh = "数量必须大于1"
                    )),
                }),
                max: Some(RuleValue::WithMessage {
                    value: 125.0,
                    message: Some(ui_text!(
                        en = "Quantity must be less than 125",
                        zh = "数量必须小于125"
                    )),
                }),
                ..Default::default()
            }),
            when: None,
        })),
    ]
}
