use super::control_tests::{command, config, frame, Connected};
use crate::framing::Codec;
use futures::{SinkExt, StreamExt};
use ng_gateway_sdk::{
    control::{
        ControlContext, ControlIdentity, ControlOutcome, ControlProgress, ControlSendPhase,
        ControlTarget, ProtocolCompletion,
    },
    control_binding::{ControlBinding, ControlFootprint},
    error::{DriverError, DriverResult},
    ingress::IngressGeneration,
};
use ng_proto_iec104::{asdu::Asdu, frame::Apdu};
use ng_proto_iec104::{asdu::Cause, frame::Kind};
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{net::TcpStream, sync::Notify, task::JoinHandle, time::timeout};
use tokio_util::{codec::Framed, sync::CancellationToken};

/// Dropping the caller while k is full must close the exact native writer admission gate.
#[tokio::test]
async fn dropped_batch_waiter_prevents_queued_command_from_escaping_after_ack() -> anyhow::Result<()>
{
    let mut connected = Connected::new(config()).await?;
    connected.write(6).await?;
    information(&mut connected.peer).await?;
    let audit = Audit::new(16384);
    let owner = launch(
        &connected,
        vec![command(7)?],
        context(&audit, Instant::now() + Duration::from_secs(30))?,
        ControlSendPhase::ParameterWrite,
    );
    timeout(Duration::from_secs(2), async {
        loop {
            let waiting = audit.changed.notified();
            if !audit
                .events
                .lock()
                .map_err(|_| anyhow::anyhow!("audit poisoned"))?
                .is_empty()
            {
                break;
            }
            waiting.await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    owner.abort();
    assert!(owner.await.is_err_and(|error| error.is_cancelled()));
    connected.peer.send(Apdu::supervisory(1)?).await?;
    assert!(timeout(Duration::from_millis(150), connected.peer.next())
        .await
        .is_err());
    connected.stop().await
}

/// A small Bytes view cannot retain its large source allocation through a late wait.
#[tokio::test]
async fn retained_command_detaches_small_payload_before_dispatch_and_confirmation_wait(
) -> anyhow::Result<()> {
    struct Backing {
        bytes: Vec<u8>,
        dropped: Arc<AtomicBool>,
    }
    impl AsRef<[u8]> for Backing {
        fn as_ref(&self) -> &[u8] {
            &self.bytes
        }
    }
    impl Drop for Backing {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Release);
        }
    }
    let mut connected = Connected::new(config()).await?;
    let audit = Audit::new(16384);
    let dropped = Arc::new(AtomicBool::new(false));
    let mut backing = vec![0; 1024 * 1024];
    backing[..4].copy_from_slice(&[7, 0, 0, 1]);
    let mut request = command(7)?;
    request.raw = bytes::Bytes::from_owner(Backing {
        bytes: backing,
        dropped: Arc::clone(&dropped),
    })
    .slice(..4);
    let owner = launch(
        &connected,
        vec![request],
        context(&audit, Instant::now() + Duration::from_secs(30))?,
        ControlSendPhase::ParameterWrite,
    );
    information(&mut connected.peer).await?;
    assert!(dropped.load(Ordering::Acquire));
    connected.stop().await?;
    assert!(matches!(
        timeout(Duration::from_secs(2), owner).await???,
        ControlOutcome::Indeterminate { .. }
    ));
    Ok(())
}

/// The native tests observe real wire behavior while recording every host callback.
struct Audit {
    events: Mutex<Vec<Value>>,
    changed: Notify,
    maximum_evidence: usize,
}

impl Audit {
    fn new(maximum_evidence: usize) -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Vec::new()),
            changed: Notify::new(),
            maximum_evidence,
        })
    }
    fn record(&self, event: Value) -> DriverResult<()> {
        self.events.lock().map_err(|_| unexpected())?.push(event);
        self.changed.notify_waiters();
        Ok(())
    }
    async fn wait_completion(&self) -> anyhow::Result<Value> {
        timeout(Duration::from_secs(2), async {
            loop {
                let changed = self.changed.notified();
                let events = self
                    .events
                    .lock()
                    .map_err(|_| anyhow::anyhow!("audit poisoned"))?
                    .clone();
                if let Some(event) = events
                    .iter()
                    .find(|event| event.get("completion").is_some())
                {
                    return Ok(event.clone());
                }
                changed.await;
            }
        })
        .await?
    }
}

