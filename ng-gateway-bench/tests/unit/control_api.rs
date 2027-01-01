use super::*;
use ::anyhow::Result as AnyhowResult;
use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    task::JoinHandle,
};

type Requests = Vec<(String, Value)>;

/// A localhost HTTP peer exercises the actual reqwest caller, never a configured field endpoint.
async fn peer(responses: Vec<Value>) -> AnyhowResult<(String, JoinHandle<AnyhowResult<Requests>>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let task = tokio::spawn(async move {
        let mut requests = Vec::new();
        let mut key = Value::Null;
        for mut response in responses {
            let (stream, _) = listener.accept().await?;
            let mut stream = BufReader::new(stream);
            let mut request = String::new();
            stream.read_line(&mut request).await?;
            let mut length = 0usize;
            loop {
                let mut header = String::new();
                stream.read_line(&mut header).await?;
                if header == "\r\n" {
                    break;
                }
                if header.is_empty() {
                    return Err(anyhow!("unexpected HTTP EOF"));
                }
                if let Some((key, value)) = header.split_once(':') {
                    if key.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse()?;
                    }
                }
            }
            if length > 64 * 1024 {
                return Err(anyhow!("fixture request exceeds budget"));
            }
            let mut bytes = vec![0; length];
            stream.read_exact(&mut bytes).await?;
            let body = if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&bytes)?
            };
            if request.starts_with("POST /api/control/operations ") {
                key = body["idempotency_key"].clone();
            }
            if response["data"]["operation_id"].is_string() {
                response["data"]["idempotency_key"] = key.clone();
            } else if response["data"]["operation"]["operation_id"].is_string() {
                response["data"]["operation"]["idempotency_key"] = key.clone();
            }
            requests.push((request, body));
            let bytes = serde_json::to_vec(&response)?;
            stream.get_mut().write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",bytes.len()).as_bytes()).await?;
            stream.get_mut().write_all(&bytes).await?;
            stream.get_mut().shutdown().await?;
        }
        Ok(requests)
    });
    Ok((base, task))
}

fn envelope(data: Value) -> Value {
    json!({"code":0,"message":"ok","data":data})
}
fn operation(id: Uuid, state: ControlOperationState) -> Value {
    json!({"operation_id":id,"state":state,"channel_id":2,"device_id":8,"configuration_revision":"9007199254740993",
    "target_snapshot":{"format":"resolved-control.1","resolution":{
        "channelId":2,"deviceId":8,"target":{"kind":"point","input":{"pointId":73}}
    }}})
}

#[test]
fn identical_outer_coordinates_cannot_mask_a_different_resolution() -> AnyhowResult<()> {
    let target = "2/8/73@9007199254740993".parse()?;
    let key = Uuid::new_v4();
    let mut original = operation(Uuid::new_v4(), ControlOperationState::ServiceAccepted);
    original["idempotency_key"] = json!(key);
    assert!(serde_json::from_value::<Operation>(original.clone())?.matches(key, target));
    for (path, replacement) in [
        ("/format", json!("resolved-control.0")),
        ("/resolution/channelId", json!(8)),
        ("/resolution/deviceId", json!(2)),
        ("/resolution/target/input/pointId", json!(74)),
    ] {
        let mut other = original.clone();
        *other["target_snapshot"]
            .pointer_mut(path)
            .ok_or_else(|| anyhow!("missing snapshot field {path}"))? = replacement;
        assert!(!serde_json::from_value::<Operation>(other)?.matches(key, target));
    }
    original["target_snapshot"] = json!({"pointId":73,"deviceId":8});
    assert!(serde_json::from_value::<Operation>(original).is_err());
    Ok(())
}

