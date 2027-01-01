use ng_gateway_sdk::{
    ui_schema::{
        DriverSchemas, EnumItem, Field, Node, RuleValue, Rules, UiDataType, UiProps, Union,
        UnionCase,
    },
    ui_text,
};
use opcua_client::{services::subscriptions::PublishLimits, transport::admission::RequestSend};
use serde_json::json;

use crate::types::{OpcUaChannelConfig, SecurityMode, SecurityPolicy};

/// Build static metadata once to be embedded as JSON for the gateway UI/config
pub(super) fn build_metadata() -> DriverSchemas {
    DriverSchemas {
        channel: build_channel_nodes(),
        device: build_device_nodes(),
        point: build_point_nodes(),
        action: build_action_nodes(),
        control_restriction: None,
    }
}

/// Build channel-level configuration nodes for the OPC UA driver.
fn build_channel_nodes() -> Vec<Node> {
    vec![
        Node::Field(Box::new(Field {
            path:"serverUri".into(),label:ui_text!(en="Server Application URI",zh="服务器应用 URI"),
            data_type:UiDataType::String,default_value:None,order:Some(16),
            ui:Some(UiProps{help:Some(ui_text!(en="Must match the selected application, independent of the network address.",zh="须与选中的服务器应用身份一致，与连接地址分别核对。")),..Default::default()}),
            rules:None,when:None,
        })),
        Node::Field(Box::new(Field {
            path:"samplingIntervalMs".into(),label:ui_text!(en="Requested sampling interval (ms)",zh="申请采样周期（毫秒）"),
            data_type:UiDataType::Integer,default_value:Some(json!(OpcUaChannelConfig::default_interval())),order:Some(17),
            ui:Some(UiProps{help:Some(ui_text!(en="Zero requests the fastest available rate. The server may revise it.",zh="0 表示请求最快可用频率。实际周期由服务器协商决定。")),..Default::default()}),
            rules:Some(Rules{min:Some(RuleValue::WithMessage{value:0.0,message:None}),max:Some(RuleValue::WithMessage{value:86_400_000.0,message:None}),..Default::default()}),when:None,
        })),
        Node::Field(Box::new(Field {
            path:"publishingIntervalMs".into(),label:ui_text!(en="Requested publishing interval (ms)",zh="申请发布周期（毫秒）"),
            data_type:UiDataType::Integer,default_value:Some(json!(OpcUaChannelConfig::default_interval())),order:Some(18),ui:None,
            rules:Some(Rules{min:Some(RuleValue::WithMessage{value:1.0,message:None}),max:Some(RuleValue::WithMessage{value:86_400_000.0,message:None}),..Default::default()}),when:None,
        })),
        Node::Field(Box::new(Field {
            path:"monitoredQueueSize".into(),label:ui_text!(en="Requested data queue size",zh="申请监视项队列长度"),
            data_type:UiDataType::Integer,default_value:Some(json!(OpcUaChannelConfig::default_queue())),order:Some(19),
            ui:Some(UiProps{help:Some(ui_text!(en="A queue of one retains only the latest notification.",zh="队列长度为 1 时只保留最新通知。")),..Default::default()}),
            rules:Some(Rules{min:Some(RuleValue::WithMessage{value:1.0,message:None}),max:Some(RuleValue::WithMessage{value:65535.0,message:None}),..Default::default()}),when:None,
        })),
        Node::Field(Box::new(Field {
            path:"discardOldest".into(),label:ui_text!(en="Discard oldest on overflow",zh="队满时丢弃最早的通知"),
            data_type:UiDataType::Boolean,default_value:Some(json!(OpcUaChannelConfig::default_discard())),order:Some(20),ui:None,rules:None,when:None,
        })),
        Node::Field(Box::new(Field {
            path: "maxPendingServiceRequests".into(),
            label: ui_text!(en = "Pending Service Limit", zh = "未完成普通服务请求数"),
            data_type: UiDataType::Integer,
            default_value: Some(json!(RequestSend::DEFAULT_SERVICE_LIMIT.get())),
            order: Some(15),
            ui: None,
            rules: Some(Rules {
                min: Some(RuleValue::WithMessage { value: 2.0, message: None }),
                max: Some(RuleValue::WithMessage { value: OpcUaChannelConfig::MAX_PENDING_SERVICE_REQUESTS as f64, message: None }),
                ..Default::default()
            }),
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "maxPendingPublishRequests".into(),
            label: ui_text!(en = "Publish Window", zh = "未完成Publish请求数"),
            data_type: UiDataType::Integer,
            default_value: Some(json!(PublishLimits::DEFAULT_MAX_PENDING_REQUESTS.get())),
            order: Some(14),
            ui: None,
            rules: Some(Rules {
                min: Some(RuleValue::WithMessage { value: 1.0, message: None }),
                max: Some(RuleValue::WithMessage { value: 64.0, message: None }),
                ..Default::default()
            }),
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "maxConcurrentReads".into(),
            label: ui_text!(en = "Read Window", zh = "单轮并发读取数"),
            data_type: UiDataType::Integer,
            default_value: Some(json!(4)),
            order: Some(13),
            ui: None,
            rules: Some(Rules {
                min: Some(RuleValue::WithMessage { value: 1.0, message: None }),
                max: Some(RuleValue::WithMessage { value: 64.0, message: None }),
                ..Default::default()
            }),
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "applicationName".into(),
            label: ui_text!(en = "Application Name", zh = "应用名称"),
            data_type: UiDataType::String,
            default_value: None,
            order: Some(1),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: Some(ui_text!(
                        en = "Application Name is required",
                        zh = "应用名称是必填项"
                    )),
                }),
                min_length: Some(RuleValue::WithMessage {
                    value: 1,
                    message: Some(ui_text!(en = "Must not be empty", zh = "不能为空")),
                }),
                ..Default::default()
            }),
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "applicationUri".into(),
            label: ui_text!(en = "Application URI", zh = "应用 URI"),
            data_type: UiDataType::String,
            default_value: None,
            order: Some(2),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: Some(ui_text!(
                        en = "Application URI is required",
                        zh = "应用 URI 是必填项"
                    )),
                }),
                min_length: Some(RuleValue::WithMessage {
                    value: 1,
                    message: Some(ui_text!(en = "Must not be empty", zh = "不能为空")),
                }),
                ..Default::default()
            }),
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "url".into(),
            label: ui_text!(en = "Endpoint URL", zh = "服务器地址"),
            data_type: UiDataType::String,
            default_value: None,
            order: Some(3),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: Some(ui_text!(en = "URL is required", zh = "地址是必填项")),
                }),
                // Basic URL check (schema://host:port/path?)
                pattern: Some(RuleValue::WithMessage {
                    value: "^opc[.]tcp://.+$".to_string(),
                    message: Some(ui_text!(en = "Enter a valid URL", zh = "请输入有效的 URL")),
                }),
                ..Default::default()
            }),
            when: None,
        })),
        // Auth selector
        Node::Field(Box::new(Field {
            path: "auth.kind".into(),
            label: ui_text!(en = "Auth Type", zh = "认证方式"),
            data_type: UiDataType::Enum {
                items: vec![
                    EnumItem {
                        key: json!("anonymous"),
                        label: ui_text!(en = "Anonymous", zh = "匿名"),
                    },
                    EnumItem {
                        key: json!("userPassword"),
                        label: ui_text!(en = "User & Password", zh = "用户名密码"),
                    },
                    EnumItem {
                        key: json!("issuedToken"),
                        label: ui_text!(en = "Issued Token", zh = "颁发令牌"),
                    },
                    EnumItem {
                        key: json!("certificate"),
                        label: ui_text!(en = "Certificate", zh = "证书"),
                    },
                ],
            },
            default_value: Some(json!("anonymous")),
            order: Some(4),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: None,
                }),
                ..Default::default()
            }),
            when: None,
        })),
        Node::Union(Union {
            order: Some(5),
            discriminator: "auth.kind".into(),
            mapping:["anonymous","userPassword","issuedToken","certificate"].into_iter().map(|kind|UnionCase{
                case_value:json!(kind),
                children:if kind=="anonymous"{Vec::new()}else{vec![Node::Field(Box::new(Field{
                    path:"auth.credentialRef".into(),
                    label:ui_text!(en="Local credential reference (SHA-256)",zh="本机凭据引用（SHA-256）"),
                    data_type:UiDataType::String,default_value:None,order:Some(1),ui:None,
                    rules:Some(Rules{
                        required:Some(RuleValue::WithMessage{value:true,message:None}),
                        pattern:Some(RuleValue::WithMessage{value:"^[0-9a-f]{64}$".into(),
                            message:Some(ui_text!(en="Use a local reference, never enter a secret",zh="请使用本机引用，不要输入口令或密钥"))}),
                        ..Default::default()
                    }),when:None,
                }))]},
            }).collect(),
        }),
        // Security
        Node::Field(Box::new(Field {
            path: "securityPolicy".into(),
            label: ui_text!(en = "Security Policy", zh = "安全策略"),
            data_type: UiDataType::Enum {
                items: vec![
                    EnumItem {
                        key: json!(SecurityPolicy::None as u16),
                        label: ui_text!(en = "None", zh = "无"),
                    },
                    EnumItem {
                        key: json!(SecurityPolicy::Basic256Sha256 as u16),
                        label: ui_text!(en = "Basic256Sha256", zh = "Basic256Sha256"),
                    },
                    EnumItem {
                        key: json!(SecurityPolicy::Aes128Sha256RsaOaep as u16),
                        label: ui_text!(en = "Aes128Sha256RsaOaep", zh = "Aes128Sha256RsaOaep"),
                    },
                    EnumItem {
                        key: json!(SecurityPolicy::Aes256Sha256RsaPss as u16),
                        label: ui_text!(en = "Aes256Sha256RsaPss", zh = "Aes256Sha256RsaPss"),
                    },
                ],
            },
            default_value: Some(json!(SecurityPolicy::Basic256Sha256 as u16)),
            order: Some(6),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: None,
                }),
                ..Default::default()
            }),
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "securityMode".into(),
            label: ui_text!(en = "Security Mode", zh = "安全模式"),
            data_type: UiDataType::Enum {
                items: vec![
                    EnumItem {
                        key: json!(SecurityMode::None as u16),
                        label: ui_text!(en = "None", zh = "无"),
                    },
                    EnumItem {
                        key: json!(SecurityMode::Sign as u16),
                        label: ui_text!(en = "Sign", zh = "签名"),
                    },
                    EnumItem {
                        key: json!(SecurityMode::SignAndEncrypt as u16),
                        label: ui_text!(en = "SignAndEncrypt", zh = "签名加密"),
                    },
                ],
            },
            default_value: Some(json!(SecurityMode::SignAndEncrypt as u16)),
            order: Some(7),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: None,
                }),
                ..Default::default()
            }),
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "trustedServerCerts".into(),
            label: ui_text!(en = "Trusted Server Certificates", zh = "受信服务器证书"),
            data_type: UiDataType::Any,
            default_value: Some(json!([])),
            order: Some(8),
            ui: Some(UiProps {
                help: Some(ui_text!(
                    en = "Required for Sign or SignAndEncrypt and must be empty for None. JSON array of exact server application certificate pins in PEM or base64 DER form. Unknown certificates are rejected and recorded in this channel's rejected store; an operator must inspect and explicitly add the correct certificate before reconnecting.",
                    zh = "Sign 或 SignAndEncrypt 必填，None 模式必须为空。填写服务器应用实例证书的 PEM 或 base64 DER 列表（JSON 数组），按证书精确固定。未知证书会被拒绝并记录在此通道的 rejected 目录；操作员核对后需明确加入配置再重连。"
                )),
                ..Default::default()
            }),
            rules: None,
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "sessionTimeout".into(),
            label: ui_text!(en = "Session Timeout", zh = "会话超时"),
            data_type: UiDataType::Integer,
            default_value: Some(json!(30_000)),
            order: Some(9),
            ui: Some(UiProps {
                help: Some(ui_text!(en = "Unit：Milliseconds", zh = "单位：毫秒")),
                ..Default::default()
            }),
            rules: Some(Rules {
                min: Some(RuleValue::WithMessage {
                    value: 1000.0,
                    message: None,
                }),
                ..Default::default()
            }),
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "maxFailedKeepAliveCount".into(),
            label: ui_text!(en = "Max Failed Keep Alive Count", zh = "最大失败保活次数"),
            data_type: UiDataType::Integer,
            default_value: Some(json!(3)),
            order: Some(10),
            ui: None,
            rules: Some(Rules {
                min: Some(RuleValue::WithMessage {
                    value: 1.0,
                    message: None,
                }),
                ..Default::default()
            }),
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "keepAliveInterval".into(),
            label: ui_text!(en = "Keep-alive Interval", zh = "保活间隔"),
            data_type: UiDataType::Integer,
            default_value: Some(json!(30_000)),
            order: Some(11),
            ui: Some(UiProps {
                help: Some(ui_text!(en = "Unit：Milliseconds", zh = "单位：毫秒")),
                ..Default::default()
            }),
            rules: Some(Rules {
                min: Some(RuleValue::WithMessage {
                    value: 1000.0,
                    message: None,
                }),
                ..Default::default()
            }),
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "subscribeBatchSize".into(),
            label: ui_text!(en = "Subscribe Batch Size", zh = "订阅批量大小"),
            data_type: UiDataType::Integer,
            default_value: Some(json!(256)),
            order: Some(12),
            ui: None,
            rules: Some(Rules {
                min: Some(RuleValue::WithMessage {
                    value: 1.0,
                    message: None,
                }),
                max: Some(RuleValue::WithMessage {
                    value: 1024.0,
                    message: None,
                }),
                ..Default::default()
            }),
            when: None,
        })),
    ]
}

