use crate::{connection::state::ConnectionConfig, types::Iec104ChannelConfig};
use ng_gateway_sdk::{
    ui_schema::{
        DriverSchemas, EnumItem, Field, Group, Node, RuleValue, Rules, UiDataType, UiProps, UiText,
        Union, UnionCase,
    },
    ui_text,
};
use ng_gateway_southward_transport::tcp::Endpoint;
use ng_proto_iec104::{
    asdu::{Address, TypeId},
    frame::MIN_INFORMATION_BYTES,
};
use serde_json::json;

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

/// Build channel-level configuration nodes for the IEC104 driver.
fn build_channel_nodes() -> Vec<Node> {
    vec![
        Node::Field(Box::new(Field {
            path: "host".into(),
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
            path: "port".into(),
            label: ui_text!(en = "Port", zh = "端口"),
            data_type: UiDataType::Integer,
            default_value: Some(json!(2404)),
            order: Some(2),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: Some(ui_text!(en = "Port is required", zh = "端口是必填项")),
                }),
                min: Some(RuleValue::WithMessage {
                    value: 1.0,
                    message: Some(ui_text!(en = "Port must be > 0", zh = "端口必须大于0")),
                }),
                max: Some(RuleValue::WithMessage {
                    value: 65535.0,
                    message: Some(ui_text!(
                        en = "Port must be < 65536",
                        zh = "端口必须小于65536"
                    )),
                }),
                ..Default::default()
            }),
            when: None,
        })),
        Node::Group(Group {
            id:"sourceTime".into(),label:ui_text!(en="Source time",zh="源时间"),
            description:Some(ui_text!(en="Configure only independently established source calendar and zone facts",zh="仅填写已明确建立的源日期与时区依据")),
            collapsible:true,order:Some(4),children:vec![
        Node::Field(Box::new(Field {
            path: "sourceTime.kind".into(), label: ui_text!(en="Source time interpretation",zh="源时间解释"),
            data_type: UiDataType::Enum {items:vec![
                EnumItem {key:json!("unknown"),label:ui_text!(en="Unestablished — preserve raw time",zh="未知：保留原始时间")},
                EnumItem {key:json!("utc"),label:ui_text!(en="Explicit UTC",zh="明确为 UTC")},
                EnumItem {key:json!("fixed"),label:ui_text!(en="Explicit local offsets",zh="明确本地偏移")},
            ]},default_value:Some(json!("unknown")),order:Some(4),
            ui:Some(UiProps {help:Some(ui_text!(en="CP56 contains no UTC offset. Unknown interpretation preserves raw facts and rejects timed controls.",zh="CP56 不包含 UTC 偏移。解释未知时保留原始事实，拒绝定时控制。")),..Default::default()}),
            rules:None,when:None,
        })),
        Node::Union(Union {
            order:Some(4),discriminator:"sourceTime.kind".into(),mapping:vec![
                UnionCase {case_value:json!("unknown"),children:vec![]},
                UnionCase {case_value:json!("utc"),children:vec![time_setting("sourceTime.century",ui_text!(en="Source century",zh="源时间世纪"),1900.0,9900.0,true)]},
                UnionCase {case_value:json!("fixed"),children:vec![
                    time_setting("sourceTime.century",ui_text!(en="Source century",zh="源时间世纪"),1900.0,9900.0,true),
                    time_setting("sourceTime.standardOffsetMinutes",ui_text!(en="Standard UTC offset (minutes)",zh="标准 UTC 偏移（分钟）"),-840.0,840.0,true),
                    time_setting("sourceTime.summerOffsetMinutes",ui_text!(en="Summer UTC offset (minutes)",zh="夏令时 UTC 偏移（分钟）"),-840.0,840.0,false),
                ]},
            ],
        }),
            ],
        }),
        Node::Group(Group{
            id: "advanced".into(),
            label: ui_text!(en = "Advanced Settings", zh = "高级设置"),
            description: None,
            collapsible: true,
            order: Some(3),
            children: vec![
                // Timeouts
                Node::Field(Box::new(Field {
                    path: "t0Ms".into(),
                    label: ui_text!(en = "t0", zh = "t0"),
                    data_type: UiDataType::Integer,
                    default_value: Some(json!(10_000)),
                    order: Some(3),
                    ui: Some(UiProps {
                        col_span: Some(1),
                        help: Some(ui_text!(en = "One endpoint deadline for DNS and all TCP candidates (ms)", zh = "DNS 与全部 TCP 候选共享的端点建立期限（毫秒）")),
                        ..Default::default()
                    }),
                    rules: Some(Rules {
                        min: Some(RuleValue::WithMessage {
                            value: 100.0,
                            message: Some(ui_text!(en = "Min 100ms", zh = "至少 100ms")),
                        }),
                        ..Default::default()
                    }),
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "t1Ms".into(),
                    label: ui_text!(en = "t1", zh = "t1"),
                    data_type: UiDataType::Integer,
                    default_value: Some(json!(15_000)),
                    order: Some(4),
                    ui: Some(UiProps {
                        col_span: Some(1),
                        help: Some(ui_text!(en = "I/U frame confirmation timeout (ms)", zh = "I/U 帧确认期限（毫秒）")),
                        ..Default::default()
                    }),
                    rules: Some(Rules {
                        min: Some(RuleValue::WithMessage {
                            value: 100.0,
                            message: Some(ui_text!(en = "Min 100ms", zh = "至少 100ms")),
                        }),
                        ..Default::default()
                    }),
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "t2Ms".into(),
                    label: ui_text!(en = "t2", zh = "t2"),
                    data_type: UiDataType::Integer,
                    default_value: Some(json!(10_000)),
                    order: Some(5),
                    ui: Some(UiProps {
                        col_span: Some(1),
                        help: Some(ui_text!(en = "Receive acknowledgement delay; must be below t1 (ms)", zh = "接收确认延迟，必须小于 t1（毫秒）")),
                        ..Default::default()
                    }),
                    rules: Some(Rules {
                        min: Some(RuleValue::WithMessage {
                            value: 100.0,
                            message: Some(ui_text!(en = "Min 100ms", zh = "至少 100ms")),
                        }),
                        ..Default::default()
                    }),
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "t3Ms".into(),
                    label: ui_text!(en = "t3", zh = "t3"),
                    data_type: UiDataType::Integer,
                    default_value: Some(json!(20_000)),
                    order: Some(6),
                    ui: Some(UiProps {
                        col_span: Some(1),
                        help: Some(ui_text!(en = "Idle interval before TESTFR (ms)", zh = "空闲后 TESTFR 探测间隔（毫秒）")),
                        ..Default::default()
                    }),
                    rules: Some(Rules {
                        min: Some(RuleValue::WithMessage {
                            value: 100.0,
                            message: Some(ui_text!(en = "Min 100ms", zh = "至少 100ms")),
                        }),
                        ..Default::default()
                    }),
                    when: None,
                })),
                // Windows / thresholds
                Node::Field(Box::new(Field {
                    path: "kWindow".into(),
                    label: ui_text!(en = "K Window", zh = "K 窗口"),
                    data_type: UiDataType::Integer,
                    default_value: Some(json!(12)),
                    order: Some(7),
                    ui: Some(UiProps {
                        col_span: Some(1),
                        ..Default::default()
                    }),
                    rules: Some(Rules {
                        min: Some(RuleValue::WithMessage {
                            value: 1.0,
                            message: Some(ui_text!(en = "Min 1", zh = "最小为 1")),
                        }),
                        ..Default::default()
                    }),
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "wThreshold".into(),
                    label: ui_text!(en = "W Threshold", zh = "W 阈值"),
                    data_type: UiDataType::Integer,
                    default_value: Some(json!(8)),
                    order: Some(8),
                    ui: Some(UiProps {
                        col_span: Some(1),
                        ..Default::default()
                    }),
                    rules: Some(Rules {
                        min: Some(RuleValue::WithMessage {
                            value: 1.0,
                            message: Some(ui_text!(en = "Min 1", zh = "最小为 1")),
                        }),
                        ..Default::default()
                    }),
                    when: None,
                })),
                // Booleans and capacities
                Node::Field(Box::new(Field {
                    path: "tcpNodelay".into(),
                    label: ui_text!(en = "TCP NoDelay", zh = "禁用Nagle"),
                    data_type: UiDataType::Boolean,
                    default_value: Some(json!(true)),
                    order: Some(9),
                    ui: Some(UiProps {
                        col_span: Some(1),
                        ..Default::default()
                    }),
                    rules: None,
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "sendQueueCapacity".into(),
                    label: ui_text!(en = "Send Queue Capacity", zh = "发送队列容量"),
                    data_type: UiDataType::Integer,
                    default_value: Some(json!(1024)),
                    order: Some(10),
                    ui: Some(UiProps {
                        col_span: Some(1),
                        ..Default::default()
                    }),
                    rules: Some(Rules {
                        min: Some(RuleValue::WithMessage {
                            value: 1.0,
                            message: Some(ui_text!(en = "Min 1", zh = "最小为 1")),
                        }),
                        max: Some(RuleValue::Value(ConnectionConfig::MAX_CONTROL_CAPACITY as f64)),
                        ..Default::default()
                    }),
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "maxPendingAsduBytes".into(),
                    label: ui_text!(
                        en = "Max Pending ASDU Bytes",
                        zh = "待处理字节上限"
                    ),
                    data_type: UiDataType::Integer,
                    default_value: Some(json!(1024 * 1024)),
                    order: Some(11),
                    ui: Some(UiProps {
                        col_span: Some(1),
                        ..Default::default()
                    }),
                    rules: Some(Rules {
                        min: Some(RuleValue::WithMessage {
                            value: MIN_INFORMATION_BYTES as f64,
                            message: Some(ui_text!(en = "Min 12-byte I-frame envelope", zh = "至少容纳 12 字节 I 帧包络")),
                        }),
                        max: Some(RuleValue::Value(ConnectionConfig::MAX_CONTROL_CAPACITY as f64)),
                        ..Default::default()
                    }),
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "discardLowPriorityWhenWindowFull".into(),
                    label: ui_text!(
                        en = "Discard Low Priority When Window Full",
                        zh = "满窗口丢弃低优先级"
                    ),
                    data_type: UiDataType::Boolean,
                    default_value: Some(json!(true)),
                    order: Some(12),
                    ui: Some(UiProps {
                        col_span: Some(1),
                        ..Default::default()
                    }),
                    rules: None,
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "mergeLowPriority".into(),
                    label: ui_text!(en = "Merge Low Priority", zh = "合并低优先级"),
                    data_type: UiDataType::Boolean,
                    default_value: Some(json!(true)),
                    order: Some(13),
                    ui: Some(UiProps {
                        col_span: Some(1),
                        ..Default::default()
                    }),
                    rules: None,
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "lowPrioFlushMaxAgeMs".into(),
                    label: ui_text!(
                        en = "Low Prio Flush Max Age",
                        zh = "低优先级刷新最大延迟"
                    ),
                    data_type: UiDataType::Integer,
                    default_value: Some(json!(2000)),
                    order: Some(14),
                    ui: Some(UiProps {
                        col_span: Some(1),
                        help: Some(ui_text!(en = "Unit：Milliseconds", zh = "单位：毫秒")),
                        ..Default::default()
                    }),
                    rules: Some(Rules {
                        min: Some(RuleValue::WithMessage {
                            value: 0.0,
                            message: Some(ui_text!(en = "Min 0", zh = "最小为 0")),
                        }),
                        ..Default::default()
                    }),
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "interrogationQoi".into(),
                    label: ui_text!(en = "General interrogation QOI", zh = "总召唤范围（QOI）"),
                    data_type: UiDataType::Integer,
                    default_value: Some(json!(20)),
                    order: Some(17),
                    ui: Some(UiProps {
                        col_span: Some(1),
                        ..Default::default()
                    }),
                    rules: Some(Rules {
                        min: Some(RuleValue::WithMessage {
                            value: 20.0,
                            message: Some(ui_text!(en = "Min 20", zh = "最小为 20")),
                        }),
                        max: Some(RuleValue::WithMessage {
                            value: 36.0,
                            message: Some(ui_text!(en = "Max 36", zh = "最大为 36")),
                        }),
                        ..Default::default()
                    }),
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "counterGroup".into(),
                    label: ui_text!(en = "Counter group", zh = "计数量召唤分组"),
                    data_type: UiDataType::Integer,
                    default_value: Some(json!(5)),
                    order: Some(18),
                    ui: Some(UiProps {
                        col_span: Some(1),
                        help: Some(ui_text!(en = "5 reads all counters;1–4 select a counter group. Startup and periodic reads never freeze or reset counters.", zh = "5 读取全部计数器，1–4 选择计数器分组；启动和周期召唤均不冻结或复位计数器。")),
                        ..Default::default()
                    }),
                    rules: Some(Rules {
                        min: Some(RuleValue::WithMessage {
                            value: 1.0,
                            message: Some(ui_text!(en = "Min 1", zh = "最小为 1")),
                        }),
                        max: Some(RuleValue::WithMessage {
                            value: 5.0,
                            message: Some(ui_text!(en = "Max 5", zh = "最大为 5")),
                        }),
                        ..Default::default()
                    }),
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "interrogationParallelism".into(),
                    label: ui_text!(en = "Concurrent interrogations", zh = "同时召唤数"),
                    data_type: UiDataType::Integer,
                    default_value: Some(json!(4)),
                    order: Some(22),
                    ui: Some(UiProps {
                        col_span: Some(1),
                        help: Some(ui_text!(en = "Bounded startup and periodic read jobs. Waiting for application completion does not stop monitoring. Queued reads keep their original deadline.", zh = "限制启动和周期只读任务数；等待协议完成时仍持续处理监视数据，排队任务保留原截止时间。")),
                        ..UiProps::default()
                    }),
                    rules: Some(Rules {
                        min: Some(RuleValue::Value(1.0)),
                        max: Some(RuleValue::Value(f64::from(Iec104ChannelConfig::MAX_INTERROGATION_PARALLELISM))),
                        ..Rules::default()
                    }),
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "periodicGiIntervalSecs".into(),
                    label: ui_text!(
                        en = "Periodic GI Interval",
                        zh = "定期总召间隔"
                    ),
                    data_type: UiDataType::Integer,
                    default_value: Some(json!(600)),
                    order: Some(19),
                    ui: Some(UiProps {
                        col_span: Some(1),
                        help: Some(ui_text!(
                            en = "Unit: seconds. 0 = disabled. Default 600 (10 min). Typical: 300–900",
                            zh = "单位：秒。0 = 禁用。默认 600（10 分钟）。常用：300–900"
                        )),
                        ..Default::default()
                    }),
                    rules: Some(Rules {
                        min: Some(RuleValue::WithMessage {
                            value: 0.0,
                            message: Some(ui_text!(en = "Min 0", zh = "最小为 0")),
                        }),
                        ..Default::default()
                    }),
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "periodicCiIntervalSecs".into(),
                    label: ui_text!(
                        en = "Periodic CI Interval",
                        zh = "定期计数量召唤间隔"
                    ),
                    data_type: UiDataType::Integer,
                    default_value: Some(json!(1800)),
                    order: Some(20),
                    ui: Some(UiProps {
                        col_span: Some(1),
                        help: Some(ui_text!(
                            en = "Unit: seconds. 0 = disabled. Default 1800 (30 min). Typical: 900–3600",
                            zh = "单位：秒。0 = 禁用。默认 1800（30 分钟）。常用：900–3600"
                        )),
                        ..Default::default()
                    }),
                    rules: Some(Rules {
                        min: Some(RuleValue::WithMessage {
                            value: 0.0,
                            message: Some(ui_text!(en = "Min 0", zh = "最小为 0")),
                        }),
                        ..Default::default()
                    }),
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "dataSilenceTimeoutSecs".into(),
                    label: ui_text!(
                        en = "Data Silence Timeout",
                        zh = "数据静默超时"
                    ),
                    data_type: UiDataType::Integer,
                    default_value: Some(json!(1800)),
                    order: Some(21),
                    ui: Some(UiProps {
                        col_span: Some(1),
                        help: Some(ui_text!(
                            en = "Unit: seconds. 0 = disabled. Default 1800 (≈3× default GI). Triggers reconnect when no ASDU",
                            zh = "单位：秒。0 = 禁用。默认 1800（约 3 倍默认 GI）。超时无 ASDU 将重连"
                        )),
                        ..Default::default()
                    }),
                    rules: Some(Rules {
                        min: Some(RuleValue::WithMessage {
                            value: 0.0,
                            message: Some(ui_text!(en = "Min 0", zh = "最小为 0")),
                        }),
                        ..Default::default()
                    }),
                    when: None,
                })),
            ],
        }),
    ]
}

