//! Byte-level MQTT 3.1.1 fixture, independent of the client packet writer.
use super::{
    tests::{manual_options, read_packet, TestResult},
    ThingsBoardSession,
};
use crate::{
    config::{CommunicationConfig, ConnectionConfig, PublishLimits, ThingsBoardPluginConfig},
    handle::ThingsBoardHandle,
    handlers::handle_gateway_rpc,
    incoming::MessageInput,
};
use ng_gateway_models::broker::{BrokerPosition, IngressReceipt, Refusal};
use ng_gateway_sdk::{
    admission::ByteBudget,
    mqtt::router::MessageRouter,
    northward::{event_ingress::NorthwardEventSender, NorthwardEvent},
};
use rumqttc::AsyncClient;
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::mpsc,
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn publish(header: u8, topic: &str, id: u16, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&(topic.len() as u16).to_be_bytes());
    body.extend_from_slice(topic.as_bytes());
    if header & 6 != 0 {
        body.extend_from_slice(&id.to_be_bytes());
    }
    body.extend_from_slice(payload);
    let mut frame = vec![header];
    let mut n = body.len();
    loop {
        let byte = (n % 128) as u8;
        n /= 128;
        frame.push(if n == 0 { byte } else { byte | 128 });
        if n == 0 {
            break;
        }
    }
    frame.extend_from_slice(&body);
    frame
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    Accept,
    Refuse,
    Malformed,
    Retained,
    Unknown,
    Full,
    Queued,
    Timeout,
    Cancelled,
    Unreliable,
}

