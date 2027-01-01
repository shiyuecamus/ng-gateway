use crate::types::{McFrame, McSeries};
use ng_gateway_sdk::{
    ui_schema::{
        ChannelProfile, ChannelValues, DriverSchemas, EnumItem, Field, Node, RuleValue, Rules,
        UiDataType,
    },
    ui_text,
};
use serde_json::json;

/// Build static metadata once to be embedded as JSON for the gateway UI/config.
///
/// This schema defines the editable `driver_config` fields for MC channels,
/// points and actions in the web console.
pub(super) fn build_metadata() -> DriverSchemas {
    DriverSchemas {
        channel: build_channel_nodes(),
        device: build_device_nodes(),
        point: build_point_nodes(),
        action: build_point_nodes(),
        control_restriction: None,
    }
}

/// Build channel-level configuration nodes for the MC driver.
fn build_channel_nodes() -> Vec<Node> {
    let route = |index: usize| ChannelProfile {
        field: "frame".into(),
        cases: McFrame::ALL
            .into_iter()
            .map(|frame| {
                (
                    json!(frame),
                    ChannelValues::Intervals(frame.route_ranges()[index].to_vec()),
                )
            })
            .collect(),
        message: ui_text!(
            en = "The selected frame does not support this route",
            zh = "当前帧格式不支持该路由参数"
        ),
    };
    vec![
        // Host
        Node::Field(Box::new(Field {
            path: "host".into(),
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
        // Port
        Node::Field(Box::new(Field {
            path: "port".into(),
            label: ui_text!(en = "Port", zh = "端口"),
            data_type: UiDataType::Integer,
            default_value: Some(json!(5001)),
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
        // PLC Series
        Node::Field(Box::new(Field {
            path: "series".into(),
            label: ui_text!(en = "PLC Series", zh = "PLC 系列"),
            data_type: UiDataType::Enum {
                items: vec![
                    EnumItem {
                        key: json!("a"),
                        label: ui_text!(en = "A", zh = "A 系列"),
                    },
                    EnumItem {
                        key: json!("qnA"),
                        label: ui_text!(en = "QnA", zh = "QnA 系列"),
                    },
                    EnumItem {
                        key: json!("qL"),
                        label: ui_text!(en = "Q/L", zh = "Q/L 系列"),
                    },
                    EnumItem {
                        key: json!("iQR"),
                        label: ui_text!(en = "iQ-R", zh = "iQ-R 系列"),
                    },
                ],
            },
            default_value: Some(json!("qnA")),
            order: Some(3),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: Some(ui_text!(
                        en = "PLC series is required",
                        zh = "PLC 系列是必填项"
                    )),
                }),
                ..Default::default()
            }),
            when: None,
        })),
        Node::Field(Box::new(Field {
            path: "frame".into(), label: ui_text!(en = "Binary Frame", zh = "二进制帧"),
            data_type: UiDataType::Enum { items: vec![ EnumItem { key: json!("1e"), label: ui_text!(en = "1E Binary", zh = "1E 二进制") }, EnumItem { key: json!("3e"), label: ui_text!(en = "3E Binary", zh = "3E 二进制") }, EnumItem { key: json!("4e"), label: ui_text!(en = "4E Binary", zh = "4E 二进制") } ] }, default_value: Some(json!("3e")), order: Some(4), ui: None,
            rules: Some(Rules {
                channel_profile: Some(ChannelProfile {
                    field:"series".into(),
                    cases:McSeries::ALL.into_iter().map(|series| (json!(series),ChannelValues::Choices(series.frames().iter().map(|f|json!(f)).collect()))).collect(),
                    message:ui_text!(en="Choose a frame supported by this PLC series",zh="请选择该 PLC 系列支持的帧格式"),
                }),
                required: Some(RuleValue::Value(true)), ..Default::default() }), when: None,
        })),
        Node::Field(Box::new(Field {
            path: "maxPointsPerBatch".into(), label: ui_text!(en = "Batch Point Cap", zh = "批次点数上限"),
            data_type: UiDataType::Integer, default_value: None, order: Some(5), ui: None,
            rules: Some(Rules {
                channel_profile: Some(ChannelProfile {
                    field:"series".into(),
                    cases:McSeries::ALL.into_iter().map(|series| (json!(series),ChannelValues::Intervals(vec![[1,u32::from(series.widths().0)]]))).collect(),
                    message:ui_text!(en="Batch size exceeds the limit for this PLC series",zh="批次点数超过该 PLC 系列的上限"),
                }),
                min: Some(RuleValue::Value(1.0)), max: Some(RuleValue::Value(960.0)), ..Default::default() }), when: None,
        })),
        Node::Field(Box::new(Field {
            path: "maxBytesPerFrame".into(), label: ui_text!(en = "Full Frame Bytes", zh = "完整帧字节上限"),
            data_type: UiDataType::Integer, default_value: Some(json!(4096)), order: Some(6), ui: None,
            rules: Some(Rules { min: Some(RuleValue::Value(32.0)), max: Some(RuleValue::Value(65535.0)), ..Default::default() }), when: None,
        })),
        Node::Field(Box::new(Field {
            path: "connectionCount".into(), label: ui_text!(en = "TCP Connections", zh = "TCP 连接数"),
            data_type: UiDataType::Integer, default_value: Some(json!(1)), order: Some(7), ui: None,
            rules: Some(Rules { min: Some(RuleValue::Value(1.0)), max: Some(RuleValue::Value(64.0)), ..Default::default() }), when: None,
        })),
        Node::Field(Box::new(Field {
            path: "route.network".into(), label: ui_text!(en = "Network Number", zh = "网络号"),
            data_type: UiDataType::Integer, default_value: Some(json!(0)), order: Some(8), ui: None,
            rules: Some(Rules {
                channel_profile: Some(route(0)),
                min: Some(RuleValue::Value(0.0)), max: Some(RuleValue::Value(255.0)), ..Default::default() }), when: None,
        })),
        Node::Field(Box::new(Field {
            path: "route.pc".into(), label: ui_text!(en = "PC Number", zh = "PC 号"),
            data_type: UiDataType::Integer, default_value: Some(json!(255)), order: Some(9), ui: None,
            rules: Some(Rules {
                channel_profile: Some(route(1)),
                min: Some(RuleValue::Value(0.0)), max: Some(RuleValue::Value(255.0)), ..Default::default() }), when: None,
        })),
        Node::Field(Box::new(Field {
            path: "route.moduleIo".into(), label: ui_text!(en = "Module I/O Number", zh = "模块 I/O 号"),
            data_type: UiDataType::Integer, default_value: Some(json!(1023)), order: Some(10), ui: None,
            rules: Some(Rules {
                channel_profile: Some(route(2)),
                min: Some(RuleValue::Value(0.0)), max: Some(RuleValue::Value(65535.0)), ..Default::default() }), when: None,
        })),
        Node::Field(Box::new(Field {
            path: "route.station".into(), label: ui_text!(en = "Module Station Number", zh = "模块站号"),
            data_type: UiDataType::Integer, default_value: Some(json!(0)), order: Some(11), ui: None,
            rules: Some(Rules {
                channel_profile: Some(route(3)),
                min: Some(RuleValue::Value(0.0)), max: Some(RuleValue::Value(255.0)), ..Default::default() }), when: None,
        })),
        Node::Field(Box::new(Field {
            path: "monitoringTimer".into(), label: ui_text!(en = "PLC Monitoring Timer (250 ms)", zh = "PLC 监视定时器（250 ms）"),
            data_type: UiDataType::Integer, default_value: Some(json!(16)), order: Some(12), ui: None,
            rules: Some(Rules { min: Some(RuleValue::Value(1.0)), max: Some(RuleValue::Value(65535.0)), ..Default::default() }), when: None,
        })),
        Node::Field(Box::new(Field {
            path: "maxOperationItems".into(), label: ui_text!(en = "Operation Item Cap", zh = "单次操作点数上限"),
            data_type: UiDataType::Integer, default_value: Some(json!(4096)), order: Some(13), ui: None,
            rules: Some(Rules { min: Some(RuleValue::Value(1.0)), ..Default::default() }), when: None,
        })),
        Node::Field(Box::new(Field {
            path: "maxOperationBytes".into(), label: ui_text!(en = "Operation Native Byte Cap", zh = "单次操作原生数据字节上限"),
            data_type: UiDataType::Integer, default_value: Some(json!(8388608)), order: Some(14), ui: None,
            rules: Some(Rules { min: Some(RuleValue::Value(1.0)), ..Default::default() }), when: None,
        })),
        Node::Field(Box::new(Field {
            path: "maxOperationFrames".into(), label: ui_text!(en = "Operation Frame Cap", zh = "单次操作帧数上限"),
            data_type: UiDataType::Integer, default_value: Some(json!(4096)), order: Some(15), ui: None,
            rules: Some(Rules { min: Some(RuleValue::Value(1.0)), ..Default::default() }), when: None,
        })),
        Node::Field(Box::new(Field {
            path: "requestQueueCapacity".into(), label: ui_text!(en = "Requests per Connection", zh = "单连接请求容量"),
            data_type: UiDataType::Integer, default_value: Some(json!(64)), order: Some(16), ui: None,
            rules: Some(Rules { min: Some(RuleValue::Value(1.0)), ..Default::default() }), when: None,
        })),
        Node::Field(Box::new(Field {
            path: "maxQueuedBytes".into(), label: ui_text!(en = "Queued Bytes per Connection", zh = "单连接排队字节上限"),
            data_type: UiDataType::Integer, default_value: Some(json!(1048576)), order: Some(17), ui: None,
            rules: Some(Rules { min: Some(RuleValue::Value(32.0)), max: Some(RuleValue::Value(4294967295.0)), ..Default::default() }), when: None,
        })),
    ]
}

/// Build device-level configuration nodes for the MC driver.
fn build_device_nodes() -> Vec<Node> {
    vec![]
}

/// Build point-level configuration nodes for the MC driver.
fn build_point_nodes() -> Vec<Node> {
    vec![
        // MC logical address
        Node::Field(Box::new(Field {
            path: "address".into(),
            label: ui_text!(en = "MC Address", zh = "MC 地址"),
            data_type: UiDataType::String,
            default_value: None,
            order: Some(1),
            ui: None,
            rules: Some(Rules {
                required: Some(RuleValue::WithMessage {
                    value: true,
                    message: Some(ui_text!(en = "Address is required", zh = "地址是必填项")),
                }),
                ..Default::default()
            }),
            when: None,
        })),
        // Optional string length in bytes for string data points
        Node::Field(Box::new(Field {
            path: "stringLenBytes".into(),
            label: ui_text!(en = "String Length (bytes)", zh = "字符串长度(字节)"),
            data_type: UiDataType::Integer,
            default_value: None,
            order: Some(2),
            ui: None,
            rules: Some(Rules {
                min: Some(RuleValue::Value(1.0)),
                max: Some(RuleValue::Value(f64::from(u16::MAX))),
                ..Default::default()
            }),
            when: None,
        })),
    ]
}

#[cfg(test)]
mod tests {
    use super::build_metadata;
    use crate::types::McChannelConfig;
    use ng_gateway_sdk::ui_schema::{ChannelValues, Node};
    use serde_json::{json, Value};
    use std::error::Error;

    #[test]
    fn installed_series_and_frame_profiles_match_the_declared_service_bounds(
    ) -> Result<(), Box<dyn Error>> {
        let schema = build_metadata();
        let accepts = |name: &str, selector: &str, value: Value| {
            let limits = schema.channel.iter().find_map(|node| match node {
                Node::Field(f) if f.path == name => f.rules.as_ref()?.channel_profile.as_ref(),
                _ => None,
            });
            limits.is_some_and(|rule| {
                rule.cases.iter().any(|(key, limits)| {
                    key == selector
                        && match limits {
                            ChannelValues::Choices(items) => items.contains(&value),
                            ChannelValues::Intervals(ranges) => value.as_u64().is_some_and(|n| {
                                ranges
                                    .iter()
                                    .any(|[lo, hi]| (u64::from(*lo)..=u64::from(*hi)).contains(&n))
                            }),
                        }
                })
            })
        };
        for (series, limit) in [("a", 256u16), ("qnA", 480), ("qL", 960), ("iQR", 960)] {
            for frame in ["1e", "3e", "4e"] {
                let supported = (series == "a") == (frame == "1e");
                let mut config: McChannelConfig = serde_json::from_value(
                    json!({"host":"127.0.0.1","series":series,"frame":frame,"maxBytesPerFrame":256}),
                )?;
                assert_eq!(accepts("frame", series, json!(frame)), supported);
                assert_eq!(config.limits().is_ok(), supported, "{series}/{frame}");
                if !supported {
                    continue;
                }
                for n in [0, 1, limit, limit + 1] {
                    config.max_points_per_batch = Some(n);
                    assert_eq!(config.limits().is_ok(), (1..=limit).contains(&n));
                    assert_eq!(
                        accepts("maxPointsPerBatch", series, json!(n)),
                        (1..=limit).contains(&n)
                    );
                }
                config.max_points_per_batch = None;
                for pc in [0, 1, 64, 65, 255] {
                    config.route.pc = pc;
                    let valid = frame != "1e" || (1..=64).contains(&pc) || pc == 255;
                    assert_eq!(config.limits().is_ok(), valid);
                    assert_eq!(accepts("route.pc", frame, json!(pc)), valid);
                }
                config.route.network = 1;
                assert_eq!(config.limits().is_ok(), frame != "1e");
                assert_eq!(accepts("route.network", frame, json!(1)), frame != "1e");
            }
        }
        Ok(())
    }
}