/// Build device-level configuration nodes for the IEC104 driver.
fn build_device_nodes() -> Vec<Node> {
    vec![Node::Field(Box::new(Field {
        path: "ca".into(),
        label: ui_text!(en = "Common Address", zh = "公共地址"),
        data_type: UiDataType::Integer,
        default_value: None,
        order: Some(1),
        ui: None,
        rules: Some(Rules {
            required: Some(RuleValue::WithMessage {
                value: true,
                message: Some(ui_text!(en = "CA is required", zh = "公共地址是必填项")),
            }),
            min: Some(RuleValue::WithMessage {
                value: 1.0,
                message: Some(ui_text!(en = "Min 1", zh = "最小为 1")),
            }),
            max: Some(RuleValue::WithMessage {
                value: 65535.0,
                message: Some(ui_text!(en = "Max 65535", zh = "最大为 65535")),
            }),
            ..Default::default()
        }),
        when: None,
    }))]
}

/// Build point-level configuration nodes for the IEC104 driver.
fn time_setting(path: &str, label: UiText, minimum: f64, maximum: f64, required: bool) -> Node {
    Node::Field(Box::new(Field {
        path: path.into(),
        label,
        data_type: UiDataType::Integer,
        default_value: None,
        order: None,
        ui: Some(UiProps {
            col_span: Some(1),
            ..Default::default()
        }),
        rules: Some(Rules {
            required: Some(RuleValue::Value(required)),
            min: Some(RuleValue::Value(minimum)),
            max: Some(RuleValue::Value(maximum)),
            ..Default::default()
        }),
        when: None,
    }))
}

