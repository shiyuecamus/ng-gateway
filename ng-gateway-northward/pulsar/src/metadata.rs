use ng_gateway_northward_codec::{mapping::MappingLimits, payload::ExprDialect};
use ng_gateway_sdk::{
    ui_schema::{
        EnumItem, Field, Group, Node, Operator, PluginConfigSchemas, RuleValue, Rules, UiDataType,
        UiProps, UiText, Union, UnionCase, When, WhenEffect,
    },
    ui_text,
};
use serde_json::json;

/// Build static metadata once to be embedded as JSON for the gateway UI/config.
pub(super) fn build_metadata() -> PluginConfigSchemas {
    vec![
        build_connection_group(),
        build_uplink_group(),
        build_downlink_group(),
    ]
}

fn build_connection_group() -> Node {
    Node::Group(Group {
        id: "connection".into(),
        label: ui_text!(en = "Connection", zh = "连接"),
        description: None,
        collapsible: false,
        order: Some(1),
        children: vec![
            Node::Field(Box::new(Field {
                path: "connection.caCertPath".into(),
                label: ui_text!(en = "Additional CA PEM file", zh = "附加 CA PEM 文件"),
                data_type: UiDataType::String,
                default_value: None,
                order: Some(10),
                ui: Some(UiProps {
                    help: Some(ui_text!(
                        en = "Optional local certificate-only PEM bundle for pulsar+ssl. Added to the native Mozilla trust roots; leave blank to use those roots alone. Certificate and hostname verification are always enabled. Update the persisted configuration to replace active trust or credentials.",
                        zh = "仅用于 pulsar+ssl 的本地证书 PEM 文件，加入原生 Mozilla 信任根；清空后仅使用内置信任根。始终验证证书与主机名；更新并提交配置后替换生效的信任材料或凭据。"
                    )),
                    ..Default::default()
                }),
                rules: Some(Rules {
                    max_length: Some(RuleValue::Value(4096)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "connection.maxCaBytes".into(),
                label: ui_text!(en = "Maximum CA bundle bytes", zh = "CA 文件字节上限"),
                data_type: UiDataType::Integer,
                default_value: Some(json!(65536)),
                order: Some(11),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    min: Some(RuleValue::Value(256.0)),
                    max: Some(RuleValue::Value(1048576.0)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "connection.maxCaCertificates".into(),
                label: ui_text!(en = "Maximum additional CA certificates", zh = "附加 CA 证书数量上限"),
                data_type: UiDataType::Integer,
                default_value: Some(json!(64)),
                order: Some(12),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    min: Some(RuleValue::Value(1.0)),
                    max: Some(RuleValue::Value(1024.0)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "connection.serviceUrl".into(),
                label: ui_text!(en = "Service URL", zh = "服务地址"),
                data_type: UiDataType::String,
                default_value: Some(json!("pulsar://127.0.0.1:6650")),
                order: Some(1),
                ui: Some(UiProps {
                    placeholder: Some(ui_text!(
                        en = "pulsar://host:6650 or pulsar+ssl://host:6651",
                        zh = "pulsar://host:6650 或 pulsar+ssl://host:6651"
                    )),
                    help: Some(ui_text!(
                        en = "Use pulsar+ssl for TLS endpoints.",
                        zh = "TLS 端点请使用 pulsar+ssl。"
                    )),
                    ..Default::default()
                }),
                rules: Some(Rules {
                    required: Some(RuleValue::WithMessage {
                        value: true,
                        message: Some(ui_text!(
                            en = "Service URL is required",
                            zh = "服务地址必填"
                        )),
                    }),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "connection.auth.mode".into(),
                label: ui_text!(en = "Auth Mode", zh = "认证模式"),
                data_type: UiDataType::Enum {
                    items: vec![
                        EnumItem {
                            key: json!("none"),
                            label: ui_text!(en = "None", zh = "无"),
                        },
                        EnumItem {
                            key: json!("token"),
                            label: ui_text!(en = "Token", zh = "Token"),
                        },
                    ],
                },
                default_value: Some(json!("none")),
                order: Some(2),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "connection.maxAsyncTasks".into(),
                label: ui_text!(
                    en = "Maximum native async tasks",
                    zh = "原生异步任务数量上限"
                ),
                data_type: UiDataType::Integer,
                default_value: Some(json!(4096)),
                order: Some(4),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    min: Some(RuleValue::Value(1.0)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "connection.maxBlockingTasks".into(),
                label: ui_text!(
                    en = "Maximum native blocking tasks",
                    zh = "原生阻塞任务数量上限"
                ),
                data_type: UiDataType::Integer,
                default_value: Some(json!(8)),
                order: Some(5),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    min: Some(RuleValue::Value(1.0)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "connection.maxFrameBytes".into(),
                label: ui_text!(en = "Maximum native frame bytes", zh = "原生帧字节数上限"),
                data_type: UiDataType::Integer,
                default_value: Some(json!(8 * 1024 * 1024)),
                order: Some(6),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    min: Some(RuleValue::Value(8.0)),
                    max: Some(RuleValue::Value(u32::MAX as f64)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "connection.maxDataRequests".into(),
                label: ui_text!(
                    en = "Maximum pending data requests",
                    zh = "待处理数据请求上限"
                ),
                data_type: UiDataType::Integer,
                default_value: Some(json!(256)),
                order: Some(7),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    min: Some(RuleValue::Value(1.0)),
                    max: Some(RuleValue::Value(u32::MAX as f64)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "connection.maxControlRequests".into(),
                label: ui_text!(
                    en = "Maximum pending control requests",
                    zh = "待处理控制请求上限"
                ),
                data_type: UiDataType::Integer,
                default_value: Some(json!(32)),
                order: Some(8),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    min: Some(RuleValue::Value(1.0)),
                    max: Some(RuleValue::Value(u32::MAX as f64)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "connection.maxControlMessages".into(),
                label: ui_text!(
                    en = "Maximum queued control messages",
                    zh = "控制消息队列上限"
                ),
                data_type: UiDataType::Integer,
                default_value: Some(json!(128)),
                order: Some(9),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    min: Some(RuleValue::Value(1.0)),
                    max: Some(RuleValue::Value(u32::MAX as f64)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Union(Union {
                order: Some(3),
                discriminator: "connection.auth.mode".into(),
                mapping: vec![
                    UnionCase {
                        case_value: json!("none"),
                        children: vec![],
                    },
                    UnionCase {
                        case_value: json!("token"),
                        children: vec![Node::Field(Box::new(Field {
                            path: "connection.auth.token".into(),
                            label: ui_text!(en = "Token", zh = "Token"),
                            data_type: UiDataType::String,
                            default_value: None,
                            order: Some(1),
                            ui: Some(UiProps {
                                placeholder: Some(ui_text!(
                                    en = "JWT / token value",
                                    zh = "JWT / token 值"
                                )),
                                ..Default::default()
                            }),
                            rules: Some(Rules {
                                required: Some(RuleValue::WithMessage {
                                    value: true,
                                    message: Some(ui_text!(
                                        en = "Token is required",
                                        zh = "Token 必填"
                                    )),
                                }),
                                ..Default::default()
                            }),
                            when: None,
                        }))],
                    },
                ],
            }),
        ],
    })
}

fn build_uplink_producer_group() -> Node {
    Node::Group(Group {
        id: "uplink.producer".into(),
        label: ui_text!(en = "Producer", zh = "生产者"),
        description: None,
        collapsible: true,
        order: Some(2),
        children: vec![
            Node::Field(Box::new(Field {
                path: "uplink.producer.compression".into(),
                label: ui_text!(en = "Compression", zh = "压缩"),
                data_type: UiDataType::Enum {
                    items: vec![
                        EnumItem {
                            key: json!("none"),
                            label: ui_text!(en = "None", zh = "无"),
                        },
                        EnumItem {
                            key: json!("lz4"),
                            label: ui_text!(en = "LZ4", zh = "LZ4"),
                        },
                        EnumItem {
                            key: json!("zlib"),
                            label: ui_text!(en = "Zlib", zh = "Zlib"),
                        },
                        EnumItem {
                            key: json!("zstd"),
                            label: ui_text!(en = "Zstd", zh = "Zstd"),
                        },
                        EnumItem {
                            key: json!("snappy"),
                            label: ui_text!(en = "Snappy", zh = "Snappy"),
                        },
                    ],
                },
                default_value: Some(json!("lz4")),
                order: Some(1),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    ..Default::default()
                }),
                when: Some(vec![
                    When {
                        target: "uplink.enabled".into(),
                        operator: Operator::Eq,
                        value: json!(true),
                        effect: WhenEffect::Visible,
                    },
                    When {
                        target: "uplink.enabled".into(),
                        operator: Operator::Eq,
                        value: json!(false),
                        effect: WhenEffect::Invisible,
                    },
                ]),
            })),
            Node::Field(Box::new(Field {
                path: "uplink.producer.maxCachedTopics".into(),
                label: ui_text!(
                    en = "Maximum logical topic routes",
                    zh = "逻辑主题路由数上限"
                ),
                data_type: UiDataType::Integer,
                default_value: Some(json!(256)),
                order: Some(2),
                ui: None,
                rules: Some(Rules {
                    min: Some(RuleValue::Value(1.0)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "uplink.producer.maxPhysicalProducers".into(),
                label: ui_text!(en = "Maximum physical producers", zh = "物理生产者数量上限"),
                data_type: UiDataType::Integer,
                default_value: Some(json!(256)),
                order: Some(3),
                ui: None,
                rules: Some(Rules {
                    min: Some(RuleValue::Value(1.0)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "uplink.producer.maxCachedTopicBytes".into(),
                label: ui_text!(
                    en = "Maximum topic identity bytes",
                    zh = "主题标识总字节上限"
                ),
                data_type: UiDataType::Integer,
                default_value: Some(json!(262144)),
                order: Some(4),
                ui: None,
                rules: Some(Rules {
                    min: Some(RuleValue::Value(1.0)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "uplink.producer.closeTimeoutMs".into(),
                label: ui_text!(
                    en = "Native close timeout (ms)",
                    zh = "原生生产者关闭超时(ms)"
                ),
                data_type: UiDataType::Integer,
                default_value: Some(json!(10000)),
                order: Some(4),
                ui: None,
                rules: Some(Rules {
                    min: Some(RuleValue::Value(1.0)),
                    ..Default::default()
                }),
                when: None,
            })),
        ],
    })
}

fn build_uplink_group() -> Node {
    Node::Group(Group {
        id: "uplink".into(),
        label: ui_text!(en = "Uplink", zh = "上行"),
        description: Some(ui_text!(
            en = "Gateway -> Pulsar mappings by event kind.",
            zh = "按事件类型配置 Gateway -> Pulsar 映射。"
        )),
        collapsible: false,
        order: Some(2),
        children: vec![
            Node::Field(Box::new(Field {
                path: "uplink.enabled".into(),
                label: ui_text!(en = "Enabled", zh = "启用"),
                data_type: UiDataType::Boolean,
                default_value: Some(json!(true)),
                order: Some(1),
                ui: Some(UiProps {
                    help: Some(ui_text!(
                        en = "Master switch for all uplink mappings.",
                        zh = "上行总开关（控制所有上行映射）。"
                    )),
                    ..Default::default()
                }),
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "uplink.outboundQueueCapacity".into(),
                label: ui_text!(en = "Outbound Queue Capacity", zh = "出站队列容量"),
                data_type: UiDataType::Integer,
                default_value: Some(json!(1024)),
                order: Some(2),
                ui: Some(UiProps {
                    help: Some(ui_text!(
                        en = "Internal bounded queue capacity (handle -> publisher task). Increase this for high throughput or many topics to reduce `outbound queue rejected`.",
                        zh = "插件内部有界队列容量（handle -> publisher task）。高吞吐或 topic 很多时可适当增大，减少 `outbound queue rejected`。"
                    )),
                    ..Default::default()
                }),
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    min: Some(RuleValue::Value(1.0)),
                    ..Default::default()
                }),
                when: Some(vec![
                    When {
                        target: "uplink.enabled".into(),
                        operator: Operator::Eq,
                        value: json!(true),
                        effect: WhenEffect::Visible,
                    },
                    When {
                        target: "uplink.enabled".into(),
                        operator: Operator::Eq,
                        value: json!(false),
                        effect: WhenEffect::Invisible,
                    },
                ]),
            })),
            build_uplink_producer_group(),
            build_uplink_event_group(
                "deviceConnected",
                ui_text!(en = "Device Connected", zh = "设备上线"),
                3,
            ),
            build_uplink_event_group(
                "deviceDisconnected",
                ui_text!(en = "Device Disconnected", zh = "设备离线"),
                4,
            ),
            build_uplink_event_group("telemetry", ui_text!(en = "Telemetry", zh = "遥测"), 5),
            build_uplink_event_group("attributes", ui_text!(en = "Attributes", zh = "属性"), 6),
        ],
    })
}

fn build_downlink_group() -> Node {
    Node::Group(Group {
        id: "downlink".into(),
        label: ui_text!(en = "Downlink", zh = "下行"),
        description: Some(ui_text!(
            en = "Control success ACK waits for Core's durable operation registration, not queue admission or physical completion. Registration timeout is unconfirmed; keep the same business idempotency key. Error policy delays NACK while retaining one native message; Drop explicitly discards the rejected message.",
            zh = "控制成功 ACK 等待 Core 操作持久登记，不以进入内存队列或物理完成替代。登记超时仍为未确认，须保留同一业务幂等键。Error 策略持有一条原生消息并延迟 NACK；Drop 明确丢弃被拒绝消息。"
        )),
        collapsible: true,
        order: Some(3),
        children: vec![
            Node::Field(Box::new(Field {
                path: "downlink.enabled".into(),
                label: ui_text!(en = "Enabled", zh = "启用"),
                data_type: UiDataType::Boolean,
                default_value: Some(json!(true)),
                order: Some(1),
                ui: Some(UiProps {
                    help: Some(ui_text!(
                        en = "Master switch for downlink subscription and mappings.",
                        zh = "下行总开关（控制订阅与所有映射）。"
                    )),
                    ..Default::default()
                }),
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "downlink.maxDecodedPayloadBytes".into(),
                label: ui_text!(
                    en = "Maximum decoded payload bytes",
                    zh = "解码载荷字节上限"
                ),
                data_type: UiDataType::Integer,
                default_value: Some(json!(8388608)),
                order: Some(2),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    min: Some(RuleValue::Value(1.0)),
                    max: Some(RuleValue::Value(u32::MAX as f64)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "downlink.maxBatchMessages".into(),
                label: ui_text!(en = "Maximum batch messages", zh = "单批消息数量上限"),
                data_type: UiDataType::Integer,
                default_value: Some(json!(4096)),
                order: Some(3),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    min: Some(RuleValue::Value(1.0)),
                    max: Some(RuleValue::Value(i32::MAX as f64)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "downlink.maxZstdWindowBytes".into(),
                label: ui_text!(en = "Maximum Zstd window bytes", zh = "Zstd 窗口字节上限"),
                data_type: UiDataType::Integer,
                default_value: Some(json!(8388608)),
                order: Some(4),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    min: Some(RuleValue::Value(1024.0)),
                    max: Some(RuleValue::Value(u32::MAX as f64)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "downlink.maxPhysicalConsumers".into(),
                label: ui_text!(en = "Maximum physical consumers", zh = "物理订阅数量上限"),
                data_type: UiDataType::Integer,
                default_value: Some(json!(256)),
                order: Some(5),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    min: Some(RuleValue::Value(1.0)),
                    max: Some(RuleValue::Value(u32::MAX as f64)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "downlink.maxSubscriptionTopicBytes".into(),
                label: ui_text!(
                    en = "Maximum subscription topic bytes",
                    zh = "订阅主题名称字节上限"
                ),
                data_type: UiDataType::Integer,
                default_value: Some(json!(262144)),
                order: Some(6),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    min: Some(RuleValue::Value(1.0)),
                    max: Some(RuleValue::Value(u32::MAX as f64)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "downlink.receiverQueueSize".into(),
                label: ui_text!(en = "Consumer receive queue size", zh = "下行接收队列容量"),
                data_type: UiDataType::Integer,
                default_value: Some(json!(128)),
                order: Some(7),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    min: Some(RuleValue::Value(1.0)),
                    max: Some(RuleValue::Value(u32::MAX as f64)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "downlink.controlRegistrationTimeoutMs".into(),
                label: ui_text!(en = "Core control registration deadline (ms)", zh = "Core 控制登记期限（毫秒）"),
                data_type: UiDataType::Integer,
                default_value: Some(json!(120000)),
                order: Some(8),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    min: Some(RuleValue::Value(1.0)),
                    max: Some(RuleValue::Value(120000.0)),
                    ..Default::default()
                }),
                when: None,
            })),
            Node::Field(Box::new(Field {
                path: "downlink.negativeAckRedeliveryDelayMs".into(),
                label: ui_text!(en = "Negative acknowledgement redelivery delay (ms)", zh = "否定确认重投延迟（毫秒）"),
                data_type: UiDataType::Integer,
                default_value: Some(json!(1000)),
                order: Some(9),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    min: Some(RuleValue::Value(1.0)),
                    max: Some(RuleValue::Value(300000.0)),
                    ..Default::default()
                }),
                when: None,
            })),
            build_downlink_event_group("writePoint", ui_text!(en = "Write Point", zh = "写点"), 10),
            build_downlink_event_group(
                "commandReceived",
                ui_text!(en = "Command Received", zh = "命令下发"),
                11,
            ),
            build_downlink_event_group(
                "rpcResponseReceived",
                ui_text!(en = "RPC Response Received", zh = "RPC 响应"),
                12,
            ),
        ],
    })
}

fn build_downlink_event_group(group_key: &str, label: UiText, order: i32) -> Node {
    let downlink_enabled_path = "downlink.enabled";
    let enabled_path = format!("downlink.{group_key}.enabled");
    let topic_path = format!("downlink.{group_key}.topic");
    let payload_mode_path = format!("downlink.{group_key}.payload.mode");
    let payload_mapped_config_path = format!("downlink.{group_key}.payload.config");
    let mapped_when = mapping_visibility(downlink_enabled_path, &enabled_path);
    let payload_filter_mode_path = format!("downlink.{group_key}.payload.filter.mode");
    let payload_filter_pointer_path = format!("downlink.{group_key}.payload.filter.pointer");
    let payload_filter_key_path = format!("downlink.{group_key}.payload.filter.key");
    let payload_filter_equals_path = format!("downlink.{group_key}.payload.filter.equals");
    let ack_policy_path = format!("downlink.{group_key}.ackPolicy");
    let failure_policy_path = format!("downlink.{group_key}.failurePolicy");

    let placeholder_help = ui_text!(
        en = "Exact Pulsar subscription topic; templates and wildcards are unsupported. Control payloads must include a caller-owned idempotencyKey, independent of requestId/correlationId; broker message IDs are not business identities.",
        zh = "订阅 Pulsar 精确 Topic，不支持模板或通配符。控制负载必须包含调用方持久保留的 idempotencyKey，与 requestId/correlationId 分离；消息中间件的消息编号不是业务身份。"
    );

    Node::Group(Group {
        id: format!("downlink.{group_key}"),
        label,
        description: Some(ui_text!(
            en = "event_kind is fixed by this slot. V2 command control uses correlationId and idempotencyKey; write control uses requestId, idempotencyKey and valueType. Keep the original business key and parameters on retries.",
            zh = "event_kind 由映射槽位固定决定。V2 命令控制使用 correlationId 和 idempotencyKey；写点使用 requestId、idempotencyKey 和 valueType。重试必须保留原业务键与参数。"
        )),
        collapsible: true,
        order: Some(order),
        children: vec![
            Node::Field(Box::new(Field {
                path: enabled_path.clone(),
                label: ui_text!(en = "Enabled", zh = "启用"),
                data_type: UiDataType::Boolean,
                default_value: Some(json!(false)),
                order: Some(1),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    ..Default::default()
                }),
                when: Some(vec![
                    When {
                        target: downlink_enabled_path.into(),
                        operator: Operator::Eq,
                        value: json!(true),
                        effect: WhenEffect::Visible,
                    },
                    When {
                        target: downlink_enabled_path.into(),
                        operator: Operator::Eq,
                        value: json!(false),
                        effect: WhenEffect::Invisible,
                    },
                ]),
            })),
            Node::Field(Box::new(Field {
                path: topic_path.clone(),
                label: ui_text!(en = "Topic", zh = "Topic"),
                data_type: UiDataType::String,
                default_value: Some(json!("persistent://public/default/ng.downlink")),
                order: Some(2),
                ui: Some(UiProps {
                    help: Some(placeholder_help),
                    ..Default::default()
                }),
                rules: Some(Rules {
                    required: Some(RuleValue::WithMessage {
                        value: true,
                        message: Some(ui_text!(en = "Topic is required", zh = "Topic 必填")),
                    }),
                    min_length: Some(RuleValue::Value(1)),
                    ..Default::default()
                }),
                when: Some(vec![
                    When {
                        target: downlink_enabled_path.into(),
                        operator: Operator::Eq,
                        value: json!(true),
                        effect: WhenEffect::Visible,
                    },
                    When {
                        target: enabled_path.clone(),
                        operator: Operator::Eq,
                        value: json!(true),
                        effect: WhenEffect::Visible,
                    },
                    When {
                        target: enabled_path.clone(),
                        operator: Operator::Eq,
                        value: json!(true),
                        effect: WhenEffect::Require,
                    },
                    When {
                        target: enabled_path.clone(),
                        operator: Operator::Eq,
                        value: json!(false),
                        effect: WhenEffect::Invisible,
                    },
                    When {
                        target: downlink_enabled_path.into(),
                        operator: Operator::Eq,
                        value: json!(false),
                        effect: WhenEffect::Invisible,
                    },
                ]),
            })),
            Node::Field(Box::new(Field {
                path: payload_mode_path.clone(),
                label: ui_text!(en = "Payload Mode", zh = "Payload 模式"),
                data_type: UiDataType::Enum {
                    items: vec![
                        EnumItem {
                            key: json!("envelope_json"),
                            label: ui_text!(
                                en = "envelope_json",
                                zh = "envelope_json"
                            ),
                        },
                        EnumItem {
                            key: json!("mapped_json"),
                            label: ui_text!(en = "mapped_json", zh = "mapped_json"),
                        },
                    ],
                },
                default_value: Some(json!("envelope_json")),
                order: Some(3),
                ui: Some(UiProps {
                    help: Some(ui_text!(
                        en = "How to decode the incoming Pulsar JSON into a gateway downlink event.",
                        zh = "如何将 Pulsar 下行 JSON 解码为网关下行事件。"
                    )),
                    ..Default::default()
                }),
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    ..Default::default()
                }),
                when: Some(vec![
                    When {
                        target: downlink_enabled_path.into(),
                        operator: Operator::Eq,
                        value: json!(true),
                        effect: WhenEffect::Visible,
                    },
                    When {
                        target: enabled_path.clone(),
                        operator: Operator::Eq,
                        value: json!(true),
                        effect: WhenEffect::Visible,
                    },
                    When {
                        target: enabled_path.clone(),
                        operator: Operator::Eq,
                        value: json!(false),
                        effect: WhenEffect::Invisible,
                    },
                    When {
                        target: downlink_enabled_path.into(),
                        operator: Operator::Eq,
                        value: json!(false),
                        effect: WhenEffect::Invisible,
                    },
                ]),
            })),
            Node::Union(Union {
                order: Some(4),
                discriminator: payload_mode_path.clone(),
                mapping: vec![
                    UnionCase {
                        case_value: json!("envelope_json"),
                        children: vec![],
                    },
                    UnionCase {
                        case_value: json!("mapped_json"),
                        children: vec![
                            mapping_dialect_field(format!("downlink.{group_key}.payload.exprDialect"), mapped_when.clone()),
                            mapping_limits_field(format!("downlink.{group_key}.payload.limits"), mapped_when.clone()),
                            Node::Field(Box::new(Field {
                                path: payload_mapped_config_path.clone(),
                                label: ui_text!(en = "Mapped Fields", zh = "映射字段"),
                                data_type: UiDataType::Any,
                                default_value: Some(json!({})),
                                order: Some(1),
                                ui: Some(UiProps {
                                    help: Some(ui_text!(
                                        en = r#"Each output path requires a jq expression that returns one value. A point write can use {"requestId":".header.requestId","idempotencyKey":".header.idempotencyKey","pointId":".body.pointId","valueType":".body.valueType","value":".body.value","timestamp":".header.timestamp"}"#,
                                        zh = r#"每个输出路径对应的 jq 表达式必须返回一个值。写点可使用 {"requestId":".header.requestId","idempotencyKey":".header.idempotencyKey","pointId":".body.pointId","valueType":".body.valueType","value":".body.value","timestamp":".header.timestamp"}"#
                                    )),
                                    ..Default::default()
                                }),
                                rules: Some(Rules {
                                    required: Some(RuleValue::Value(true)),
                                    ..Default::default()
                                }),
                                // NOTE: `Union` itself has no `when`. Gate visibility by `enabled` to avoid
                                // showing mapping fields for disabled events.
                                when: Some(mapped_when),
                            })),
                            Node::Field(Box::new(Field {
                                path: payload_filter_mode_path.clone(),
                                label: ui_text!(en = "Mapped Filter Mode", zh = "映射过滤模式"),
                                data_type: UiDataType::Enum {
                                    items: vec![
                                        EnumItem { key: json!("none"), label: ui_text!(en = "None", zh = "无") },
                                        EnumItem { key: json!("json_pointer"), label: ui_text!(en = "JSON Pointer", zh = "JSON Pointer") },
                                        EnumItem { key: json!("pulsar_property"), label: ui_text!(en = "Pulsar Property", zh = "Pulsar 属性") },
                                        EnumItem { key: json!("pulsar_key"), label: ui_text!(en = "Pulsar Key", zh = "Pulsar Key") },
                                    ],
                                },
                                default_value: Some(json!("none")),
                                order: Some(2),
                                ui: Some(UiProps {
                                    help: Some(ui_text!(
                                        en = "Optional discriminator for mapped_json to avoid mapping errors when multiple routes share one topic.",
                                        zh = "mapped_json 的可选判别器：当多个事件共用一个 topic 时，避免把其它事件映射失败当成错误。"
                                    )),
                                    ..Default::default()
                                }),
                                rules: Some(Rules { required: Some(RuleValue::Value(true)), ..Default::default() }),
                                when: Some(vec![
                                    When { target: downlink_enabled_path.into(), operator: Operator::Eq, value: json!(true), effect: WhenEffect::Visible },
                                    When { target: enabled_path.clone(), operator: Operator::Eq, value: json!(true), effect: WhenEffect::Visible },
                                    When { target: enabled_path.clone(), operator: Operator::Eq, value: json!(false), effect: WhenEffect::Invisible },
                                    When { target: downlink_enabled_path.into(), operator: Operator::Eq, value: json!(false), effect: WhenEffect::Invisible },
                                ]),
                            })),
                            Node::Union(Union {
                                order: Some(3),
                                discriminator: payload_filter_mode_path.clone(),
                                mapping: vec![
                                    UnionCase { case_value: json!("none"), children: vec![] },
                                    UnionCase {
                                        case_value: json!("json_pointer"),
                                        children: vec![
                                            Node::Field(Box::new(Field {
                                                path: payload_filter_pointer_path.clone(),
                                                label: ui_text!(en = "Pointer", zh = "Pointer"),
                                                data_type: UiDataType::String,
                                                default_value: Some(json!("/event_type")),
                                                order: Some(1),
                                                ui: Some(UiProps {
                                                    help: Some(ui_text!(
                                                        en = "JSON Pointer (RFC 6901), e.g. /event_type or /event/kind",
                                                        zh = "JSON Pointer（RFC 6901），例如 /event_type 或 /event/kind"
                                                    )),
                                                    ..Default::default()
                                                }),
                                                rules: Some(Rules { required: Some(RuleValue::Value(true)), min_length: Some(RuleValue::Value(1)), ..Default::default() }),
                                                when: Some(vec![
                                                    When { target: downlink_enabled_path.into(), operator: Operator::Eq, value: json!(true), effect: WhenEffect::Visible },
                                                    When { target: enabled_path.clone(), operator: Operator::Eq, value: json!(true), effect: WhenEffect::Visible },
                                                    When { target: enabled_path.clone(), operator: Operator::Eq, value: json!(false), effect: WhenEffect::Invisible },
                                                    When { target: downlink_enabled_path.into(), operator: Operator::Eq, value: json!(false), effect: WhenEffect::Invisible },
                                                ]),
                                            })),
                                            Node::Field(Box::new(Field {
                                                path: payload_filter_equals_path.clone(),
                                                label: ui_text!(en = "Equals", zh = "等于"),
                                                data_type: UiDataType::String,
                                                default_value: None,
                                                order: Some(2),
                                                ui: None,
                                                rules: Some(Rules { required: Some(RuleValue::Value(true)), min_length: Some(RuleValue::Value(1)), ..Default::default() }),
                                                when: Some(vec![
                                                    When { target: downlink_enabled_path.into(), operator: Operator::Eq, value: json!(true), effect: WhenEffect::Visible },
                                                    When { target: enabled_path.clone(), operator: Operator::Eq, value: json!(true), effect: WhenEffect::Visible },
                                                    When { target: enabled_path.clone(), operator: Operator::Eq, value: json!(false), effect: WhenEffect::Invisible },
                                                    When { target: downlink_enabled_path.into(), operator: Operator::Eq, value: json!(false), effect: WhenEffect::Invisible },
                                                ]),
                                            })),
                                        ],
                                    },
                                    UnionCase {
                                        case_value: json!("pulsar_property"),
                                        children: vec![
                                            Node::Field(Box::new(Field {
                                                path: payload_filter_key_path.clone(),
                                                label: ui_text!(en = "Property Key", zh = "属性 Key"),
                                                data_type: UiDataType::String,
                                                default_value: Some(json!("event_type")),
                                                order: Some(1),
                                                ui: None,
                                                rules: Some(Rules { required: Some(RuleValue::Value(true)), min_length: Some(RuleValue::Value(1)), ..Default::default() }),
                                                when: Some(vec![
                                                    When { target: downlink_enabled_path.into(), operator: Operator::Eq, value: json!(true), effect: WhenEffect::Visible },
                                                    When { target: enabled_path.clone(), operator: Operator::Eq, value: json!(true), effect: WhenEffect::Visible },
                                                    When { target: enabled_path.clone(), operator: Operator::Eq, value: json!(false), effect: WhenEffect::Invisible },
                                                    When { target: downlink_enabled_path.into(), operator: Operator::Eq, value: json!(false), effect: WhenEffect::Invisible },
                                                ]),
                                            })),
                                            Node::Field(Box::new(Field {
                                                path: payload_filter_equals_path.clone(),
                                                label: ui_text!(en = "Equals", zh = "等于"),
                                                data_type: UiDataType::String,
                                                default_value: None,
                                                order: Some(2),
                                                ui: None,
                                                rules: Some(Rules { required: Some(RuleValue::Value(true)), min_length: Some(RuleValue::Value(1)), ..Default::default() }),
                                                when: Some(vec![
                                                    When { target: downlink_enabled_path.into(), operator: Operator::Eq, value: json!(true), effect: WhenEffect::Visible },
                                                    When { target: enabled_path.clone(), operator: Operator::Eq, value: json!(true), effect: WhenEffect::Visible },
                                                    When { target: enabled_path.clone(), operator: Operator::Eq, value: json!(false), effect: WhenEffect::Invisible },
                                                    When { target: downlink_enabled_path.into(), operator: Operator::Eq, value: json!(false), effect: WhenEffect::Invisible },
                                                ]),
                                            })),
                                        ],
                                    },
                                    UnionCase {
                                        case_value: json!("pulsar_key"),
                                        children: vec![Node::Field(Box::new(Field {
                                            path: payload_filter_equals_path.clone(),
                                            label: ui_text!(en = "Equals", zh = "等于"),
                                            data_type: UiDataType::String,
                                            default_value: None,
                                            order: Some(1),
                                            ui: Some(UiProps {
                                                help: Some(ui_text!(
                                                    en = "Compare Pulsar message key (partition_key).",
                                                    zh = "比较 Pulsar 消息 key（partition_key）。"
                                                )),
                                                ..Default::default()
                                            }),
                                            rules: Some(Rules { required: Some(RuleValue::Value(true)), min_length: Some(RuleValue::Value(1)), ..Default::default() }),
                                            when: Some(vec![
                                                When { target: downlink_enabled_path.into(), operator: Operator::Eq, value: json!(true), effect: WhenEffect::Visible },
                                                When { target: enabled_path.clone(), operator: Operator::Eq, value: json!(true), effect: WhenEffect::Visible },
                                                When { target: enabled_path.clone(), operator: Operator::Eq, value: json!(false), effect: WhenEffect::Invisible },
                                                When { target: downlink_enabled_path.into(), operator: Operator::Eq, value: json!(false), effect: WhenEffect::Invisible },
                                            ]),
                                        }))],
                                    },
                                ],
                            }),
                        ],
                    },
                ],
            }),
            Node::Field(Box::new(Field {
                path: ack_policy_path.clone(),
                label: ui_text!(en = "Ack Policy", zh = "Ack 策略"),
                data_type: UiDataType::Enum {
                    items: if group_key == "rpcResponseReceived" {
                        vec![
                        EnumItem {
                            key: json!("on_success"),
                            label: ui_text!(en = "On Success", zh = "成功才 Ack"),
                        },
                        EnumItem {
                            key: json!("always"),
                            label: ui_text!(en = "Always", zh = "总是 Ack"),
                        },
                        EnumItem {
                            key: json!("never"),
                            label: ui_text!(en = "Never", zh = "从不 Ack"),
                        },
                    ]
                    } else {
                        vec![EnumItem { key: json!("on_success"), label: ui_text!(en="After registration or durable refusal",zh="登记或拒绝落库后确认") }]
                    },
                },
                default_value: Some(json!("on_success")),
                order: Some(5),
                ui: Some(UiProps {
                    help: Some(ui_text!(
                        en = "Controls when to ack Pulsar messages after handling (forwarded or ignored).",
                        zh = "控制下行消息处理后（已转发或被忽略）何时 Ack。"
                    )),
                    ..Default::default()
                }),
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    ..Default::default()
                }),
                when: Some(vec![
                    When {
                        target: downlink_enabled_path.into(),
                        operator: Operator::Eq,
                        value: json!(true),
                        effect: WhenEffect::Visible,
                    },
                    When {
                        target: enabled_path.clone(),
                        operator: Operator::Eq,
                        value: json!(true),
                        effect: WhenEffect::Visible,
                    },
                    When {
                        target: enabled_path.clone(),
                        operator: Operator::Eq,
                        value: json!(false),
                        effect: WhenEffect::Invisible,
                    },
                    When {
                        target: downlink_enabled_path.into(),
                        operator: Operator::Eq,
                        value: json!(false),
                        effect: WhenEffect::Invisible,
                    },
                ]),
            })),
            Node::Field(Box::new(Field {
                path: failure_policy_path.clone(),
                label: ui_text!(en = "Failure Policy", zh = "失败策略"),
                data_type: UiDataType::Enum {
                    items: if group_key == "rpcResponseReceived" {
                        vec![
                        EnumItem {
                            key: json!("drop"),
                            label: ui_text!(en = "Drop", zh = "丢弃"),
                        },
                        EnumItem {
                            key: json!("error"),
                            label: ui_text!(en = "Error", zh = "报错"),
                        },
                    ]
                    } else {
                        vec![EnumItem { key: json!("error"), label: ui_text!(en="Keep unresolved control deliveries pending",zh="未确认的控制保留待处理") }]
                    },
                },
                default_value: Some(json!("error")),
                order: Some(6),
                ui: Some(UiProps {
                    help: Some(ui_text!(
                        en = "Control failures remain pending until registered or durably quarantined.",
                        zh = "控制消息须登记或持久隔离后才能确认，临时故障保留待处理。"
                    )),
                    ..Default::default()
                }),
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    ..Default::default()
                }),
                when: Some(vec![
                    When {
                        target: downlink_enabled_path.into(),
                        operator: Operator::Eq,
                        value: json!(true),
                        effect: WhenEffect::Visible,
                    },
                    When {
                        target: enabled_path.clone(),
                        operator: Operator::Eq,
                        value: json!(true),
                        effect: WhenEffect::Visible,
                    },
                    When {
                        target: enabled_path.clone(),
                        operator: Operator::Eq,
                        value: json!(false),
                        effect: WhenEffect::Invisible,
                    },
                    When {
                        target: downlink_enabled_path.into(),
                        operator: Operator::Eq,
                        value: json!(false),
                        effect: WhenEffect::Invisible,
                    },
                ]),
            })),
        ],
    })
}

fn build_uplink_event_group(group_key: &str, label: UiText, order: i32) -> Node {
    let uplink_enabled_path = "uplink.enabled";
    let enabled_path = format!("uplink.{group_key}.enabled");
    let topic_path = format!("uplink.{group_key}.topic");
    let key_path = format!("uplink.{group_key}.key");
    let mode_path = format!("uplink.{group_key}.payload.mode");
    let payload_mapped_config_path = format!("uplink.{group_key}.payload.config");
    let mapped_when = mapping_visibility(uplink_enabled_path, &enabled_path);

    // Only telemetry/attributes support kv / timeseries_rows payloads.
    // For deviceConnected/deviceDisconnected, keep payload modes minimal.
    let allow_kv_ts_rows = matches!(group_key, "telemetry" | "attributes");

    let placeholder_help = ui_text!(
        en = "Stable route fields only: {{app_id}} {{app_name}} {{plugin_type}} {{event_kind}} {{device_id}} {{device_name}} {{device_type}} {{channel_name}} (telemetry and attributes only)",
        zh = "路由仅支持固定标识字段：{{app_id}} {{app_name}} {{plugin_type}} {{event_kind}} {{device_id}} {{device_name}} {{device_type}} {{channel_name}}（通道名仅用于遥测和属性）"
    );

    let mut payload_mode_items: Vec<EnumItem> = vec![EnumItem {
        key: json!("envelope_json"),
        label: ui_text!(en = "envelope_json", zh = "envelope_json"),
    }];
    if allow_kv_ts_rows {
        payload_mode_items.extend([
            EnumItem {
                key: json!("kv"),
                label: ui_text!(en = "kv", zh = "kv"),
            },
            EnumItem {
                key: json!("timeseries_rows"),
                label: ui_text!(en = "timeseries_rows", zh = "timeseries_rows"),
            },
        ]);
    }
    payload_mode_items.push(EnumItem {
        key: json!("mapped_json"),
        label: ui_text!(en = "mapped_json", zh = "mapped_json"),
    });

    let mut payload_union_cases: Vec<UnionCase> = vec![UnionCase {
        case_value: json!("envelope_json"),
        children: vec![],
    }];
    if allow_kv_ts_rows {
        let include_meta_kv_path = format!("uplink.{group_key}.payload.includeMeta");
        payload_union_cases.extend([
            UnionCase {
                case_value: json!("kv"),
                children: vec![Node::Field(Box::new(Field {
                    path: include_meta_kv_path.clone(),
                    label: ui_text!(en = "Include DataType", zh = "附带DataType"),
                    data_type: UiDataType::Boolean,
                    default_value: Some(json!(false)),
                    order: Some(1),
                    ui: Some(UiProps {
                        help: Some(ui_text!(
                            en = "Values always contain complete sample metadata. This adds the configured point DataType.",
                            zh = "值始终包含完整样本元数据；开启后额外附带点位配置中的 DataType。"
                        )),
                        ..Default::default()
                    }),
                    rules: Some(Rules {
                        required: Some(RuleValue::Value(true)),
                        ..Default::default()
                    }),
                    // NOTE: `Union` itself has no `when`. Gate visibility by `enabled` to avoid
                    // showing payload fields for disabled events.
                    when: Some(vec![
                        When {
                            target: uplink_enabled_path.into(),
                            operator: Operator::Eq,
                            value: json!(true),
                            effect: WhenEffect::Visible,
                        },
                        When {
                            target: enabled_path.clone(),
                            operator: Operator::Eq,
                            value: json!(true),
                            effect: WhenEffect::Visible,
                        },
                        When {
                            target: enabled_path.clone(),
                            operator: Operator::Eq,
                            value: json!(false),
                            effect: WhenEffect::Invisible,
                        },
                        When {
                            target: uplink_enabled_path.into(),
                            operator: Operator::Eq,
                            value: json!(false),
                            effect: WhenEffect::Invisible,
                        },
                    ]),
                }))],
            },
            UnionCase {
                case_value: json!("timeseries_rows"),
                children: vec![Node::Field(Box::new(Field {
                    path: include_meta_kv_path.clone(),
                    label: ui_text!(en = "Include DataType", zh = "附带DataType"),
                    data_type: UiDataType::Boolean,
                    default_value: Some(json!(false)),
                    order: Some(1),
                    ui: Some(UiProps {
                        help: Some(ui_text!(
                            en = "Rows always contain complete sample metadata. This adds the configured point DataType.",
                            zh = "每行始终包含完整样本元数据；开启后额外附带点位配置中的 DataType。"
                        )),
                        ..Default::default()
                    }),
                    rules: Some(Rules {
                        required: Some(RuleValue::Value(true)),
                        ..Default::default()
                    }),
                    when: Some(vec![
                        When {
                            target: uplink_enabled_path.into(),
                            operator: Operator::Eq,
                            value: json!(true),
                            effect: WhenEffect::Visible,
                        },
                        When {
                            target: enabled_path.clone(),
                            operator: Operator::Eq,
                            value: json!(true),
                            effect: WhenEffect::Visible,
                        },
                        When {
                            target: enabled_path.clone(),
                            operator: Operator::Eq,
                            value: json!(false),
                            effect: WhenEffect::Invisible,
                        },
                        When {
                            target: uplink_enabled_path.into(),
                            operator: Operator::Eq,
                            value: json!(false),
                            effect: WhenEffect::Invisible,
                        },
                    ]),
                }))],
            },
        ]);
    }
    payload_union_cases.push(UnionCase {
        case_value: json!("mapped_json"),
        children: vec![
            mapping_dialect_field(format!("uplink.{group_key}.payload.exprDialect"), mapped_when.clone()),
            mapping_limits_field(format!("uplink.{group_key}.payload.limits"), mapped_when.clone()),
            Node::Field(Box::new(Field {
                path: payload_mapped_config_path.clone(),
                label: ui_text!(en = "Mapped Fields", zh = "映射字段"),
                data_type: UiDataType::Any,
                default_value: Some(json!({})),
                order: Some(1),
                ui: Some(UiProps {
                    help: Some(ui_text!(
                        en = r#"Map output paths to jq expressions. Each must return one value. Use [...] for an array. Map the device name with {"device":".device.name"}. Telemetry and attributes retain the full samples alongside mapped and sampleContract."#,
                        zh = r#"输出路径对应的 jq 表达式必须返回一个值，数组请用 [...] 构造。可用 {"device":".device.name"} 映射设备名。遥测和属性保留完整的 samples、mapped 和 sampleContract。"#
                    )),
                    ..Default::default()
                }),
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    ..Default::default()
                }),
                when: Some(mapped_when),
            })),
        ],
    });

    Node::Group(Group {
        id: format!("uplink.{group_key}"),
        label,
        description: Some(ui_text!(
            en = "event_kind is fixed by this slot. V2 command control uses correlationId and idempotencyKey; write control uses requestId, idempotencyKey and valueType. Keep the original business key and parameters on retries.",
            zh = "event_kind 由映射槽位固定决定。V2 命令控制使用 correlationId 和 idempotencyKey；写点使用 requestId、idempotencyKey 和 valueType。重试必须保留原业务键与参数。"
        )),
        collapsible: true,
        order: Some(order),
        children: vec![
            Node::Field(Box::new(Field {
                path: enabled_path.clone(),
                label: ui_text!(en = "Enabled", zh = "启用"),
                data_type: UiDataType::Boolean,
                default_value: Some(json!(false)),
                order: Some(1),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    ..Default::default()
                }),
                when: Some(vec![
                    When {
                        target: uplink_enabled_path.into(),
                        operator: Operator::Eq,
                        value: json!(true),
                        effect: WhenEffect::Visible,
                    },
                    When {
                        target: uplink_enabled_path.into(),
                        operator: Operator::Eq,
                        value: json!(false),
                        effect: WhenEffect::Invisible,
                    },
                ]),
            })),
            Node::Field(Box::new(Field {
                path: topic_path.clone(),
                label: ui_text!(en = "Topic Template", zh = "Topic 模板"),
                data_type: UiDataType::String,
                default_value: Some(json!(
                    "persistent://public/default/ng.uplink.{{event_kind}}.{{device_name}}"
                )),
                order: Some(2),
                ui: Some(UiProps {
                    help: Some(placeholder_help.clone()),
                    ..Default::default()
                }),
                rules: Some(Rules {
                    required: Some(RuleValue::WithMessage {
                        value: true,
                        message: Some(ui_text!(en = "Topic is required", zh = "Topic 必填")),
                    }),
                    ..Default::default()
                }),
                when: Some(vec![
                    When {
                        target: uplink_enabled_path.into(),
                        operator: Operator::Eq,
                        value: json!(true),
                        effect: WhenEffect::Visible,
                    },
                    When {
                        target: enabled_path.clone(),
                        operator: Operator::Eq,
                        value: json!(true),
                        effect: WhenEffect::Visible,
                    },
                    When {
                        target: enabled_path.clone(),
                        operator: Operator::Eq,
                        value: json!(true),
                        effect: WhenEffect::Require,
                    },
                    When {
                        target: enabled_path.clone(),
                        operator: Operator::Eq,
                        value: json!(false),
                        effect: WhenEffect::Invisible,
                    },
                    When {
                        target: uplink_enabled_path.into(),
                        operator: Operator::Eq,
                        value: json!(false),
                        effect: WhenEffect::Invisible,
                    },
                ]),
            })),
            Node::Field(Box::new(Field {
                path: key_path.clone(),
                label: ui_text!(en = "Message Key Template", zh = "消息 Key 模板"),
                data_type: UiDataType::String,
                default_value: Some(json!("{{device_id}}")),
                order: Some(3),
                ui: Some(UiProps {
                    help: Some(ui_text!(
                        en = "A nonempty stable key selects one physical partition for this connection attempt.",
                        zh = "必须使用非空固定标识键，在一次连接中为设备数据流选择同一物理分区。"
                    )),
                    ..Default::default()
                }),
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    ..Default::default()
                }),
                when: Some(vec![
                    When {
                        target: uplink_enabled_path.into(),
                        operator: Operator::Eq,
                        value: json!(true),
                        effect: WhenEffect::Visible,
                    },
                    When {
                        target: enabled_path.clone(),
                        operator: Operator::Eq,
                        value: json!(true),
                        effect: WhenEffect::Visible,
                    },
                    When {
                        target: enabled_path.clone(),
                        operator: Operator::Eq,
                        value: json!(false),
                        effect: WhenEffect::Invisible,
                    },
                    When {
                        target: uplink_enabled_path.into(),
                        operator: Operator::Eq,
                        value: json!(false),
                        effect: WhenEffect::Invisible,
                    },
                ]),
            })),
            Node::Field(Box::new(Field {
                path: mode_path.clone(),
                label: ui_text!(en = "Payload Mode", zh = "Payload 模式"),
                data_type: UiDataType::Enum {
                    items: payload_mode_items,
                },
                default_value: Some(json!("envelope_json")),
                order: Some(4),
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    ..Default::default()
                }),
                when: Some(vec![
                    When {
                        target: uplink_enabled_path.into(),
                        operator: Operator::Eq,
                        value: json!(true),
                        effect: WhenEffect::Visible,
                    },
                    When {
                        target: enabled_path.clone(),
                        operator: Operator::Eq,
                        value: json!(true),
                        effect: WhenEffect::Visible,
                    },
                    When {
                        target: enabled_path.clone(),
                        operator: Operator::Eq,
                        value: json!(false),
                        effect: WhenEffect::Invisible,
                    },
                    When {
                        target: uplink_enabled_path.into(),
                        operator: Operator::Eq,
                        value: json!(false),
                        effect: WhenEffect::Invisible,
                    },
                ]),
            })),
            Node::Union(Union {
                order: Some(5),
                discriminator: mode_path.clone(),
                mapping: payload_union_cases,
            }),
        ],
    })
}

/// The union selects a payload mode. The direction and the event must both be enabled.
fn mapping_visibility(master: &str, event: &str) -> Vec<When> {
    [
        (master, true, WhenEffect::Visible),
        (event, true, WhenEffect::Visible),
        (event, false, WhenEffect::Invisible),
        (master, false, WhenEffect::Invisible),
    ]
    .into_iter()
    .map(|(target, enabled, effect)| When {
        target: target.into(),
        operator: Operator::Eq,
        value: json!(enabled),
        effect,
    })
    .collect()
}

/// Only newly created forms preselect the dialect. Existing mappings need an explicit choice.
fn mapping_dialect_field(path: String, when: Vec<When>) -> Node {
    Node::Field(Box::new(Field {
        path,
        label: ui_text!(en = "Expression dialect", zh = "表达式方言"),
        data_type: UiDataType::Enum {
            items: vec![EnumItem {
                key: json!(ExprDialect::JqV1),
                label: ui_text!(en = "jq (jq_v1)", zh = "jq (jq_v1)"),
            }],
        },
        default_value: Some(json!(ExprDialect::JqV1)),
        order: Some(0),
        ui: Some(UiProps {
            help: Some(ui_text!(
                en = "Review every expression and convert it to jq before selecting jq_v1. Existing rules are never converted automatically.",
                zh = "选择 jq_v1 前，请逐条检查并改写为 jq 语法。已有规则不会自动转换。"
            )),
            ..Default::default()
        }),
        rules: Some(Rules {
            required: Some(RuleValue::Value(true)),
            ..Default::default()
        }),
        when: Some(when),
    }))
}

/// One cooperative deadline covers input preparation, all rules and output validation.
fn mapping_limits_field(path: String, when: Vec<When>) -> Node {
    Node::Field(Box::new(Field {
        path,
        label: ui_text!(en = "Mapping resource limits", zh = "映射资源上限"),
        data_type: UiDataType::Any,
        default_value: Some(json!(MappingLimits::default())),
        order: Some(4),
        ui: Some(UiProps {
            help: Some(ui_text!(
                en = "Set limits for rules, expression bytes, depth, value nodes and bytes. All rules share evalTimeoutMs (default 50 ms) per event. Checks cannot interrupt a running jq operation. Cancellation, timeout and resource failures always stop mapping.",
                zh = "限制规则数、表达式字节数、深度、值节点数和字节数。同一事件的所有规则共用 evalTimeoutMs（默认 50 毫秒）。超时检查无法抢占执行中的 jq 操作。取消、超时或资源不足时终止映射。"
            )),
            ..Default::default()
        }),
        rules: None,
        when: Some(when),
    }))
}

#[cfg(test)]
mod tests {
    use super::{build_downlink_event_group, build_uplink_event_group, Node};
    use ng_gateway_sdk::ui_text;
    use serde_json::json;
    use std::error::Error;

    /// The form must hide the dialect and limits whenever it hides the mapping editor.
    #[test]
    fn mapped_payload_fields_follow_both_enable_switches() -> Result<(), Box<dyn Error>> {
        let label = ui_text!(en = "Event", zh = "事件");
        for (direction, group) in [
            (
                "uplink",
                build_uplink_event_group("telemetry", label.clone(), 1),
            ),
            (
                "downlink",
                build_downlink_event_group("writePoint", label, 1),
            ),
        ] {
            let Node::Group(group) = group else {
                return Err("missing event group".into());
            };
            let case = group
                .children
                .iter()
                .find_map(|node| match node {
                    Node::Union(union) => union
                        .mapping
                        .iter()
                        .find(|case| case.case_value == "mapped_json"),
                    _ => None,
                })
                .ok_or("missing mapped_json case")?;
            let master = format!("{direction}.enabled");
            let event = format!("{}.enabled", group.id);
            let expected = json!([
                {"target":master,"operator":"Eq","value":true,"effect":"Visible"},
                {"target":event,"operator":"Eq","value":true,"effect":"Visible"},
                {"target":event,"operator":"Eq","value":false,"effect":"Invisible"},
                {"target":master,"operator":"Eq","value":false,"effect":"Invisible"}
            ]);
            for suffix in ["config", "exprDialect", "limits"] {
                let path = format!("{}.payload.{suffix}", group.id);
                let field = case
                    .children
                    .iter()
                    .find_map(|node| match node {
                        Node::Field(field) if field.path == path => Some(field),
                        _ => None,
                    })
                    .ok_or_else(|| format!("missing {path}"))?;
                assert_eq!(serde_json::to_value(&field.when)?, expected, "{path}");
            }
        }
        Ok(())
    }
}
