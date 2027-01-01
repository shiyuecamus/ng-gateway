//! Explicit supported engineering fields; the converter remains authoritative.
use crate::config::Limits;
#[cfg(test)]
#[path = "../../tests/unit/metadata/import.rs"]
mod import_tests;

use ng_gateway_sdk::{
    ui_schema::{
        ControlRestriction, DriverSchemas, EnumItem, Field, Node, Operator, RuleValue, Rules,
        UiDataType, UiProps, UiText, Union, UnionCase, When, WhenEffect,
    },
    ui_text,
};
use serde_json::json;
pub(super) fn build_metadata() -> DriverSchemas {
    let field = |path: &str, label: UiText, data_type: UiDataType, default_value| {
        Node::Field(Box::new(Field {
            path: path.into(),
            label,
            data_type,
            default_value,
            order: None,
            ui: None,
            rules: matches!(
                path,
                "transport.kind" | "transport.host" | "transport.port" | "transport.security"
            )
            .then(|| Rules {
                required: Some(RuleValue::Value(true)),
                ..Rules::default()
            }),
            when: None,
        }))
    };
    let mms = vec![
        field(
            "reportSources",
            ui_text!(en = "Engineered RCB sources", zh = "工程化报告来源"),
            UiDataType::Any,
            Some(json!([])),
        ),
        field(
            "transport.kind",
            ui_text!(en = "MMS transport security", zh = "MMS 传输安全"),
            UiDataType::Enum {
                items: vec![
                    EnumItem {
                        key: json!("tcp"),
                        label: ui_text!(en = "Plain TCP", zh = "明文 TCP"),
                    },
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    EnumItem {
                        key: json!("tls"),
                        label: ui_text!(en = "Mutual TLS", zh = "双向 TLS"),
                    },
                ],
            },
            None,
        ),
        field(
            "transport.host",
            ui_text!(
                en = "IP address (IPv4/IPv6; no DNS)",
                zh = "IP 地址（IPv4/IPv6，不支持域名）"
            ),
            UiDataType::String,
            None,
        ),
        field(
            "transport.port",
            ui_text!(en = "Port", zh = "端口"),
            UiDataType::Integer,
            None,
        ),
        Node::Union(Union {
            order: None,
            discriminator: "transport.kind".into(),
            mapping: vec![
                UnionCase {
                    case_value: json!("tcp"),
                    children: Vec::new(),
                },
                UnionCase {
                    case_value: json!("tls"),
                    children: vec![field(
                        "transport.security",
                        ui_text!(
                            en = "Independent TLS identity and trust material references",
                            zh = "独立 TLS 身份及信任材料引用"
                        ),
                        UiDataType::Any,
                        None,
                    )],
                },
            ],
        }),
        field(
            "association",
            ui_text!(en = "Selectors and AP titles", zh = "连接选择子和应用标题"),
            UiDataType::Any,
            Some(json!({})),
        ),
        field(
            "limits",
            ui_text!(en = "Resource limits", zh = "资源限额"),
            UiDataType::Any,
            Some(json!(Limits::default())),
        ),
    ];
    let mut protocol = field(
        "protocol",
        ui_text!(en = "Southward protocol", zh = "南向协议"),
        UiDataType::Enum {
            items: vec![
                EnumItem {
                    key: json!("mms"),
                    label: ui_text!(en = "MMS", zh = "MMS"),
                },
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                EnumItem {
                    key: json!("goose"),
                    label: ui_text!(en = "Ethernet GOOSE subscription", zh = "以太网 GOOSE 订阅"),
                },
            ],
        },
        None,
    );
    if let Node::Field(protocol) = &mut protocol {
        protocol.rules = Some(Rules {
            required: Some(RuleValue::Value(true)),
            ..Rules::default()
        });
    }
    let channel = vec![
        protocol,
        Node::Union(Union {
            order: None,
            discriminator: "protocol".into(),
            mapping: vec![
                UnionCase {
                    case_value: json!("mms"),
                    children: mms,
                },
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                UnionCase {
                    case_value: json!("goose"),
                    children: vec![
                        field(
                            "capture",
                            ui_text!(
                                en = "Named Ethernet interface and bounded capture policy",
                                zh = "以太网接口与捕获策略"
                            ),
                            UiDataType::Any,
                            None,
                        ),
                        field(
                            "sources",
                            ui_text!(
                                en = "Immutable source, namespace and traffic-domain selections",
                                zh = "原件来源、命名空间与流量域"
                            ),
                            UiDataType::Any,
                            None,
                        ),
                        field(
                            "limits",
                            ui_text!(
                                en = "Complete source and runtime resource limits",
                                zh = "完整来源与运行资源限额"
                            ),
                            UiDataType::Any,
                            None,
                        ),
                        field(
                            "initializationTimeoutMs",
                            ui_text!(
                                en = "Complete live-source initialization deadline (ms)",
                                zh = "全部来源初始化期限（毫秒）"
                            ),
                            UiDataType::Integer,
                            None,
                        ),
                        field(
                            "shutdownTimeoutMs",
                            ui_text!(
                                en = "Owned shutdown deadline (ms)",
                                zh = "资源退出期限（毫秒）"
                            ),
                            UiDataType::Integer,
                            None,
                        ),
                        field(
                            "healthIntervalMs",
                            ui_text!(
                                en = "Physical interface health interval (ms)",
                                zh = "物理接口检查间隔（毫秒）"
                            ),
                            UiDataType::Integer,
                            None,
                        ),
                    ],
                },
            ],
        }),
    ];
    let mut purpose = field(
        "kind",
        ui_text!(en = "IEC point purpose", zh = "IEC 点位用途"),
        UiDataType::Enum {
            items: vec![
                EnumItem {
                    key: json!("read"),
                    label: ui_text!(en = "Read observation", zh = "采集观测"),
                },
                EnumItem {
                    key: json!("readWrite"),
                    label: ui_text!(en = "Read and set a parameter", zh = "读取与参数设定"),
                },
                EnumItem {
                    key: json!("parameterWrite"),
                    label: ui_text!(en = "Parameter Write", zh = "参数写入"),
                },
                EnumItem {
                    key: json!("control"),
                    label: ui_text!(en = "CO control", zh = "CO 控制"),
                },
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                EnumItem {
                    key: json!("gooseRead"),
                    label: ui_text!(en = "GOOSE read projection", zh = "GOOSE 只读投影"),
                },
            ],
        },
        Some(json!("read")),
    );
    if let Node::Field(purpose) = &mut purpose {
        purpose.ui = Some(UiProps {
            help: Some(ui_text!(
                en = "Read observes a verified FCDA. Parameter Write targets an exact SP, SV or CF attribute. CO control binds LN.DO and its online ctlModel, value type and MMS phases; both write purposes require durable control authority.",
                zh = "采集点读取经在线验证的 FCDA；参数写入点绑定精确的 SP、SV 或 CF 属性；CO 控制点绑定 LN.DO，并在线核验 ctlModel、值类型和 MMS 阶段。两种写入均须经过持久控制授权。"
            )),
            ..UiProps::default()
        });
    }
    let functional_constraint = field(
        "configuration.functionalConstraint",
        ui_text!(en = "Functional constraint", zh = "功能约束"),
        UiDataType::String,
        None,
    );
    let mut read_fields = vec![
        functional_constraint.clone(),
        field(
            "configuration.valuePath",
            ui_text!(
                en = "Structure names / zero-based array indices",
                zh = "值路径（成员名称 / 从 0 开始的数组下标）"
            ),
            UiDataType::Any,
            None,
        ),
        field(
            "configuration.qualityPath",
            ui_text!(en = "Optional quality path", zh = "质量字段路径（可选）"),
            UiDataType::Any,
            None,
        ),
        field(
            "configuration.timePath",
            ui_text!(
                en = "Optional source-time path",
                zh = "源时间字段路径（可选）"
            ),
            UiDataType::Any,
            None,
        ),
    ];
    if let Node::Field(path) = &mut read_fields[1] {
        path.ui = Some(UiProps {
            help: Some(ui_text!(
                en = "Paths traverse the returned root using its verified type. Bit strings use Binary: one unused-bit-count octet followed by the original payload. Missing quality/time paths remain unknown/absent.",
                zh = "路径按设备实际类型遍历所读对象。位串请选择 Binary：首字节记录末尾补零位数，其后为原始内容。未配置质量或时间路径时，相应信息保持未知或缺失。"
            )),
            ..UiProps::default()
        });
    }
    let for_models = |mut node: Node, models: &[u8]| {
        if let Node::Field(field) = &mut node {
            field.when = Some(vec![When {
                target: "configuration.expectedControlModel".into(),
                operator: Operator::NotIn,
                value: json!(models),
                effect: WhenEffect::IfNot,
            }]);
        }
        node
    };
    let mut object_reference = field(
        "configuration.objectReference",
        ui_text!(
            en = "MMS domain/LN.DO[.DA]",
            zh = "MMS 对象引用（逻辑设备/LN.DO[.DA]）"
        ),
        UiDataType::String,
        None,
    );
    if let Node::Field(reference) = &mut object_reference {
        reference.when = Some(vec![When {
            target: "kind".into(),
            operator: Operator::In,
            value: json!(["gooseRead", "readWrite"]),
            effect: WhenEffect::IfNot,
        }]);
    }
    let mut combined = vec![field(
        "configuration.read.objectReference",
        ui_text!(en = "Read object reference", zh = "读取对象引用"),
        UiDataType::String,
        None,
    )];
    combined.extend(read_fields.iter().cloned().map(|mut node| {
        if let Node::Field(field) = &mut node {
            field.path = field
                .path
                .replacen("configuration.", "configuration.read.", 1);
        }
        node
    }));
    combined.extend([
        field(
            "configuration.write.objectReference",
            ui_text!(
                en = "Confirmed scalar write reference",
                zh = "已核实的标量写入引用"
            ),
            UiDataType::String,
            None,
        ),
        field(
            "configuration.write.functionalConstraint",
            ui_text!(en = "Write functional constraint", zh = "写入功能约束"),
            UiDataType::Enum {
                items: vec![
                    EnumItem {
                        key: json!("SP"),
                        label: ui_text!(en = "SP · Setpoint", zh = "SP · 设定值"),
                    },
                    EnumItem {
                        key: json!("SV"),
                        label: ui_text!(en = "SV · Substitution", zh = "SV · 替代值"),
                    },
                    EnumItem {
                        key: json!("CF"),
                        label: ui_text!(en = "CF · Configuration", zh = "CF · 配置"),
                    },
                ],
            },
            None,
        ),
    ]);
    let point = vec![
        purpose,
        object_reference,
        Node::Union(Union {
            order: None,
            discriminator: "kind".into(),
            mapping: vec![
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                UnionCase {
                    case_value: json!("gooseRead"),
                    children: vec![
                        field(
                            "configuration.sourceId",
                            ui_text!(
                                en = "Exact configured GOOSE source ID",
                                zh = "GOOSE 来源 ID"
                            ),
                            UiDataType::String,
                            None,
                        ),
                        field(
                            "configuration.value",
                            ui_text!(
                                en = "Value member index and semantic path",
                                zh = "值的成员位置与语义路径"
                            ),
                            UiDataType::Any,
                            None,
                        ),
                        field(
                            "configuration.quality",
                            ui_text!(
                                en = "Optional member quality selection",
                                zh = "质量成员选择（可选）"
                            ),
                            UiDataType::Any,
                            None,
                        ),
                        field(
                            "configuration.time",
                            ui_text!(
                                en = "Optional member source-time selection",
                                zh = "源时间成员选择（可选）"
                            ),
                            UiDataType::Any,
                            None,
                        ),
                    ],
                },
                UnionCase {
                    case_value: json!("read"),
                    children: read_fields,
                },
                UnionCase {
                    case_value: json!("readWrite"),
                    children: combined,
                },
                UnionCase {
                    case_value: json!("parameterWrite"),
                    children: vec![functional_constraint],
                },
                UnionCase {
                    case_value: json!("control"),
                    children: vec![
                        field(
                            "configuration.expectedControlModel",
                            ui_text!(en = "Verified control model", zh = "预期控制模型"),
                            UiDataType::Enum {
                                items: vec![
                                    EnumItem {
                                        key: json!(1),
                                        label: ui_text!(
                                            en = "Direct normal",
                                            zh = "直接控制（普通安全）"
                                        ),
                                    },
                                    EnumItem {
                                        key: json!(2),
                                        label: ui_text!(
                                            en = "Select normal",
                                            zh = "选择后控制（普通安全）"
                                        ),
                                    },
                                    EnumItem {
                                        key: json!(3),
                                        label: ui_text!(
                                            en = "Direct enhanced",
                                            zh = "直接控制（增强安全）"
                                        ),
                                    },
                                    EnumItem {
                                        key: json!(4),
                                        label: ui_text!(
                                            en = "Select enhanced",
                                            zh = "选择后控制（增强安全）"
                                        ),
                                    },
                                ],
                            },
                            None,
                        ),
                        field(
                            "configuration.originCategory",
                            ui_text!(en = "Origin category (0-8)", zh = "命令来源类别（0-8）"),
                            UiDataType::Integer,
                            None,
                        ),
                        field(
                            "configuration.originIdentifierHex",
                            ui_text!(
                                en = "Origin identifier (hex octets)",
                                zh = "来源标识（十六进制八位组）"
                            ),
                            UiDataType::String,
                            None,
                        ),
                        field(
                            "configuration.synchronismCheck",
                            ui_text!(en = "Synchronism check", zh = "同期检查"),
                            UiDataType::Boolean,
                            Some(json!(false)),
                        ),
                        field(
                            "configuration.interlockingCheck",
                            ui_text!(en = "Interlocking check", zh = "闭锁检查"),
                            UiDataType::Boolean,
                            Some(json!(false)),
                        ),
                        field(
                            "configuration.test",
                            ui_text!(en = "Test flag", zh = "测试标志"),
                            UiDataType::Boolean,
                            Some(json!(false)),
                        ),
                        for_models(
                            field(
                                "configuration.sboClass",
                                ui_text!(en = "SBO class", zh = "SBO 类别"),
                                UiDataType::Enum {
                                    items: vec![
                                        EnumItem {
                                            key: json!("operateOnce"),
                                            label: ui_text!(en = "Operate once", zh = "仅操作一次"),
                                        },
                                        EnumItem {
                                            key: json!("operateMany"),
                                            label: ui_text!(
                                                en = "Operate many with release",
                                                zh = "允许多次操作（自动释放选择）"
                                            ),
                                        },
                                    ],
                                },
                                None,
                            ),
                            &[2, 4],
                        ),
                        for_models(
                            field(
                                "configuration.selectionTimeoutMs",
                                ui_text!(en = "Selection timeout (ms)", zh = "选择有效期（毫秒）"),
                                UiDataType::Integer,
                                None,
                            ),
                            &[2, 4],
                        ),
                        for_models(
                            field(
                                "configuration.terminationTimeoutMs",
                                ui_text!(
                                    en = "Termination timeout (ms)",
                                    zh = "终止报告期限（毫秒）"
                                ),
                                UiDataType::Integer,
                                None,
                            ),
                            &[3, 4],
                        ),
                    ],
                },
            ],
        }),
    ];
    let mut logical_device = field(
        "logicalDevice",
        ui_text!(
            en = "Logical device (actual MMS domain)",
            zh = "逻辑设备（实际 MMS 域名）"
        ),
        UiDataType::String,
        None,
    );
    if let Node::Field(binding) = &mut logical_device {
        binding.rules = Some(Rules {
            required: Some(RuleValue::WithMessage {
                value: true,
                message: Some(ui_text!(
                    en = "An actual MMS domain is required",
                    zh = "必须填写设备实际发布的 MMS 域名"
                )),
            }),
            ..Rules::default()
        });
        binding.ui=Some(UiProps{help:Some(ui_text!(en="One Device per MMS domain in this channel, including disabled Devices. Every point's object-reference domain must match exactly. Display names are never used as protocol addresses.",zh="本通道中每个 MMS 域名只能绑定一个设备（包括停用设备）。所有点位对象引用的域名必须与此完全一致；不会从设备显示名称推导协议地址。")),..UiProps::default()});
    }
    DriverSchemas {
        channel,
        device: vec![logical_device],
        point,
        action: Vec::new(),
        control_restriction: Some(ControlRestriction::PointsOnly),
    }
}