/// Expose the same strict native mode at point and action-input configuration boundaries.
fn control_mode_node() -> Node {
    Node::Field(Box::new(Field {
        path: "controlMode".into(),
        label: ui_text!(en = "Control mode", zh = "控制模式"),
        data_type: UiDataType::Enum {
            items: vec![
                EnumItem {
                    key: json!("direct"),
                    label: ui_text!(en = "Direct", zh = "直接执行"),
                },
                EnumItem {
                    key: json!("selectBeforeOperate"),
                    label: ui_text!(en = "Select before operate", zh = "选择后执行"),
                },
            ],
        },
        default_value: Some(json!("direct")),
        order: Some(3),
        ui: None,
        rules: None,
        when: None,
    }))
}

/// Build point-level configuration nodes for the IEC104 driver.
fn build_point_nodes() -> Vec<Node> {
    let mut fields = vec![
        Node::Field(Box::new(Field {
            path: "ioa".into(),
            label: ui_text!(en = "IOA", zh = "IOA"),
            data_type: UiDataType::Integer,
            default_value: None,
            order: Some(1),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: Some(ui_text!(en = "IOA is required", zh = "IOA 是必填项")),
                }),
                min: Some(RuleValue::WithMessage {
                    value: 0.0,
                    message: Some(ui_text!(en = "Min 0", zh = "最小为 0")),
                }),
                max: Some(RuleValue::WithMessage {
                    value: f64::from(u32::from(Address::MAX)),
                    message: Some(ui_text!(en = "Max 16777215", zh = "最大为 16777215")),
                }),
                ..Default::default()
            }),
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "typeId".into(),
            label: ui_text!(en = "ASDU Type ID", zh = "ASDU类型"),
            data_type: UiDataType::Enum {
                items: vec![
                    EnumItem {
                        key: json!(TypeId::M_SP_NA_1 as u8),
                        label: ui_text!(en = "Single Point No Time", zh = "单点无时标"),
                    },
                    EnumItem {
                        key: json!(TypeId::M_SP_TA_1 as u8),
                        label: ui_text!(en = "Single Point With Time", zh = "单点带时标"),
                    },
                    EnumItem {
                        key: json!(TypeId::M_SP_TB_1 as u8),
                        label: ui_text!(
                            en = "Single Point With CP56Time2a Time",
                            zh = "单点信息带CP56Time2a时标"
                        ),
                    },
                    EnumItem {
                        key: json!(TypeId::M_DP_NA_1 as u8),
                        label: ui_text!(en = "Double Point No Time", zh = "双点无时标"),
                    },
                    EnumItem {
                        key: json!(TypeId::M_DP_TA_1 as u8),
                        label: ui_text!(en = "Double Point With Time", zh = "双点带时标"),
                    },
                    EnumItem {
                        key: json!(TypeId::M_DP_TB_1 as u8),
                        label: ui_text!(
                            en = "Double Point With CP56Time2a Time",
                            zh = "双点信息带CP56Time2a时标"
                        ),
                    },
                    EnumItem {
                        key: json!(TypeId::M_ST_NA_1 as u8),
                        label: ui_text!(en = "Step Position No Time", zh = "步进位置无时标"),
                    },
                    EnumItem {
                        key: json!(TypeId::M_ST_TA_1 as u8),
                        label: ui_text!(en = "Step Position With Time", zh = "步进位置带时标"),
                    },
                    EnumItem {
                        key: json!(TypeId::M_ST_TB_1 as u8),
                        label: ui_text!(
                            en = "Step Position With CP56Time2a Time",
                            zh = "步进位置信息带CP56Time2a时标"
                        ),
                    },
                    EnumItem {
                        key: json!(TypeId::M_BO_NA_1 as u8),
                        label: ui_text!(en = "32 Bit String No Time", zh = "32比特串无时标"),
                    },
                    EnumItem {
                        key: json!(TypeId::M_BO_TA_1 as u8),
                        label: ui_text!(en = "32 Bit String With Time", zh = "32比特串带时标"),
                    },
                    EnumItem {
                        key: json!(TypeId::M_BO_TB_1 as u8),
                        label: ui_text!(
                            en = "32 Bit String With CP56Time2a Time",
                            zh = "32比特串信息带CP56Time2a时标"
                        ),
                    },
                    EnumItem {
                        key: json!(TypeId::M_ME_NA_1 as u8),
                        label: ui_text!(en = "Measured Value No Time", zh = "归一化值无时标"),
                    },
                    EnumItem {
                        key: json!(TypeId::M_ME_TA_1 as u8),
                        label: ui_text!(en = "Measured Value With Time", zh = "归一化值带时标"),
                    },
                    EnumItem {
                        key: json!(TypeId::M_ME_TD_1 as u8),
                        label: ui_text!(
                            en = "Measured Value With CP56Time2a Time",
                            zh = "归一化值带CP56Time2a时标"
                        ),
                    },
                    EnumItem {
                        key: json!(TypeId::M_ME_ND_1 as u8),
                        label: ui_text!(
                            en = "Measured Value No Time (No Quality Description)",
                            zh = "归一化值无时标（无品质描述）"
                        ),
                    },
                    EnumItem {
                        key: json!(TypeId::M_ME_NB_1 as u8),
                        label: ui_text!(en = "Scaled Value No Time", zh = "标度化值无时标"),
                    },
                    EnumItem {
                        key: json!(TypeId::M_ME_TB_1 as u8),
                        label: ui_text!(en = "Scaled Value With Time", zh = "标度化值带时标"),
                    },
                    EnumItem {
                        key: json!(TypeId::M_ME_TE_1 as u8),
                        label: ui_text!(
                            en = "Scaled Value With CP56Time2a Time",
                            zh = "标度化值带CP56Time2a时标"
                        ),
                    },
                    EnumItem {
                        key: json!(TypeId::M_ME_NC_1 as u8),
                        label: ui_text!(en = "Short Float No Time", zh = "短浮点数无时标"),
                    },
                    EnumItem {
                        key: json!(TypeId::M_ME_TC_1 as u8),
                        label: ui_text!(en = "Short Float With Time", zh = "短浮点数带时标"),
                    },
                    EnumItem {
                        key: json!(TypeId::M_ME_TF_1 as u8),
                        label: ui_text!(
                            en = "Short Float With CP56Time2a Time",
                            zh = "短浮点数带CP56Time2a时标"
                        ),
                    },
                    EnumItem {
                        key: json!(TypeId::M_IT_NA_1 as u8),
                        label: ui_text!(en = "Accumulated Value No Time", zh = "累计量无时标"),
                    },
                    EnumItem {
                        key: json!(TypeId::M_IT_TA_1 as u8),
                        label: ui_text!(en = "Accumulated Value With Time", zh = "累计量带时标"),
                    },
                    EnumItem {
                        key: json!(TypeId::M_IT_TB_1 as u8),
                        label: ui_text!(
                            en = "Accumulated Value With CP56Time2a Time",
                            zh = "累计量带CP56Time2a时标"
                        ),
                    },
                ],
            },
            default_value: None,
            order: Some(2),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: Some(ui_text!(
                        en = "Type ID is required",
                        zh = "类型 ID 是必填项"
                    )),
                }),
                ..Default::default()
            }),
            when: None,
        })),
    ];
    for item in &mut fields {
        if let Node::Field(field) = item {
            if let Some(rule) = field.rules.as_mut() {
                rule.required = None;
            }
        }
    }
    for item in build_action_nodes() {
        if let Node::Field(mut field) = item {
            field.label = match field.path.as_str() {
                "ioa" => ui_text!(en = "Command IOA", zh = "命令信息体地址"),
                "typeId" => ui_text!(en = "Command TypeID", zh = "命令类型"),
                _ => ui_text!(en = "Command mode", zh = "命令执行方式"),
            };
            field.path = format!("write.{}", field.path);
            field.default_value = None;
            field.order = field.order.map(|n| n + 2);
            if let Some(rule) = field.rules.as_mut() {
                rule.required = None;
            }
            fields.push(Node::Field(field));
        }
    }
    fields
}