/// Build device-level configuration nodes for the OPC UA driver.
fn build_device_nodes() -> Vec<Node> {
    vec![]
}

/// Build point-level configuration nodes for the OPC UA driver.
fn build_point_nodes() -> Vec<Node> {
    vec![Node::Field(Box::new(Field {
        path: "nodeId".into(),
        label: ui_text!(en = "Stable Node ID", zh = "稳定节点 ID"),
        data_type: UiDataType::String,
        default_value: None,
        order: Some(1),
        ui: Some(UiProps {
            help: Some(ui_text!(en = "Use nsu=NamespaceURI;s=NodeName. Nonzero ns=N must be replaced with an engineering-verified namespace URI. Namespace-zero IDs such as i=13 remain valid.", zh = "使用 nsu=命名空间URI;s=节点名称。非零 ns=N 必须经工程核实改为 URI；命名空间零可用 i=13。")),
            ..Default::default()
        }),
        rules: Some(Rules {
            required: Some(RuleValue::WithMessage {
                value: true,
                message: None,
            }),
            min_length: Some(RuleValue::WithMessage {
                value: 1,
                message: None,
            }),
            ..Default::default()
        }),
        when: None,
    }))]
}

/// Build action-level configuration nodes for the OPC UA driver.
fn build_action_nodes() -> Vec<Node> {
    vec![Node::Field(Box::new(Field {
        path: "nodeId".into(),
        label: ui_text!(en = "Stable Node ID", zh = "稳定节点 ID"),
        data_type: UiDataType::String,
        default_value: None,
        order: Some(1),
        ui: Some(UiProps {
            help: Some(ui_text!(en = "Use nsu=NamespaceURI;s=NodeName. Nonzero ns=N must be replaced with an engineering-verified namespace URI. Namespace-zero IDs such as i=13 remain valid.", zh = "使用 nsu=命名空间URI;s=节点名称。非零 ns=N 必须经工程核实改为 URI；命名空间零可用 i=13。")),
            ..Default::default()
        }),
        rules: Some(Rules {
            required: Some(RuleValue::WithMessage {
                value: true,
                message: None,
            }),
            min_length: Some(RuleValue::WithMessage {
                value: 1,
                message: None,
            }),
            ..Default::default()
        }),
        when: None,
    }))]
}