fn unexpected() -> DriverError {
    DriverError::InvalidStateError("unexpected native-test progress callback".into())
}

#[async_trait::async_trait]
impl ControlProgress for Audit {
    async fn validate_completion_evidence(&self, evidence: Value) -> DriverResult<()> {
        if serde_json::to_vec(&evidence)
            .map_err(|_| unexpected())?
            .len()
            > self.maximum_evidence
        {
            return Err(DriverError::ValidationError(
                "retained audit budget exhausted".into(),
            ));
        }
        Ok(())
    }
    async fn record_dispatch(&self, phase: ControlSendPhase) -> DriverResult<()> {
        self.record(json!({"dispatch":phase}))
    }
    async fn record_awaiting_termination(&self, evidence: Value) -> DriverResult<()> {
        self.record(json!({"accepted":evidence}))
    }
    async fn record_termination(
        &self,
        completion: ProtocolCompletion,
        evidence: Value,
    ) -> DriverResult<()> {
        self.record(json!({"completion":format!("{completion:?}"),"evidence":evidence}))
    }
    async fn record_selected(&self, _: Value) -> DriverResult<()> {
        Err(unexpected())
    }
    async fn record_release_pending(&self, _: ControlOutcome) -> DriverResult<()> {
        Err(unexpected())
    }
    async fn record_selection_released(&self, _: Value) -> DriverResult<()> {
        Err(unexpected())
    }
    async fn record_selection_cancelled(&self, _: Value) -> DriverResult<()> {
        Err(unexpected())
    }
}

fn context(audit: &Arc<Audit>, deadline: Instant) -> anyhow::Result<ControlContext> {
    let progress = Arc::clone(audit);
    Ok(ControlContext::new(
        ControlIdentity {
            operation_id: "00000000-0000-0000-0000-000000000001".parse()?,
            principal: Arc::from("operator"),
            scope: Arc::from("test"),
            idempotency_key: Arc::from("intent"),
        },
        ControlTarget {
            channel_id: 1,
            device_id: 2,
            binding: ControlBinding {
                authority_id: "00000000-0000-0000-0000-000000000002".parse()?,
                footprints: vec![ControlFootprint::WholeAuthority],
                requires_termination: true,
                requires_release: false,
            },
            authority_binding_revision: 1,
            configuration_revision: 1,
            generation: IngressGeneration {
                config_epoch: 3,
                session_epoch: 5,
            },
        },
        deadline,
        CancellationToken::new(),
        progress,
    ))
}

fn launch(
    connection: &Connected,
    commands: Vec<Asdu>,
    context: ControlContext,
    phase: ControlSendPhase,
) -> JoinHandle<DriverResult<ControlOutcome>> {
    let session = Arc::clone(&connection.session);
    tokio::spawn(async move { session.execute_control(commands, context, phase).await })
}

async fn information(peer: &mut Framed<TcpStream, Codec>) -> anyhow::Result<Apdu> {
    loop {
        let apdu = frame(peer).await?;
        if matches!(apdu.header.kind(), Kind::Information { .. }) {
            return Ok(apdu);
        }
    }
}

async fn response(
    peer: &mut Framed<TcpStream, Codec>,
    command: &Asdu,
    cause: Cause,
    negative: bool,
    send: &mut u16,
    receive: u16,
) -> anyhow::Result<()> {
    let mut asdu = command.clone();
    asdu.identifier.transmission.cause = cause;
    asdu.identifier.transmission.negative = negative;
    peer.send(Apdu::information(asdu, *send, receive)?).await?;
    *send = (*send + 1) & 0x7fff;
    Ok(())
}