/// Build action-level configuration nodes for the IEC104 driver.
fn build_action_nodes() -> Vec<Node> {
    vec![
        control_mode_node(),
        Node::Field(Box::new(Field {
            path: "ioa".into(),
            label: ui_text!(en = "IOA", zh = "IOA"),
            data_type: UiDataType::Integer,
            default_value: None,
            order: Some(1),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: Some(ui_text!(en = "IOA is required", zh = "IOA 是必填项")),
                }),
                min: Some(RuleValue::WithMessage {
                    value: 0.0,
                    message: Some(ui_text!(en = "Min 0", zh = "最小为 0")),
                }),
                max: Some(RuleValue::WithMessage {
                    value: f64::from(u32::from(Address::MAX)),
                    message: Some(ui_text!(en = "Max 16777215", zh = "最大为 16777215")),
                }),
                ..Default::default()
            }),
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "typeId".into(),
            label: ui_text!(en = "ASDU Type ID", zh = "ASDU类型"),
            data_type: UiDataType::Enum {
                items: vec![
                    EnumItem {
                        key: json!(TypeId::C_SC_NA_1 as u8),
                        label: ui_text!(en = "Single Command No Time", zh = "单点命令无时标"),
                    },
                    EnumItem {
                        key: json!(TypeId::C_SC_TA_1 as u8),
                        label: ui_text!(
                            en = "Single Command With CP56Time2a Time",
                            zh = "单点命令带CP56Time2a时标"
                        ),
                    },
                    EnumItem {
                        key: json!(TypeId::C_DC_NA_1 as u8),
                        label: ui_text!(en = "Double Command No Time", zh = "双点命令无时标"),
                    },
                    EnumItem {
                        key: json!(TypeId::C_DC_TA_1 as u8),
                        label: ui_text!(
                            en = "Double Command With CP56Time2a Time",
                            zh = "双点命令带CP56Time2a时标"
                        ),
                    },
                    EnumItem {
                        key: json!(TypeId::C_RC_NA_1 as u8),
                        label: ui_text!(en = "Step Command No Time", zh = "步进命令无时标"),
                    },
                    EnumItem {
                        key: json!(TypeId::C_RC_TA_1 as u8),
                        label: ui_text!(
                            en = "Step Command With CP56Time2a Time",
                            zh = "步进命令带CP56Time2a时标"
                        ),
                    },
                    EnumItem {
                        key: json!(TypeId::C_SE_NA_1 as u8),
                        label: ui_text!(
                            en = "Scaled Valuue Command No Time",
                            zh = "归一化值命令无时标"
                        ),
                    },
                    EnumItem {
                        key: json!(TypeId::C_SE_TA_1 as u8),
                        label: ui_text!(
                            en = "Scaled Value Command With CP56Time2a Time",
                            zh = "归一化值命令带CP56Time2a时标"
                        ),
                    },
                    EnumItem {
                        key: json!(TypeId::C_SE_NB_1 as u8),
                        label: ui_text!(
                            en = "Scaled Value Command No Time",
                            zh = "标度化值命令无时标"
                        ),
                    },
                    EnumItem {
                        key: json!(TypeId::C_SE_TB_1 as u8),
                        label: ui_text!(
                            en = "Scaled Value Command With CP56Time2a Time",
                            zh = "标度化值命令带CP56Time2a时标"
                        ),
                    },
                    EnumItem {
                        key: json!(TypeId::C_SE_NC_1 as u8),
                        label: ui_text!(
                            en = "Short Float Command No Time",
                            zh = "短浮点数命令无时标"
                        ),
                    },
                    EnumItem {
                        key: json!(TypeId::C_SE_TC_1 as u8),
                        label: ui_text!(
                            en = "Short Float Command With CP56Time2a Time",
                            zh = "短浮点数命令带CP56Time2a时标"
                        ),
                    },
                    EnumItem {
                        key: json!(TypeId::C_BO_NA_1 as u8),
                        label: ui_text!(
                            en = "32 Bit String Command No Time",
                            zh = "32比特串命令无时标"
                        ),
                    },
                    EnumItem {
                        key: json!(TypeId::C_BO_TA_1 as u8),
                        label: ui_text!(
                            en = "32 Bit String Command With CP56Time2a Time",
                            zh = "32比特串命令带CP56Time2a时标"
                        ),
                    },
                ],
            },
            default_value: None,
            order: Some(2),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: Some(ui_text!(
                        en = "Type ID is required",
                        zh = "类型 ID 是必填项"
                    )),
                }),
                ..Default::default()
            }),
            when: None,
        })),
    ]
}

