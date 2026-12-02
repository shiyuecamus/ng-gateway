use super::NGGateway;
use ng_gateway_domain::ports::metrics::MetricsSource;
use ng_gateway_sdk::northward::{model::Command, types::TargetType};
use serde_json::Value;
use std::sync::Weak;

#[tokio::test]
async fn status_requires_live_owner() {
    let metrics: Weak<dyn MetricsSource> = Weak::<NGGateway>::new();
    let command = Command::new(
        "61".into(),
        None,
        "get_status".into(),
        TargetType::Gateway,
        0,
        "gateway".into(),
        Value::Null,
    );
    let reply = NGGateway::handle_gateway_command(command, &metrics).await;
    assert_eq!(reply.request_id, "61");
    assert_eq!(reply.error.as_deref(), Some("service unavailable"));
    assert!(reply.result.is_none());
}
