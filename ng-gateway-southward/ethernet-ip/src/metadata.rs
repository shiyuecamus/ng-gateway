use ng_gateway_sdk::{
    ui_schema::{DriverSchemas, Field, Node, RuleValue, Rules, UiDataType, UiProps},
    ui_text,
};
use serde_json::json;

/// Build static metadata once to be embedded as JSON for the gateway UI/config.
pub(super) fn build_metadata() -> DriverSchemas {
    DriverSchemas {
        channel: build_channel_nodes(),
        device: build_device_nodes(),
        point: build_tag_nodes(),
        action: build_tag_nodes(),
    }
}

/// Build channel-level configuration nodes for the Ethernet/IP driver.
fn build_channel_nodes() -> Vec<Node> {
    let mut nodes = vec![
        Node::Field(Box::new(Field {
            path: "controllerProfile".into(),
            label: ui_text!(en = "Controller service contract", zh = "控制器服务契约"),
            data_type: UiDataType::Enum { items: vec![
                ng_gateway_sdk::ui_schema::EnumItem { key:json!("logix5000"), label:ui_text!(en = "Logix5000 symbolic services", zh = "Logix5000 符号服务") },
                ng_gateway_sdk::ui_schema::EnumItem { key:json!("countedScalar"), label:ui_text!(en = "Counted scalar tags, single requests", zh = "计数字符串标量服务（单项请求）") },
            ] },
            rules: Some(Rules { required:Some(RuleValue::Value(true)), ..Rules::default() }),
            default_value:None, order:Some(0), ui:None, when:None,
        })),
        Node::Field(Box::new(Field {
            path: "host".into(),
            label: ui_text!(en = "Host", zh = "主机"),
            data_type: UiDataType::String,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: Some(ui_text!(
                        en = "Host is required",
                        zh = "主机是必填项"
                    )),
                }),
                ..Default::default()
            }),
            default_value: None,
            order: Some(1),
            ui: None,
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "port".into(),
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
            default_value: Some(json!(44818)),
            order: Some(2),
            ui: None,
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "timeout".into(),
            label: ui_text!(en = "Timeout (ms)", zh = "超时时间 (ms)"),
            data_type: UiDataType::Integer,
            rules: Some(Rules {
                min: Some(RuleValue::WithMessage {
                    value: 1.0,
                    message: Some(ui_text!(
                        en = "Timeout must be positive",
                        zh = "超时时间必须大于0"
                    )),
                }),
                max: Some(RuleValue::Value(3_600_000.0)),
                ..Default::default()
            }),
            default_value: Some(json!(2000)),
            order: Some(3),
            ui: None,
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "poolSize".into(),
            label: ui_text!(en = "Connection Pool Size", zh = "连接池大小"),
            data_type: UiDataType::Integer,
            rules: Some(Rules {
                min: Some(RuleValue::WithMessage {
                    value: 1.0,
                    message: Some(ui_text!(
                        en = "Pool size must be at least 1",
                        zh = "连接池大小至少为1"
                    )),
                }),
                max: Some(RuleValue::WithMessage {
                    value: 32.0,
                    message: Some(ui_text!(
                        en = "Pool size must not exceed 32",
                        zh = "连接池大小不能超过32"
                    )),
                }),
                ..Default::default()
            }),
            default_value: Some(json!(1)),
            order: Some(5),
            ui: None,
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "backplaneSlot".into(),
            label: ui_text!(en = "Backplane slot (optional)", zh = "背板插槽（可选）"),
            data_type: UiDataType::Integer,
            default_value: None,
            order: Some(4),
            ui: None,
            rules: Some(Rules {
                min: Some(RuleValue::WithMessage {
                    value: 0.0,
                    message: Some(ui_text!(
                        en = "Slot must be non-negative",
                        zh = "插槽号必须是非负数"
                    )),
                }),
                max: Some(RuleValue::WithMessage {
                    value: 255.0,
                    message: Some(ui_text!(
                        en = "Slot must be less than 256",
                        zh = "插槽号必须小于256"
                    )),
                }),
                ..Default::default()
            }),
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "messageMode".into(),
            label: ui_text!(en = "Message mode", zh = "消息方式"),
            data_type: UiDataType::Enum { items: vec![
                ng_gateway_sdk::ui_schema::EnumItem { key: json!("unconnectedSend"), label: ui_text!(en = "Unconnected Send", zh = "经连接管理器发送") },
                ng_gateway_sdk::ui_schema::EnumItem { key: json!("directCip"), label: ui_text!(en = "Direct CIP", zh = "直接 CIP") },
            ] },
            default_value: Some(json!("unconnectedSend")),
            order: Some(6),
            ui: Some(UiProps { help: Some(ui_text!(en = "Choose the mode supported by the PLC. Writes never switch modes and retry automatically; Direct CIP cannot carry any backplane route, including slot zero. Controls are excluded across the entire verified PLC, including native tag aliases.", zh = "按 PLC 支持选择；写入失败不会自动换方式重发。直接 CIP 不能使用背板路径，包括插槽零。同一物理 PLC 的控制请求会依次处理，结果未确认时会阻止新的控制，以覆盖 PLC 内部标签别名。")), ..Default::default() }),
            rules: Some(Rules { required: Some(RuleValue::Value(true)), ..Default::default() }),
            when: None,
        })),
    ];
    nodes.push(Node::Field(Box::new(Field {
        path: "stringEncoding".into(), label: ui_text!(en = "String encoding", zh = "字符串编码"),
        data_type: UiDataType::Enum { items: vec![
            ng_gateway_sdk::ui_schema::EnumItem { key:json!("latin1"), label:ui_text!(en="ISO-8859-1",zh="ISO-8859-1") },
            ng_gateway_sdk::ui_schema::EnumItem { key:json!("utf8"), label:ui_text!(en="UTF-8",zh="UTF-8") },
            ng_gateway_sdk::ui_schema::EnumItem { key:json!("ascii"), label:ui_text!(en="ASCII",zh="ASCII") },
        ] }, default_value:Some(json!("latin1")), order:Some(7),
        rules:Some(Rules { required:Some(RuleValue::Value(true)), ..Default::default() }),
        ui:Some(UiProps { help:Some(ui_text!(en="Match the PLC program's octet interpretation. UTF-8 requires an explicit engineering agreement; invalid characters are rejected without replacement.",zh="应与 PLC 程序的字节解释一致。UTF-8 需工程上明确约定；无法表示的字符会拒绝，不自动替换。")), ..Default::default() }), when:None,
    })));
    for (index, (path, label, maximum)) in [
        (
            "vendorId",
            ui_text!(en = "Expected vendor ID", zh = "预期厂商 ID"),
            65535.0,
        ),
        (
            "deviceType",
            ui_text!(en = "Expected device type", zh = "预期设备类型"),
            65535.0,
        ),
        (
            "productCode",
            ui_text!(en = "Expected product code", zh = "预期产品代码"),
            65535.0,
        ),
        (
            "revisionMajor",
            ui_text!(en = "Expected major revision", zh = "预期主版本"),
            255.0,
        ),
        (
            "revisionMinor",
            ui_text!(en = "Expected minor revision", zh = "预期次版本"),
            255.0,
        ),
        (
            "serialNumber",
            ui_text!(en = "Expected serial number", zh = "预期序列号"),
            4294967295.0,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        nodes.push(Node::Field(Box::new(Field {
            path: format!("controllerIdentity.{path}"),
            label,
            data_type: UiDataType::Integer,
            rules: Some(Rules {
                required: Some(RuleValue::Value(true)),
                min: Some(RuleValue::Value(0.0)),
                max: Some(RuleValue::Value(maximum)),
                ..Rules::default()
            }),
            default_value: None,
            order: Some(20 + index as i32),
            ui: None,
            when: None,
        })));
    }
    for (index, (path, label, default, min, max)) in [
        (
            "maxStringBytes",
            ui_text!(en = "Encoded string byte limit", zh = "字符串编码字节上限"),
            255u64,
            1.0,
            Some(65535.0),
        ),
        (
            "batchSize",
            ui_text!(en = "Read services per batch", zh = "每批读取服务数"),
            50u64,
            1.0,
            Some(65535.0),
        ),
        (
            "maxPoints",
            ui_text!(en = "Points per collection", zh = "单次采集点位上限"),
            4096,
            1.0,
            None,
        ),
        (
            "maxResponseBytes",
            ui_text!(en = "Response body bytes", zh = "原生响应体字节上限"),
            65535,
            8.0,
            Some(65535.0),
        ),
        (
            "maxVariableBytes",
            ui_text!(
                en = "Complete native variable payload bytes",
                zh = "完整原生变量载荷字节上限"
            ),
            65535,
            1.0,
            None,
        ),
        (
            "maxMetadataBytes",
            ui_text!(
                en = "CIP qualification and metadata bytes per operation/cache",
                zh = "CIP 单次类型确认及连接缓存元数据字节上限"
            ),
            1024 * 1024,
            1.0,
            None,
        ),
        (
            "maxMetadataEntries",
            ui_text!(
                en = "CIP metadata entry/work limit",
                zh = "CIP 元数据条目及检查数量上限"
            ),
            16_384,
            1.0,
            None,
        ),
        (
            "maxMetadataExchanges",
            ui_text!(
                en = "CIP qualification exchanges per operation",
                zh = "CIP 单次类型确认及元数据交换次数上限"
            ),
            256,
            1.0,
            None,
        ),
        (
            "maxPendingBytes",
            ui_text!(en = "Collection staging bytes", zh = "单次采集暂存字节上限"),
            8 * 1024 * 1024,
            8.0,
            None,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        nodes.push(Node::Field(Box::new(Field {
            path: path.into(),
            label,
            data_type: UiDataType::Integer,
            default_value: Some(json!(default)),
            order: Some(8 + index as i32),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::Value(true)),
                min: Some(RuleValue::Value(min)),
                max: max.map(RuleValue::Value),
                ..Default::default()
            }),
            when: None,
        })));
    }
    nodes
}