#[cfg(test)]
mod capacity_metadata_tests {
    use super::*;
    use std::error::Error as StdError;

    /// UI rules must advertise the same representable capacity interval as runtime admission.
    #[test]
    fn queue_and_byte_metadata_match_native_capacity_limits() -> Result<(), Box<dyn StdError>> {
        fn find<'a>(nodes: &'a [Node], path: &str) -> Option<&'a Field> {
            nodes.iter().find_map(|node| match node {
                Node::Field(field) if field.path == path => Some(field.as_ref()),
                Node::Group(group) => find(&group.children, path),
                Node::Union(union) => union
                    .mapping
                    .iter()
                    .find_map(|case| find(&case.children, path)),
                _ => None,
            })
        }
        fn value(rule: &RuleValue<f64>) -> f64 {
            match rule {
                RuleValue::Value(value) | RuleValue::WithMessage { value, .. } => *value,
            }
        }
        let metadata = build_metadata();
        for path in ["sendQueueCapacity", "maxPendingAsduBytes"] {
            let field = find(&metadata.channel, path).ok_or("capacity field absent")?;
            let rules = field.rules.as_ref().ok_or("capacity rules absent")?;
            let minimum = if path == "maxPendingAsduBytes" {
                MIN_INFORMATION_BYTES as f64
            } else {
                1.0
            };
            assert_eq!(value(rules.min.as_ref().ok_or("minimum absent")?), minimum);
            assert_eq!(
                value(rules.max.as_ref().ok_or("maximum absent")?),
                ConnectionConfig::MAX_CONTROL_CAPACITY as f64
            );
        }
        Ok(())
    }
}
