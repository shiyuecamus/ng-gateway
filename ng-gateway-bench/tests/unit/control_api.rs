use super::*;
use serde_json::json;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    task::JoinHandle,
};

type Requests = Vec<(String, Value)>;

/// A localhost HTTP peer exercises the actual reqwest caller, never a configured field endpoint.
async fn peer(
    responses: Vec<Value>,
) -> anyhow::Result<(String, JoinHandle<anyhow::Result<Requests>>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let task = tokio::spawn(async move {
        let mut requests = Vec::new();
        for response in responses {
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
    json!({"operationId":id,"state":state})
}

#[tokio::test]
async fn admission_is_followed_by_durable_query_and_outcomes_remain_distinct() -> anyhow::Result<()>
{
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
                73,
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
        assert!(requests[1].0.starts_with("POST /api/point/write "));
        assert_eq!(requests[1].1["pointId"], 73);
        assert_eq!(requests[1].1["value"], 1.25);
        assert_eq!(
            requests[1].1["idempotencyKey"],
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
async fn pending_at_observation_deadline_is_not_service_acceptance() -> anyhow::Result<()> {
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
            73,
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
async fn a_different_operation_identity_cannot_supply_the_result() -> anyhow::Result<()> {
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
            73,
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
