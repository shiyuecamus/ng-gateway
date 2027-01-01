use super::config::CommunicationConfig;
use ng_gateway_sdk::{
    ui_schema::{
        EnumItem, Field, Group, Node, Operator, PluginConfigSchemas, RuleValue, Rules, UiDataType,
        Union, UnionCase, When, WhenEffect,
    },
    ui_text,
};
use serde_json::json;

/// Build static metadata once to be embedded as JSON for the gateway UI/config
pub(super) fn build_metadata() -> PluginConfigSchemas {
    vec![
        // Connection group
        Node::Group(Group {
            id: "connection".into(),
            label: ui_text!(en = "Connection", zh = "连接"),
            description: Some(ui_text!(
                en = "Sub-device actions use RPC params {idempotencyKey, issuedAt, parameters}. Point writes use method ng.point.write and params {idempotencyKey, issuedAt, pointKey, value}. Persistent QoS 1 is required. Keep the original RFC 3339 issuedAt and business key across retries. ThingsBoard data.id only correlates replies. accepted=true returns the durable operation ID and current state, not physical success. Shared attributes never trigger field writes.",
                zh = "子设备动作使用 RPC params {idempotencyKey, issuedAt, parameters}；点写入使用 method=ng.point.write 和 params {idempotencyKey, issuedAt, pointKey, value}。仅持久会话 QoS 1 开放控制。重试必须保留原 RFC 3339 签发时间和业务键。ThingsBoard data.id 仅用于回包关联。accepted=true 只返回持久操作号和当时状态，不表示现场执行成功。共享属性更新不会触发现场写入。"
            )),
            collapsible: false,
            order: Some(1),
            children: vec![
                // Mode selector matches serde(tag = \"mode\") of ConnectionConfig
                Node::Field(Box::new(Field {
                    path: "connection.mode".into(),
                    label: ui_text!(en = "Mode", zh = "模式"),
                    data_type: UiDataType::Enum {
                        items: vec![
                            EnumItem { key: json!("none"), label: ui_text!(en = "No Auth", zh = "无认证") },
                            EnumItem { key: json!("username_password"), label: ui_text!(en = "Username / Password", zh = "用户名/密码") },
                            EnumItem { key: json!("token"), label: ui_text!(en = "Access Token", zh = "访问令牌") },
                            EnumItem { key: json!("x509_certificate"), label: ui_text!(en = "X.509 Certificate", zh = "X.509证书") },
                            EnumItem { key: json!("provision"), label: ui_text!(en = "Provision", zh = "注册") },
                        ],
                    },
                    default_value: Some(json!("token")),
                    order: Some(1),
                    ui: None,
                    rules: Some(Rules {
                        required: Some(RuleValue::WithMessage {
                            value: true,
                            message: Some(ui_text!(en = "Mode is required", zh = "模式是必填项")),
                        }),
                        ..Default::default()
                    }),
                    when: None,
                })),
                // Per-mode fields
                Node::Union(Union {
                    order: Some(2),
                    discriminator: "connection.mode".into(),
                    mapping: vec![
                        // None
                        UnionCase {
                            case_value: json!("none"),
                            children: vec![
                                Node::Field(Box::new(Field {
                                    path: "connection.host".into(),
                                    label: ui_text!(en = "Host", zh = "主机"),
                                    data_type: UiDataType::String,
                                    default_value: None,
                                    order: Some(1),
                                    ui: None,
                                    rules: Some(Rules {
                                        required: Some(RuleValue::WithMessage {
                                            value: true,
                                            message: Some(ui_text!(en = "Host is required", zh = "主机是必填项")),
                                        }),
                                        // Hostname (RFC-1123 labels, no leading/trailing hyphen) OR IPv4
                                        pattern: Some(RuleValue::WithMessage {
                                            value: "^(?:(?:[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?)(?:\\.(?:[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?))*|(?:(?:25[0-5]|2[0-4]\\d|1\\d\\d|[1-9]?\\d)\\.){3}(?:25[0-5]|2[0-4]\\d|1\\d\\d|[1-9]?\\d))$".to_string(),
                                            message: Some(ui_text!(
                                                en = "Enter a valid IPv4 address or hostname (no schema/port)",
                                                zh = "请输入有效的 IPv4 或主机名（不含协议和端口）"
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
                                    default_value: Some(json!(1883)),
                                    order: Some(2),
                                    ui: None,
                                    rules: Some(Rules {
                                        required: Some(RuleValue::WithMessage {
                                            value: true,
                                            message: Some(ui_text!(en = "Port is required", zh = "端口是必填项")),
                                        }),
                                        min: Some(RuleValue::WithMessage { value: 1.0, message: None }),
                                        max: Some(RuleValue::WithMessage { value: 65535.0, message: None }),
                                        ..Default::default()
                                    }),
                                    when: None,
                                })),
                                Node::Field(Box::new(Field {
                                    path: "connection.client_id".into(),
                                    label: ui_text!(en = "Client ID", zh = "客户端ID"),
                                    data_type: UiDataType::String,
                                    default_value: None,
                                    order: Some(3),
                                    ui: None,
                                    rules: None,
                                    when: None,
                                })),
                            ],
                        },
                        // Username/Password
                        UnionCase {
                            case_value: json!("username_password"),
                            children: vec![
                                Node::Field(Box::new(Field {
                                    path: "connection.host".into(),
                                    label: ui_text!(en = "Host", zh = "主机"),
                                    data_type: UiDataType::String,
                                    default_value: None,
                                    order: Some(1),
                                    ui: None,
                                    rules: Some(Rules {
                                        required: Some(RuleValue::WithMessage {
                                            value: true,
                                            message: Some(ui_text!(en = "Host is required", zh = "主机是必填项")),
                                        }),
                                        pattern: Some(RuleValue::WithMessage {
                                            value: "^(?:(?:[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?)(?:\\.(?:[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?))*|(?:(?:25[0-5]|2[0-4]\\d|1\\d\\d|[1-9]?\\d)\\.){3}(?:25[0-5]|2[0-4]\\d|1\\d\\d|[1-9]?\\d))$".to_string(),
                                            message: Some(ui_text!(
                                                en = "Enter a valid IPv4 address or hostname (no schema/port)",
                                                zh = "请输入有效的 IPv4 或主机名（不含协议和端口）"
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
                                    default_value: Some(json!(1883)),
                                    order: Some(2),
                                    ui: None,
                                    rules: Some(Rules {
                                        required: Some(RuleValue::WithMessage {
                                            value: true,
                                            message: Some(ui_text!(en = "Port is required", zh = "端口是必填项")),
                                        }),
                                        min: Some(RuleValue::Value(1.0)),
                                        max: Some(RuleValue::Value(65535.0)),
                                        ..Default::default()
                                    }),
                                    when: None,
                                })),
                                Node::Field(Box::new(Field {
                                    path: "connection.client_id".into(),
                                    label: ui_text!(en = "Client ID", zh = "客户端ID"),
                                    data_type: UiDataType::String,
                                    default_value: None,
                                    order: Some(3),
                                    ui: None,
                                    rules: None,
                                    when: None,
                                })),
                                Node::Field(Box::new(Field {
                                    path: "connection.username".into(),
                                    label: ui_text!(en = "Username", zh = "用户名"),
                                    data_type: UiDataType::String,
                                    default_value: None,
                                    order: Some(4),
                                    ui: None,
                                    rules: Some(Rules {
                                        required: Some(RuleValue::WithMessage {
                                            value: true,
                                            message: Some(ui_text!(en = "Username is required", zh = "用户名是必填项")),
                                        }),
                                        ..Default::default()
                                    }),
                                    when: None,
                                })),
                                Node::Field(Box::new(Field {
                                    path: "connection.password".into(),
                                    label: ui_text!(en = "Password", zh = "密码"),
                                    data_type: UiDataType::String,
                                    default_value: None,
                                    order: Some(5),
                                    ui: None,
                                    rules: Some(Rules {
                                        required: Some(RuleValue::WithMessage {
                                            value: true,
                                            message: Some(ui_text!(en = "Password is required", zh = "密码是必填项")),
                                        }),
                                        ..Default::default()
                                    }),
                                    when: None,
                                })),
                            ],
                        },
                        // Token
                        UnionCase {
                            case_value: json!("token"),
                            children: vec![
                                Node::Field(Box::new(Field {
                                    path: "connection.host".into(),
                                    label: ui_text!(en = "Host", zh = "主机"),
                                    data_type: UiDataType::String,
                                    default_value: None,
                                    order: Some(1),
                                    ui: None,
                                    rules: Some(Rules {
                                        required: Some(RuleValue::WithMessage {
                                            value: true,
                                            message: Some(ui_text!(en = "Host is required", zh = "主机是必填项")),
                                        }),
                                        pattern: Some(RuleValue::WithMessage {
                                            value: "^(?:(?:[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?)(?:\\.(?:[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?))*|(?:(?:25[0-5]|2[0-4]\\d|1\\d\\d|[1-9]?\\d)\\.){3}(?:25[0-5]|2[0-4]\\d|1\\d\\d|[1-9]?\\d))$".to_string(),
                                            message: Some(ui_text!(
                                                en = "Enter a valid IPv4 address or hostname (no schema/port)",
                                                zh = "请输入有效的 IPv4 或主机名（不含协议和端口）"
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
                                    default_value: Some(json!(1883)),
                                    order: Some(2),
                                    ui: None,
                                    rules: Some(Rules {
                                        required: Some(RuleValue::WithMessage {
                                            value: true,
                                            message: Some(ui_text!(en = "Port is required", zh = "端口是必填项")),
                                        }),
                                        min: Some(RuleValue::Value(1.0)),
                                        max: Some(RuleValue::Value(65535.0)),
                                        ..Default::default()
                                    }),
                                    when: None,
                                })),
                                Node::Field(Box::new(Field {
                                    path: "connection.client_id".into(),
                                    label: ui_text!(en = "Client ID", zh = "客户端ID"),
                                    data_type: UiDataType::String,
                                    default_value: None,
                                    order: Some(3),
                                    ui: None,
                                    rules: None,
                                    when: None,
                                })),
                                Node::Field(Box::new(Field {
                                    path: "connection.access_token".into(),
                                    label: ui_text!(en = "Access Token", zh = "访问令牌"),
                                    data_type: UiDataType::String,
                                    default_value: None,
                                    order: Some(4),
                                    ui: None,
                                    rules: Some(Rules {
                                        required: Some(RuleValue::WithMessage {
                                            value: true,
                                            message: Some(ui_text!(en = "Access Token is required", zh = "访问令牌是必填项")),
                                        }),
                                        ..Default::default()
                                    }),
                                    when: None,
                                })),
                            ],
                        },
                        // X.509 Certificate
                        UnionCase {
                            case_value: json!("x509_certificate"),
                            children: vec![
                                Node::Field(Box::new(Field {
                                    path: "connection.host".into(),
                                    label: ui_text!(en = "Host", zh = "主机"),
                                    data_type: UiDataType::String,
                                    default_value: None,
                                    order: Some(1),
                                    ui: None,
                                    rules: Some(Rules {
                                        required: Some(RuleValue::WithMessage {
                                            value: true,
                                            message: Some(ui_text!(en = "Host is required", zh = "主机是必填项")),
                                        }),
                                        pattern: Some(RuleValue::WithMessage {
                                            value: "^(?:(?:[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?)(?:\\.(?:[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?))*|(?:(?:25[0-5]|2[0-4]\\d|1\\d\\d|[1-9]?\\d)\\.){3}(?:25[0-5]|2[0-4]\\d|1\\d\\d|[1-9]?\\d))$".to_string(),
                                            message: Some(ui_text!(
                                                en = "Enter a valid IPv4 address or hostname (no schema/port)",
                                                zh = "请输入有效的 IPv4 或主机名（不含协议和端口）"
                                            )),
                                        }),
                                        ..Default::default()
                                    }),
                                    when: None,
                                })),
                                Node::Field(Box::new(Field {
                                    path: "connection.tls_port".into(),
                                    label: ui_text!(en = "TLS Port", zh = "TLS端口(X.509)"),
                                    data_type: UiDataType::Integer,
                                    default_value: Some(json!(8883)),
                                    order: Some(2),
                                    ui: None,
                                    rules: Some(Rules {
                                        required: Some(RuleValue::WithMessage {
                                            value: true,
                                            message: Some(ui_text!(en = "TLS Port is required", zh = "TLS端口是必填项")),
                                        }),
                                        min: Some(RuleValue::Value(1.0)),
                                        max: Some(RuleValue::Value(65535.0)),
                                        ..Default::default()
                                    }),
                                    when: None,
                                })),
                                Node::Field(Box::new(Field {
                                    path: "connection.client_id".into(),
                                    label: ui_text!(en = "Client ID", zh = "客户端ID"),
                                    data_type: UiDataType::String,
                                    default_value: None,
                                    order: Some(3),
                                    ui: None,
                                    rules: None,
                                    when: None,
                                })),
                                Node::Field(Box::new(Field {
                                    path: "connection.cert_path".into(),
                                    label: ui_text!(en = "Certificate Path (PEM)", zh = "证书"),
                                    data_type: UiDataType::String,
                                    default_value: None,
                                    order: Some(4),
                                    ui: None,
                                    rules: Some(Rules {
                                        required: Some(RuleValue::WithMessage {
                                            value: true,
                                            message: Some(ui_text!(en = "Certificate is required", zh = "证书是必填项")),
                                        }),
                                        ..Default::default()
                                    }),
                                    when: None,
                                })),
                                Node::Field(Box::new(Field {
                                    path: "connection.private_key_path".into(),
                                    label: ui_text!(en = "Private Key Path (PEM)", zh = "私钥"),
                                    data_type: UiDataType::String,
                                    default_value: None,
                                    order: Some(5),
                                    ui: None,
                                    rules: Some(Rules {
                                        required: Some(RuleValue::WithMessage {
                                            value: true,
                                            message: Some(ui_text!(en = "Private Key is required", zh = "私钥是必填项")),
                                        }),
                                        ..Default::default()
                                    }),
                                    when: None,
                                })),
                            ],
                        },
                        // Provision
                        UnionCase {
                            case_value: json!("provision"),
                            children: vec![
                                // Provision method and hint on ports
                                Node::Field(Box::new(Field {
                                    path: "connection.provision_method".into(),
                                    label: ui_text!(en = "Provision Method", zh = "注册方式"),
                                    data_type: UiDataType::Enum {
                                        items: vec![
                                            EnumItem {
                                                key: json!("ACCESS_TOKEN"),
                                                label: ui_text!(en = "Access Token", zh = "访问令牌")
                                            },
                                            EnumItem {
                                                key: json!("MQTT_BASIC"),
                                                label: ui_text!(en = "Username / Password", zh = "用户名/密码")
                                            },
                                            EnumItem {
                                                key: json!("X509_CERTIFICATE"),
                                                label: ui_text!(en = "X.509 Certificate", zh = "X.509证书")
                                            },
                                        ],
                                    },
                                    default_value: Some(json!("ACCESS_TOKEN")),
                                    order: Some(1),
                                    ui: None,
                                    rules: Some(Rules {
                                        required: Some(RuleValue::WithMessage {
                                            value: true,
                                            message: Some(ui_text!(en = "Provision Method is required", zh = "注册方式是必填项")),
                                        }),
                                        ..Default::default()
                                    }),
                                    when: None,
                                })),
                                Node::Field(Box::new(Field {
                                    path: "connection.host".into(),
                                    label: ui_text!(en = "Provision Host", zh = "注册主机"),
                                    data_type: UiDataType::String,
                                    default_value: None,
                                    order: Some(2),
                                    ui: None,
                                    rules: Some(Rules {
                                        required: Some(RuleValue::WithMessage {
                                            value: true,
                                            message: Some(ui_text!(en = "Provision Host is required", zh = "注册主机是必填项")),
                                        }),
                                        pattern: Some(RuleValue::WithMessage {
                                            value: "^(?:(?:[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?)(?:\\.(?:[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?))*|(?:(?:25[0-5]|2[0-4]\\d|1\\d\\d|[1-9]?\\d)\\.){3}(?:25[0-5]|2[0-4]\\d|1\\d\\d|[1-9]?\\d))$".to_string(),
                                            message: Some(ui_text!(
                                                en = "Enter a valid IPv4 address or hostname (no schema/port)",
                                                zh = "请输入有效的 IPv4 或主机名（不含协议和端口）"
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
                                    default_value: Some(json!(1883)),
                                    order: Some(3),
                                    ui: None,
                                    rules: Some(Rules {
                                        required: Some(RuleValue::WithMessage {
                                            value: true,
                                            message: Some(ui_text!(en = "Port is required", zh = "端口是必填项")),
                                        }),
                                        min: Some(RuleValue::Value(1.0)),
                                        max: Some(RuleValue::Value(65535.0)),
                                        ..Default::default()
                                    }),
                                    when: None,
                                })),
                                Node::Field(Box::new(Field {
                                    path: "connection.tls_port".into(),
                                    label: ui_text!(en = "TLS Port", zh = "TLS端口"),
                                    data_type: UiDataType::Integer,
                                    default_value: Some(json!(8883)),
                                    order: Some(4),
                                    ui: None,
                                    rules: Some(Rules {
                                        min: Some(RuleValue::Value(1.0)),
                                        max: Some(RuleValue::Value(65535.0)),
                                        ..Default::default()
                                    }),
                                    when: None,
                                })),
                                Node::Field(Box::new(Field {
                                    path:"connection.cert_path".into(),label:ui_text!(en="Local Client Certificate Path",zh="本地客户端证书路径"),data_type:UiDataType::String,default_value:None,order:Some(5),ui:None,
                                    rules:Some(Rules {required:Some(RuleValue::Value(true)),..Default::default()}),
                                    when:Some(vec![When {target:"connection.provision_method".into(),operator:Operator::Eq,value:json!("X509_CERTIFICATE"),effect:WhenEffect::If}]),
                                })),
                                Node::Field(Box::new(Field {
                                    path:"connection.private_key_path".into(),label:ui_text!(en="Local Private Key Path",zh="本地私钥路径"),data_type:UiDataType::String,default_value:None,order:Some(5),ui:None,
                                    rules:Some(Rules {required:Some(RuleValue::Value(true)),..Default::default()}),
                                    when:Some(vec![When {target:"connection.provision_method".into(),operator:Operator::Eq,value:json!("X509_CERTIFICATE"),effect:WhenEffect::If}]),
                                })),
                                Node::Field(Box::new(Field {
                                    path: "connection.timeout_ms".into(),
                                    label: ui_text!(en = "Request Timeout", zh = "请求超时"),
                                    data_type: UiDataType::Integer,
                                    default_value: Some(json!(30000)),
                                    order: Some(5),
                                    ui: None,
                                    rules: Some(Rules {
                                        required: Some(RuleValue::WithMessage {
                                            value: true,
                                            message: Some(ui_text!(en = "Request Timeout is required", zh = "请求超时是必填项")),
                                        }),
                                        min: Some(RuleValue::Value(1000.0)),
                                        max: Some(RuleValue::Value(600000.0)),
                                        ..Default::default()
                                    }),
                                    when: None,
                                })),
                                Node::Field(Box::new(Field {
                                    path: "connection.max_retries".into(),
                                    label: ui_text!(en = "Max Retries", zh = "最大重试次数"),
                                    data_type: UiDataType::Integer,
                                    default_value: Some(json!(3)),
                                    order: Some(6),
                                    ui: None,
                                    rules: Some(Rules {
                                        required: Some(RuleValue::WithMessage {
                                            value: true,
                                            message: Some(ui_text!(en = "Max Retries is required", zh = "最大重试次数是必填项")),
                                        }),
                                        min: Some(RuleValue::Value(0.0)),
                                        max: Some(RuleValue::Value(1000.0)),
                                        ..Default::default()
                                    }),
                                    when: None,
                                })),
                                Node::Field(Box::new(Field {
                                    path: "connection.retry_delay_ms".into(),
                                    label: ui_text!(en = "Retry Delay", zh = "重试间隔"),
                                    data_type: UiDataType::Integer,
                                    default_value: Some(json!(10000)),
                                    order: Some(7),
                                    ui: None,
                                    rules: Some(Rules {
                                        required: Some(RuleValue::WithMessage {
                                            value: true,
                                            message: Some(ui_text!(en = "Retry Delay is required", zh = "重试间隔是必填项")),
                                        }),
                                        min: Some(RuleValue::Value(100.0)),
                                        max: Some(RuleValue::Value(600000.0)),
                                        ..Default::default()
                                    }),
                                    when: None,
                                })),
                                Node::Field(Box::new(Field {
                                    path: "connection.provision_device_key".into(),
                                    label: ui_text!(en = "Provision Key", zh = "注册Key"),
                                    data_type: UiDataType::String,
                                    default_value: None,
                                    order: Some(8),
                                    ui: None,
                                    rules: Some(Rules {
                                        required: Some(RuleValue::WithMessage {
                                            value: true,
                                            message: Some(ui_text!(en = "Provision Device Key is required", zh = "注册设备Key是必填项")),
                                        }),
                                        ..Default::default()
                                    }),
                                    when: None,
                                })),
                                Node::Field(Box::new(Field {
                                    path: "connection.provision_device_secret".into(),
                                    label: ui_text!(en = "Provision Secret", zh = "注册Secret"),
                                    data_type: UiDataType::String,
                                    default_value: None,
                                    order: Some(9),
                                    ui: None,
                                    rules: Some(Rules {
                                        required: Some(RuleValue::WithMessage {
                                            value: true,
                                            message: Some(ui_text!(en = "Provision Secret is required", zh = "注册Secret是必填项")),
                                        }),
                                        ..Default::default()
                                    }),
                                    when: None,
                                })),
                            ],
                        },
                    ],
                }),
            ],
        }),
        Node::Group(Group {id:"transport".into(),label:ui_text!(en="Verified Transport",zh="验证传输"),description:Some(ui_text!(en="CA and server name are always verified. X.509 uses a local certificate/key; provisioning sends only its public certificate. TLS/credential/endpoint changes take effect on new attempts and may require an explicit persistent-session reset. Provision credentials are bound to endpoint/profile/local material; legacy or uncertain records require verified migration or an explicit platform and app reset, never automatic registration replay. Pre-provisioned credentials must match the selected method.",zh="始终验证 CA 和服务名。X.509 使用本地证书/私钥；注册仅发送公钥证书。TLS、凭证和端点更改在新连接生效，持久会话可能需要显式重置。注册凭据绑定端点、profile 和本地材料；旧格式或未知结果须核实迁移，或显式重置平台及应用记录，禁止自动重复注册。预注册凭据须与所选方式一致。")),collapsible:false,order:Some(2),children:vec![
            Node::Field(Box::new(Field {path:"communication.transport.tls".into(),label:ui_text!(en="Enable TLS (automatic for X.509)",zh="启用 TLS（X.509 自动强制）"),data_type:UiDataType::Boolean,default_value:Some(json!(false)),order:Some(1),ui:None,rules:None,when:None})),
            Node::Field(Box::new(Field {path:"communication.transport.ca_path".into(),label:ui_text!(en="CA PEM path (unset uses system trust)",zh="CA PEM 路径（未配置时使用系统信任）"),data_type:UiDataType::String,default_value:Some(json!(null)),order:Some(2),ui:None,rules:None,when:None})),
            Node::Field(Box::new(Field {path:"communication.transport.server_name".into(),label:ui_text!(en="Verified TLS Server Name (default is host)",zh="TLS 验证服务名（默认主机名）"),data_type:UiDataType::String,default_value:Some(json!(null)),order:Some(3),ui:None,rules:None,when:None})),
            Node::Field(Box::new(Field {path:"communication.transport.max_material_bytes".into(),label:ui_text!(en="Maximum Certificate Material Bytes",zh="证书材料字节上限"),data_type:UiDataType::Integer,default_value:Some(json!(1048576)),order:Some(4),ui:None,rules:Some(Rules {required:Some(RuleValue::Value(true)),min:Some(RuleValue::Value(256.0)),max:Some(RuleValue::Value(16777216.0)),..Default::default()}),when:None})),
            Node::Field(Box::new(Field {path:"communication.transport.max_certificates".into(),label:ui_text!(en="Maximum Certificates",zh="证书数量上限"),data_type:UiDataType::Integer,default_value:Some(json!(1024)),order:Some(5),ui:None,rules:Some(Rules {required:Some(RuleValue::Value(true)),min:Some(RuleValue::Value(1.0)),max:Some(RuleValue::Value(8192.0)),..Default::default()}),when:None})),
            Node::Field(Box::new(Field {path:"communication.transport.max_resolved_addresses".into(),label:ui_text!(en="Maximum Resolved Addresses",zh="DNS 地址数量上限"),data_type:UiDataType::Integer,default_value:Some(json!(16)),order:Some(6),ui:None,rules:Some(Rules {required:Some(RuleValue::Value(true)),min:Some(RuleValue::Value(1.0)),max:Some(RuleValue::Value(64.0)),..Default::default()}),when:None})),
            Node::Field(Box::new(Field {path:"communication.transport.tls_buffer_bytes".into(),label:ui_text!(en="TLS Buffered Bytes",zh="TLS 缓冲字节上限"),data_type:UiDataType::Integer,default_value:Some(json!(65536)),order:Some(7),ui:None,rules:Some(Rules {required:Some(RuleValue::Value(true)),min:Some(RuleValue::Value(16384.0)),max:Some(RuleValue::Value(1048576.0)),..Default::default()}),when:None})),
        ]}),
        // Communication group
        Node::Group(Group {
            id: "communication".into(),
            label: ui_text!(en = "Communication", zh = "通信"),
            description: None,
            collapsible: false,
            order: Some(2),
            children: vec![
                Node::Field(Box::new(Field {
                    path: "communication.message_format".into(),
                    label: ui_text!(en = "Message Format", zh = "消息格式"),
                    data_type: UiDataType::Enum {
                        items: vec![
                            EnumItem {
                                key: json!("json"),
                                label: ui_text!(en = "JSON", zh = "JSON")
                            },
                            EnumItem {
                                key: json!("protobuf"),
                                label: ui_text!(en = "Protobuf", zh = "Protobuf")
                            },
                        ],
                    },
                    default_value: Some(json!("json")),
                    order: Some(1),
                    ui: None,
                    rules: Some(Rules {
                        required: Some(RuleValue::WithMessage {
                            value: true,
                            message: Some(ui_text!(en = "Message Format is required", zh = "消息格式是必填项")),
                        }),
                        ..Default::default()
                    }),
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "communication.qos".into(),
                    label: ui_text!(en = "QoS", zh = "QoS"),
                    data_type: UiDataType::Integer,
                    default_value: Some(json!(1)),
                    order: Some(2),
                    ui: None,
                    rules: Some(Rules {
                        required: Some(RuleValue::WithMessage {
                            value: true,
                            message: Some(ui_text!(en = "QoS is required", zh = "QoS是必填项")),
                        }),
                        min: Some(RuleValue::Value(0.0)),
                        max: Some(RuleValue::Value(2.0)),
                        ..Default::default()
                    }),
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "communication.retain_messages".into(),
                    label: ui_text!(en = "Retain Messages", zh = "保留消息"),
                    data_type: UiDataType::Boolean,
                    default_value: Some(json!(false)),
                    order: Some(3),
                    ui: None,
                    rules: Some(Rules {
                        required: Some(RuleValue::WithMessage {
                            value: true,
                            message: Some(ui_text!(en = "Retain Messages is required", zh = "保留消息是必填项")),
                        }),
                        ..Default::default()
                    }),
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "communication.max_payload_bytes".into(),
                    label: ui_text!(en = "Max Payload Bytes", zh = "最大消息体字节数"),
                    data_type: UiDataType::Integer,
                    // Default aligns with code: 9KB headroom under common 10KB broker limit.
                    default_value: Some(json!(9 * 1024)),
                    order: Some(4),
                    ui: None,
                    rules: Some(Rules {
                        required: Some(RuleValue::WithMessage {
                            value: true,
                            message: Some(ui_text!(
                                en = "Max Payload Bytes is required",
                                zh = "最大消息体字节数是必填项"
                            )),
                        }),
                        min: Some(RuleValue::WithMessage {
                            value: 256.0,
                            message: Some(ui_text!(
                                en = "Too small; must be >= 256",
                                zh = "过小；必须 >= 256"
                            )),
                        }),
                        max: Some(RuleValue::WithMessage {
                            value: 1024.0 * 1024.0,
                            message: Some(ui_text!(
                                en = "Too large; must be <= 1 MiB",
                                zh = "过大；必须 <= 1 MiB"
                            )),
                        }),
                        ..Default::default()
                    }),
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "communication.keep_alive".into(),
                    label: ui_text!(en = "Keep Alive", zh = "保活"),
                    data_type: UiDataType::Integer,
                    default_value: Some(json!(60)),
                    order: Some(5),
                    ui: None,
                    rules: Some(Rules {
                        required: Some(RuleValue::WithMessage {
                            value: true,
                            message: Some(ui_text!(en = "Keep Alive is required", zh = "保活是必填项")),
                        }),
                        min: Some(RuleValue::Value(5.0)),
                        max: Some(RuleValue::Value(3600.0)),
                        ..Default::default()
                    }),
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "communication.clean_session".into(),
                    label: ui_text!(en = "Clean Session", zh = "清理会话"),
                    data_type: UiDataType::Boolean,
                    default_value: Some(json!(false)),
                    order: Some(6),
                    ui: None,
                    rules: Some(Rules {
                        required: Some(RuleValue::WithMessage {
                            value: true,
                            message: Some(ui_text!(en = "Clean Session is required", zh = "清理会话是必填项")),
                        }),
                        ..Default::default()
                    }),
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path:"communication.control_registration_timeout_ms".into(),
                    label:ui_text!(en="Control registration timeout (ms)",zh="控制登记超时（毫秒）"),
                    data_type:UiDataType::Integer,
                    default_value:Some(json!(CommunicationConfig::default().control_registration_timeout_ms)),
                    order:Some(11),ui:None,when:None,
                    rules:Some(Rules{min:Some(RuleValue::Value(1.0)),max:Some(RuleValue::Value(120000.0)),..Default::default()}),
                })),
                Node::Field(Box::new(Field {
                    path: "communication.outbound_queue_capacity".into(),
                    label: ui_text!(en = "Outstanding Data Deliveries", zh = "未确认数据投递上限"),
                    data_type: UiDataType::Integer,
                    default_value: Some(json!(CommunicationConfig::default().outbound_queue_capacity)),
                    order: Some(7),
                    ui: None,
                    rules: Some(Rules {
                        required: Some(RuleValue::Value(true)),
                        min: Some(RuleValue::Value(1.0)),

                        ..Default::default()
                    }),
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "communication.reply_queue_capacity".into(),
                    label: ui_text!(en = "Outstanding RPC Replies", zh = "未确认 RPC 回复上限"),
                    data_type: UiDataType::Integer,
                    default_value: Some(json!(CommunicationConfig::default().reply_queue_capacity)),
                    order: Some(8),
                    ui: None,
                    rules: Some(Rules {
                        required: Some(RuleValue::Value(true)),
                        min: Some(RuleValue::Value(1.0)),

                        ..Default::default()
                    }),
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "communication.publish_inflight_capacity".into(),
                    label: ui_text!(en = "Data Publish Window", zh = "数据发布窗口"),
                    data_type: UiDataType::Integer,
                    default_value: Some(json!(CommunicationConfig::default().publish_inflight_capacity)),
                    order: Some(9),
                    ui: None,
                    rules: Some(Rules {
                        required: Some(RuleValue::Value(true)),
                        min: Some(RuleValue::Value(1.0)),
                        max: Some(RuleValue::Value(65534.0)),
                        ..Default::default()
                    }),
                    when: None,
                })),
                Node::Field(Box::new(Field {
                    path: "communication.max_incoming_packet_bytes".into(),
                    label: ui_text!(en = "Incoming Frame Body Bytes", zh = "接收帧体字节上限"),
                    data_type: UiDataType::Integer,
                    default_value: Some(json!(CommunicationConfig::default().max_incoming_packet_bytes)),
                    order: Some(10),
                    ui: None,
                    rules: Some(Rules {
                        required: Some(RuleValue::Value(true)),
                        min: Some(RuleValue::Value(1.0)),
                        max: Some(RuleValue::Value(268435455.0)),
                        ..Default::default()
                    }),
                    when: None,
                })),
            ],
        }),
    ]
}