/// S-ACK, telemetry queue overflow and unrelated replies cannot complete a command.
#[tokio::test]
async fn exact_application_confirmation_precedes_lossy_telemetry_and_requires_termination(
) -> anyhow::Result<()> {
    let mut connected = Connected::new(config()).await?;
    let audit = Audit::new(16384);
    let request = command(7)?;
    let owner = launch(
        &connected,
        vec![request.clone()],
        context(&audit, Instant::now() + Duration::from_secs(10))?,
        ControlSendPhase::ParameterWrite,
    );
    information(&mut connected.peer).await?;
    connected.peer.send(Apdu::supervisory(1)?).await?;
    assert!(!owner.is_finished());
    let mut send = 0;
    response(
        &mut connected.peer,
        &request,
        Cause::ActivationTerm,
        false,
        &mut send,
        1,
    )
    .await?;
    for field in 0..5 {
        let mut other = request.clone();
        match field {
            0 => other.identifier.originator = 9,
            1 => other.identifier.common_address = 2,
            2 => other.raw = bytes::Bytes::from_static(&[7, 0, 1, 1]),
            3 => other.identifier.transmission.test = true,
            _ => other.raw = bytes::Bytes::from_static(&[7, 0, 0, 0]),
        }
        response(
            &mut connected.peer,
            &other,
            Cause::ActivationCon,
            false,
            &mut send,
            1,
        )
        .await?;
    }
    for _ in 0..1050 {
        let mut monitor = request.clone();
        monitor.identifier.type_id = ng_proto_iec104::asdu::TypeId::M_SP_NA_1;
        response(
            &mut connected.peer,
            &monitor,
            Cause::Spontaneous,
            false,
            &mut send,
            1,
        )
        .await?;
    }
    response(
        &mut connected.peer,
        &request,
        Cause::ActivationCon,
        false,
        &mut send,
        1,
    )
    .await?;
    assert!(timeout(Duration::from_millis(60), async {
        while !owner.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .is_err());
    response(
        &mut connected.peer,
        &request,
        Cause::ActivationTerm,
        false,
        &mut send,
        1,
    )
    .await?;
    assert!(matches!(
        timeout(Duration::from_secs(2), owner).await???,
        ControlOutcome::ProtocolSucceeded { .. }
    ));
    assert_eq!(audit.wait_completion().await?["completion"], "Succeeded");
    connected.stop().await
}

/// A batch stops after the negative response and reports exact earlier effects and unsent tail.
#[tokio::test]
async fn batch_rejection_preserves_positive_termination_and_proven_unsent_tail(
) -> anyhow::Result<()> {
    // Three commands require three retained slots; the transmission window remains one.
    let mut settings = config();
    settings.send_queue_capacity = 3;
    let mut connected = Connected::new(settings).await?;
    let audit = Audit::new(16384);
    let owner = launch(
        &connected,
        vec![command(7)?, command(8)?, command(9)?],
        context(&audit, Instant::now() + Duration::from_secs(3))?,
        ControlSendPhase::Action,
    );
    let first = information(&mut connected.peer)
        .await?
        .asdu
        .ok_or_else(|| anyhow::anyhow!("first request absent"))?;
    let mut send = 0;
    response(
        &mut connected.peer,
        &first,
        Cause::ActivationCon,
        false,
        &mut send,
        1,
    )
    .await?;
    response(
        &mut connected.peer,
        &first,
        Cause::ActivationTerm,
        false,
        &mut send,
        1,
    )
    .await?;
    let second = information(&mut connected.peer)
        .await?
        .asdu
        .ok_or_else(|| anyhow::anyhow!("second request absent"))?;
    assert_eq!(second.raw[0], 8);
    response(
        &mut connected.peer,
        &second,
        Cause::ActivationCon,
        true,
        &mut send,
        2,
    )
    .await?;
    let result = timeout(Duration::from_secs(2), owner).await???;
    let ControlOutcome::PartialProtocolCompletion { evidence } = result else {
        anyhow::bail!("partial completion absent: {result:?}");
    };
    assert_eq!(evidence["commands"][0]["result"], "protocolSucceeded");
    assert_eq!(evidence["commands"][1]["result"], "protocolRejected");
    assert_eq!(evidence["commands"][2]["result"], "notSent");
    assert_eq!(audit.wait_completion().await?["completion"], "Partial");
    assert!(
        timeout(Duration::from_millis(80), information(&mut connected.peer))
            .await
            .is_err()
    );
    connected.stop().await
}

/// Deadline expiry returns unknown, keeps the native target occupied and accepts only original late evidence.
#[tokio::test]
async fn late_termination_retains_its_owner_and_excludes_a_new_command_to_the_same_target(
) -> anyhow::Result<()> {
    let mut connected = Connected::new(config()).await?;
    let audit = Audit::new(16384);
    let request = command(7)?;
    let owner = launch(
        &connected,
        vec![request.clone()],
        context(&audit, Instant::now() + Duration::from_millis(150))?,
        ControlSendPhase::ParameterWrite,
    );
    information(&mut connected.peer).await?;
    let mut send = 0;
    response(
        &mut connected.peer,
        &request,
        Cause::ActivationCon,
        false,
        &mut send,
        1,
    )
    .await?;
    assert!(matches!(
        timeout(Duration::from_secs(2), owner).await???,
        ControlOutcome::Indeterminate { .. }
    ));
    let next_audit = Audit::new(16384);
    let blocked = connected
        .session
        .execute_control(
            vec![request.clone()],
            context(&next_audit, Instant::now() + Duration::from_secs(2))?,
            ControlSendPhase::ParameterWrite,
        )
        .await?;
    assert!(matches!(blocked, ControlOutcome::NotSent { .. }));
    assert!(
        timeout(Duration::from_millis(60), information(&mut connected.peer))
            .await
            .is_err()
    );
    response(
        &mut connected.peer,
        &request,
        Cause::ActivationTerm,
        false,
        &mut send,
        1,
    )
    .await?;
    assert_eq!(audit.wait_completion().await?["completion"], "Succeeded");
    let owner = launch(
        &connected,
        vec![request.clone()],
        context(&next_audit, Instant::now() + Duration::from_secs(2))?,
        ControlSendPhase::ParameterWrite,
    );
    information(&mut connected.peer).await?;
    response(
        &mut connected.peer,
        &request,
        Cause::ActivationCon,
        false,
        &mut send,
        2,
    )
    .await?;
    response(
        &mut connected.peer,
        &request,
        Cause::ActivationTerm,
        false,
        &mut send,
        2,
    )
    .await?;
    assert!(matches!(
        timeout(Duration::from_secs(2), owner).await???,
        ControlOutcome::ProtocolSucceeded { .. }
    ));
    connected.stop().await
}

/// Shutdown joins the pending owner; a written command cannot become a successful dispatch.
#[tokio::test]
async fn shutdown_drains_pending_confirmation_without_replay_or_false_success() -> anyhow::Result<()>
{
    let mut connected = Connected::new(config()).await?;
    let audit = Audit::new(16384);
    let owner = launch(
        &connected,
        vec![command(7)?],
        context(&audit, Instant::now() + Duration::from_secs(30))?,
        ControlSendPhase::ParameterWrite,
    );
    information(&mut connected.peer).await?;
    connected.stop().await?;
    assert!(matches!(
        timeout(Duration::from_secs(2), owner).await???,
        ControlOutcome::Indeterminate { .. }
    ));
    assert!(!audit
        .events
        .lock()
        .map_err(|_| anyhow::anyhow!("audit poisoned"))?
        .iter()
        .any(|event| event.get("completion").is_some()));
    Ok(())
}

/// Native resource and audit admission happen before the persistent send grant.
#[tokio::test]
async fn audit_or_native_capacity_failure_has_zero_grants_and_zero_wire_writes(
) -> anyhow::Result<()> {
    let mut connected = Connected::new(config()).await?;
    for (maximum, commands) in [
        (1, vec![command(7)?]),
        (3000, vec![command(7)?]),
        (16384, vec![command(7)?, command(8)?, command(9)?]),
    ] {
        let audit = Audit::new(maximum);
        let result = connected
            .session
            .execute_control(
                commands,
                context(&audit, Instant::now() + Duration::from_secs(2))?,
                ControlSendPhase::Action,
            )
            .await;
        assert!(
            result.is_err(),
            "audit denial allowed native dispatch: {result:?}"
        );
        assert!(audit
            .events
            .lock()
            .map_err(|_| anyhow::anyhow!("audit poisoned"))?
            .is_empty());
    }
    assert!(
        timeout(Duration::from_millis(60), information(&mut connected.peer))
            .await
            .is_err()
    );
    connected.stop().await
}

/// A queued request whose writer was never claimed is a proven zero-send completion.
#[tokio::test]
async fn full_window_expiry_reports_not_sent_and_cannot_escape_after_acknowledgement(
) -> anyhow::Result<()> {
    let mut connected = Connected::new(config()).await?;
    connected.write(6).await?;
    information(&mut connected.peer).await?;
    let audit = Audit::new(16384);
    let result = connected
        .session
        .execute_control(
            vec![command(7)?],
            context(&audit, Instant::now() + Duration::from_millis(100))?,
            ControlSendPhase::ParameterWrite,
        )
        .await?;
    assert!(matches!(result, ControlOutcome::NotSent { .. }));
    connected.peer.send(Apdu::supervisory(1)?).await?;
    assert!(timeout(Duration::from_millis(150), connected.peer.next())
        .await
        .is_err());
    connected.stop().await
}