#[tokio::test]
async fn admission_is_followed_by_durable_query_and_outcomes_remain_distinct() -> AnyhowResult<()> {
    for state in [
        ControlOperationState::ServiceAccepted,
        ControlOperationState::PartialServiceAccepted,
        ControlOperationState::ProtocolSucceeded,
        ControlOperationState::ProtocolRejected,
        ControlOperationState::Indeterminate,
    ] {
        let id = Uuid::new_v4();
        let (base, server) = peer(vec![
            envelope(json!({"token":"fixture-token"})),
            envelope(operation(id, ControlOperationState::Registered)),
            envelope(json!({"operation":operation(id,ControlOperationState::AwaitingTermination)})),
            envelope(json!({"operation":operation(id,state)})),
        ])
        .await?;
        let api = ControlApi::login(&base, "fixture-user", "fixture-password").await?;
        let result = api
            .measure(
                "2/8/73@9007199254740993".parse()?,
                &json!(1.25),
                Duration::from_millis(100),
                Duration::from_secs(1),
                Duration::from_millis(1),
            )
            .await;
        assert!(result.observed_outcome);
        assert_eq!(result.state, Some(state));
        assert_eq!(result.operation_id, Some(id));
        assert!(result.admission.is_some());
        assert!(result.error.is_none());
        let requests = server.await??;
        assert!(requests[1].0.starts_with("POST /api/control/operations "));
        assert_eq!(requests[1].1["target_id"], 73);
        assert_eq!(requests[1].1["operation"], "point_write");
        assert_eq!(requests[1].1["expected_channel_id"], 2);
        assert_eq!(requests[1].1["expected_device_id"], 8);
        assert_eq!(
            requests[1].1["expected_configuration_revision"],
            "9007199254740993"
        );
        assert_eq!(requests[1].1["input"], 1.25);
        assert_eq!(
            requests[1].1["idempotency_key"],
            result.idempotency_key.to_string()
        );
        assert!(requests[1].1.get("deviceId").is_none());
        assert!(requests[1].1.get("pointKey").is_none());
        assert!(requests[2]
            .0
            .starts_with(&format!("GET /api/control/operations/{id} ")));
    }
    Ok(())
}

#[tokio::test]
async fn pending_at_observation_deadline_is_not_service_acceptance() -> AnyhowResult<()> {
    let id = Uuid::new_v4();
    let (base, server) = peer(vec![
        envelope(operation(id, ControlOperationState::Registered)),
        envelope(json!({"operation":operation(id,ControlOperationState::Registered)})),
    ])
    .await?;
    let api = ControlApi {
        client: Client::new(),
        base,
        token: "fixture".into(),
    };
    let result = api
        .measure(
            "2/8/73@9007199254740993".parse()?,
            &json!(true),
            Duration::from_millis(10),
            Duration::from_millis(40),
            Duration::from_secs(1),
        )
        .await;
    assert!(!result.observed_outcome);
    assert_eq!(result.state, Some(ControlOperationState::Registered));
    assert!(result.admission.is_some());
    assert!(result.error.is_some());
    server.await??;
    Ok(())
}

#[tokio::test]
async fn reject_foreign_operation_results() -> AnyhowResult<()> {
    let id = Uuid::new_v4();
    let (base, server) = peer(vec![
        envelope(operation(id, ControlOperationState::Registered)),
        envelope(
            json!({"operation":operation(Uuid::new_v4(),ControlOperationState::ServiceAccepted)}),
        ),
    ])
    .await?;
    let api = ControlApi {
        client: Client::new(),
        base,
        token: "fixture".into(),
    };
    let result = api
        .measure(
            "2/8/73@9007199254740993".parse()?,
            &json!(true),
            Duration::from_millis(10),
            Duration::from_secs(1),
            Duration::from_millis(1),
        )
        .await;
    assert!(!result.observed_outcome);
    assert_eq!(result.state, Some(ControlOperationState::Registered));
    assert!(result.error.is_some());
    server.await??;
    Ok(())
}

#[tokio::test]
async fn a_receipt_from_another_target_revision_cannot_confirm_this_request() -> AnyhowResult<()> {
    let id = Uuid::new_v4();
    let mut wrong = operation(id, ControlOperationState::ProtocolSucceeded);
    wrong["configuration_revision"] = json!("9007199254740992");
    let (base, server) = peer(vec![
        envelope(operation(id, ControlOperationState::Registered)),
        envelope(json!({"operation":wrong})),
    ])
    .await?;
    let api = ControlApi {
        client: Client::new(),
        base,
        token: "fixture".into(),
    };
    let result = api
        .measure(
            "2/8/73@9007199254740993".parse()?,
            &json!(true),
            Duration::from_millis(10),
            Duration::from_secs(1),
            Duration::from_millis(10),
        )
        .await;
    assert!(result.admission.is_some() && !result.observed_outcome && result.error.is_some());
    assert_eq!(result.state, Some(ControlOperationState::Registered));
    assert_eq!(server.await??.len(), 2);
    Ok(())
}