/// Build device-level configuration nodes for the Ethernet/IP driver.
fn build_device_nodes() -> Vec<Node> {
    vec![]
}

/// Build point/action-input tag interpretation fields from the same schema owner.
fn build_tag_nodes() -> Vec<Node> {
    vec![Node::Field(Box::new(Field {
        path:"tagName".into(),label:ui_text!(en="Tag Name",zh="标签名称"),data_type:UiDataType::String,
        default_value:None,order:Some(1),ui:None,when:None,
        rules:Some(Rules {required:Some(RuleValue::Value(true)),..Default::default()}),
    })),Node::Field(Box::new(Field {
        path:"addressKind".into(),label:ui_text!(en="Address interpretation",zh="地址解释"),
        data_type:UiDataType::Enum {items:vec![
            ng_gateway_sdk::ui_schema::EnumItem {key:json!("scalar"),label:ui_text!(en="Atomic scalar or explicit integer bit",zh="原子标量或显式整数位")},
            ng_gateway_sdk::ui_schema::EnumItem {key:json!("packedBooleanElement"),label:ui_text!(en="Logix DWORD-packed BOOL element",zh="Logix DWORD 打包 BOOL 元素")},
        ]},default_value:None,order:Some(2),rules:None,when:None,
        ui:Some(UiProps {help:Some(ui_text!(en="Boolean array elements require an explicit choice. Packed mode maps the logical index to its DWORD and uses atomic bit writes. Whole-array writes are not exposed.",zh="布尔数组元素必须明确选择布局。打包模式将逻辑下标定位到对应 DWORD，并以原子位操作写入；不提供整数组写入。")),..Default::default()}),
    }))]
}