async fn exchange(case: Decision) -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let mut options = manual_options("journal-operator", ("127.0.0.1", addr.port()));
    options.set_clean_session(false);
    let (client, events) = AsyncClient::builder(options).capacity(1).try_build()?;
    let original = ByteBudget::try_new(64 * 1024 * 1024)?;
    let baseline = original.used_bytes();
    let config = Arc::new(ThingsBoardPluginConfig {
        connection: ConnectionConfig::None {
            host: "127.0.0.1".into(),
            port: addr.port(),
            client_id: Some("journal-operator".into()),
        },
        communication: CommunicationConfig {
            control_registration_timeout_ms: if case == Decision::Timeout { 240 } else { 3000 },
            ..Default::default()
        },
    });
    let (events_tx, mut rx) = mpsc::channel(4);
    let sender = NorthwardEventSender::from(events_tx);
    let router = Arc::new(MessageRouter::default());
    let count = Arc::new(AtomicUsize::new(0));
    let calls = Arc::clone(&count);
    router
        .register(
            "a",
            Arc::new(move |_, _, _| {
                calls.fetch_add(1, Ordering::AcqRel);
                Box::pin(async { Ok(()) })
            }),
        )
        .await;
    router
        .register(
            "v1/gateway/rpc",
            Arc::new(move |context, topic, payload| {
                let msg = MessageInput::new(context, topic, payload);
                let tx = sender.clone();
                Box::pin(async move { handle_gateway_rpc(msg?, &tx).await })
            }),
        )
        .await;
    let (tx, outbound) = mpsc::channel(PublishLimits::try_from(&config.communication)?.host_queue);
    let handle = Arc::new(ThingsBoardHandle::new(
        Arc::clone(&config),
        original.clone(),
        tx,
    )?);
    let mut session = ThingsBoardSession {
        handle,
        config,
        router,
        client: Some(client),
        event_loop: Some(events),
        app_id: 1,
        outbound,
        pre_ready: Default::default(),
        identity: None,
        io_capacity: None,
    };
    let token = CancellationToken::new();
    let cancel = token.clone();
    let worker = tokio::spawn(async move {
        session.initialize(&cancel).await?;
        session.run_delivery_loop(cancel).await
    });
    let (mut socket, _) = listener.accept().await?;
    socket.set_nodelay(true)?;
    assert_eq!(read_packet(&mut socket).await?.0, 0x10);
    socket.write_all(&[0x20, 2, 0, 0]).await?;
    let (kind, sub) = read_packet(&mut socket).await?;
    assert_eq!(kind, 0x82);
    assert!(sub.ends_with(b"v1/gateway/rpc\x01"));
    let body = if case == Decision::Malformed {
        &b"{"[..]
    } else {
        &br#"{"device":"line","data":{"id":92,"method":"ng.point.write","params":{"issuedAt":"2026-12-27T21:48:22Z","idempotencyKey":"same-issue","pointKey":"enable","value":true}}}"#[..]
    };
    let header = match case {
        Decision::Unreliable => 0x30,
        Decision::Retained => 0x33,
        _ => 0x32,
    };
    socket
        .write_all(&publish(header, "v1/gateway/rpc", 19, body))
        .await?;
    assert!(timeout(Duration::from_millis(20), read_packet(&mut socket))
        .await
        .is_err());
    assert!(rx.try_recv().is_err());
    socket
        .write_all(&[0x90, 6, sub[0], sub[1], 1, 1, 1, 1])
        .await?;
    if case == Decision::Unreliable {
        assert_eq!(socket.read(&mut [0; 1]).await?, 0);
        assert!(worker.await?.is_err());
        assert!(rx.try_recv().is_err());
        assert_eq!(original.used_bytes(), baseline);
        return Ok(());
    }
    let (input, proof, retained) = rx.recv().await.ok_or("missing ingress")?.into_parts();
    let proof = proof.ok_or("no receipt slot")?;
    let witness = input.broker.ok_or("missing witness")?;
    assert!(
        matches!(witness.position,BrokerPosition::ThingsBoard{packet_id,..} if packet_id.get()==19)
    );
    match input.event {
        Err(Refusal::Malformed) => assert_eq!(case, Decision::Malformed),
        Err(Refusal::InvalidControl) => assert_eq!(case, Decision::Retained),
        Ok(NorthwardEvent::CommandReceived(command)) => {
            assert_eq!(command.timestamp, Some("2026-12-27T21:48:22Z".parse()?));
            assert_eq!(
                command
                    .idempotency_key
                    .ok_or("missing business key")?
                    .as_ref(),
                "same-issue"
            );
        }
        _ => return Err("unexpected event".into()),
    }
    drop(retained);
    socket
        .write_all(&publish(header | 8, "v1/gateway/rpc", 19, body))
        .await?;
    socket.write_all(&publish(0x32, "a", 20, b"first")).await?;
    socket.write_all(&publish(0x34, "a", 21, b"second")).await?;
    socket.write_all(&publish(0x3c, "a", 21, b"second")).await?;
    assert!(
        timeout(Duration::from_millis(70), read_packet(&mut socket))
            .await
            .is_err(),
        "acknowledgement overtook unregistered control"
    );
    assert_eq!(count.load(Ordering::Acquire), 2);
    assert!(rx.try_recv().is_err());
    let outcome = match case {
        Decision::Accept => Some(IngressReceipt::Registered(Uuid::new_v4().try_into()?)),
        Decision::Refuse | Decision::Retained => {
            Some(IngressReceipt::Rejected(Uuid::new_v4().try_into()?))
        }
        Decision::Malformed => Some(IngressReceipt::InvalidPayload(Uuid::new_v4().try_into()?)),
        Decision::Unknown => Some(IngressReceipt::Unknown),
        Decision::Full => Some(IngressReceipt::Unavailable),
        Decision::Queued => Some(IngressReceipt::Queued),
        Decision::Cancelled => {
            token.cancel();
            None
        }
        Decision::Timeout => None,
        Decision::Unreliable => return Err("unexpected receipt".into()),
    };
    if let Some(outcome) = outcome {
        proof.send(outcome).map_err(|_| "lost waiter")?;
    }
    let durable = matches!(
        case,
        Decision::Accept | Decision::Refuse | Decision::Malformed | Decision::Retained
    );
    if durable {
        for (kind, id) in [(0x40, 19), (0x40, 20), (0x50, 21)] {
            assert_eq!(read_packet(&mut socket).await?, (kind, vec![0, id]));
        }
        socket.write_all(&[0x62, 2, 0, 21]).await?;
        assert_eq!(read_packet(&mut socket).await?, (0x70, vec![0, 21]));
        token.cancel();
    }
    assert_eq!(socket.read(&mut [0; 1]).await?, 0);
    let outcome = worker.await?;
    assert_eq!(outcome.is_ok(), durable || case == Decision::Cancelled);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

#[tokio::test]
async fn mqtt_packet_order_waits_for_the_original_durable_receipt() -> TestResult {
    for case in [
        Decision::Accept,
        Decision::Refuse,
        Decision::Malformed,
        Decision::Retained,
        Decision::Unknown,
        Decision::Full,
        Decision::Queued,
        Decision::Cancelled,
        Decision::Timeout,
        Decision::Unreliable,
    ] {
        timeout(Duration::from_secs(5), exchange(case)).await??;
    }
    Ok(())
}
