use super::control_tests::{command, config, frame, Connected};
use crate::framing::Codec;
use anyhow::{Error as AnyhowError, Result as AnyhowResult};
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use ng_gateway_models::{
    control::{
        binding::{ControlBinding, ControlFootprint},
        phase::ControlSendPhase,
    },
    generation::{ConfigEpoch, SessionEpoch},
};
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::Shared,
    control::{
        ControlContext, ControlIdentity, ControlOutcome, ControlProgress, ControlTarget,
        ProtocolCompletion,
    },
    error::{DriverError, DriverResult},
    ingress::IngressGeneration,
};

use ng_proto_iec104::{
    asdu::{Asdu, Cause, TypeId},
    frame::{Apdu, Kind},
};
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{
    net::TcpStream,
    sync::Notify,
    task::{self, JoinHandle},
    time::{self, timeout},
};
use tokio_util::{codec::Framed, sync::CancellationToken};

/// Dropping the caller while k is full must close the exact native writer admission gate.
#[tokio::test]
async fn dropped_batch_waiter_prevents_queued_command_from_escaping_after_ack() -> AnyhowResult<()>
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
        Ok::<_, AnyhowError>(())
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
) -> AnyhowResult<()> {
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
    request.raw = Bytes::from_owner(Backing {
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
    deny_operate: AtomicBool,
    deny_cancel: AtomicBool,
}

impl Audit {
    fn new(maximum_evidence: usize) -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Vec::new()),
            changed: Notify::new(),
            maximum_evidence,
            deny_operate: AtomicBool::new(false),
            deny_cancel: AtomicBool::new(false),
        })
    }
    fn record(&self, event: Value) -> DriverResult<()> {
        self.events.lock().map_err(|_| unexpected())?.push(event);
        self.changed.notify_waiters();
        Ok(())
    }
    async fn wait_callback(&self, field: &str) -> AnyhowResult<Value> {
        timeout(Duration::from_secs(2), async {
            loop {
                let changed = self.changed.notified();
                let events = self
                    .events
                    .lock()
                    .map_err(|_| anyhow::anyhow!("audit poisoned"))?
                    .clone();
                if let Some(event) = events.iter().find(|event| event.get(field).is_some()) {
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
        if (phase == ControlSendPhase::Operate && self.deny_operate.load(Ordering::Acquire))
            || (phase == ControlSendPhase::Cancel && self.deny_cancel.load(Ordering::Acquire))
        {
            return Err(DriverError::InvalidStateError(
                "host denied phase grant".into(),
            ));
        }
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
    async fn record_selected(&self, evidence: Value) -> DriverResult<()> {
        self.record(json!({"selected":evidence}))
    }
    async fn record_release_pending(&self, _: ControlOutcome) -> DriverResult<()> {
        Err(unexpected())
    }
    async fn record_selection_released(&self, _: Value) -> DriverResult<()> {
        Err(unexpected())
    }
    async fn record_selection_cancelled(&self, evidence: Value) -> DriverResult<()> {
        self.record(json!({"cancelled":evidence}))
    }
}

fn context(audit: &Arc<Audit>, deadline: Instant) -> AnyhowResult<ControlContext> {
    let progress = Arc::clone(audit);
    // This standalone fixture owns its receiving domain; it is not a host identity witness.
    let fixture_original = ByteBudget::try_new(1024 * 1024)?;
    let receiving = Shared::try_new(&fixture_original, || {
        DataLease::from(ByteLease::new(fixture_original.clone()))
    })?;
    Ok(ControlContext::new(
        ControlIdentity {
            operation_id: "00000000-0000-0000-0000-000000000001".parse()?,
            principal: Arc::from("operator"),
            scope: Arc::from("test"),
            idempotency_key: "intent".parse().expect("fixture key"),
        },
        ControlTarget {
            channel_id: 1i32.try_into().expect("valid fixture channel_id"),
            device_id: 2i32.try_into().expect("valid fixture device_id"),
            binding: ControlBinding {
                authority_id: "00000000-0000-0000-0000-000000000002".parse()?,
                footprints: vec![ControlFootprint::WholeAuthority],
                requires_termination: true,
                requires_release: false,
            },
            authority_binding_revision: 1u64
                .try_into()
                .expect("valid fixture authority_binding_revision"),
            configuration_revision: 1u64
                .try_into()
                .expect("valid fixture configuration_revision"),
            generation: IngressGeneration {
                config_epoch: ConfigEpoch::from_raw(3).expect("nonzero test epoch"),
                session_epoch: SessionEpoch::from_raw(5).expect("nonzero test epoch"),
            },
        },
        deadline,
        CancellationToken::new(),
        progress,
        receiving,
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

async fn information(peer: &mut Framed<TcpStream, Codec>) -> AnyhowResult<Apdu> {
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
) -> AnyhowResult<()> {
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
) -> AnyhowResult<()> {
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
            2 => other.raw = Bytes::from_static(&[7, 0, 1, 1]),
            3 => other.identifier.transmission.test = true,
            _ => other.raw = Bytes::from_static(&[7, 0, 0, 0]),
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
        monitor.identifier.type_id = TypeId::M_SP_NA_1;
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
            task::yield_now().await;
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
    assert_eq!(
        audit.wait_callback("completion").await?["completion"],
        "Succeeded"
    );
    connected.stop().await
}

/// A batch stops after the negative response and reports exact earlier effects and unsent tail.
#[tokio::test]
async fn batch_rejection_preserves_positive_termination_and_proven_unsent_tail() -> AnyhowResult<()>
{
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
    assert_eq!(
        audit.wait_callback("completion").await?["completion"],
        "Partial"
    );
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
) -> AnyhowResult<()> {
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
    assert_eq!(
        audit.wait_callback("completion").await?["completion"],
        "Succeeded"
    );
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
async fn shutdown_drains_pending_confirmation_without_replay_or_false_success() -> AnyhowResult<()>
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
async fn audit_or_native_capacity_failure_has_zero_grants_and_zero_wire_writes() -> AnyhowResult<()>
{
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
) -> AnyhowResult<()> {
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

/// Native selection uses literal independent SE bits; production phase encoding is not its oracle.
fn select_command(address: u16) -> AnyhowResult<Asdu> {
    let mut request = command(address)?;
    let mut raw = request.raw.to_vec();
    *raw.last_mut()
        .ok_or_else(|| anyhow::anyhow!("missing SCO"))? |= 0x80;
    request.raw = raw.into();
    Ok(request)
}

/// A mixed batch selects first, journals Operate independently and waits for each ACT_TERM.
#[tokio::test]
async fn mixed_sbo_and_direct_batch_has_one_select_and_one_operate_grant() -> AnyhowResult<()> {
    let mut connected = Connected::new(config()).await?;
    let audit = Audit::new(65536);
    let selected = select_command(7)?;
    let direct = command(8)?;
    let owner = launch(
        &connected,
        vec![selected.clone(), direct.clone()],
        context(&audit, Instant::now() + Duration::from_secs(5))?,
        ControlSendPhase::Action,
    );
    let wire = information(&mut connected.peer)
        .await?
        .asdu
        .ok_or_else(|| anyhow::anyhow!("no Select"))?;
    assert_eq!(wire.raw, selected.raw);
    assert_eq!(
        audit
            .events
            .lock()
            .map_err(|_| anyhow::anyhow!("audit poisoned"))?[0]["dispatch"],
        "select"
    );
    assert!(
        timeout(Duration::from_millis(40), information(&mut connected.peer))
            .await
            .is_err()
    );
    let mut send = 0;
    response(
        &mut connected.peer,
        &selected,
        Cause::ActivationCon,
        false,
        &mut send,
        1,
    )
    .await?;
    let execute = information(&mut connected.peer)
        .await?
        .asdu
        .ok_or_else(|| anyhow::anyhow!("no Execute"))?;
    assert_eq!(execute.raw.as_ref(), &[7, 0, 0, 1]);
    assert!(audit
        .events
        .lock()
        .map_err(|_| anyhow::anyhow!("audit poisoned"))?
        .iter()
        .any(|event| event["dispatch"] == "operate"));
    response(
        &mut connected.peer,
        &execute,
        Cause::ActivationCon,
        false,
        &mut send,
        2,
    )
    .await?;
    assert!(!owner.is_finished());
    response(
        &mut connected.peer,
        &execute,
        Cause::ActivationTerm,
        false,
        &mut send,
        2,
    )
    .await?;
    let wire = information(&mut connected.peer)
        .await?
        .asdu
        .ok_or_else(|| anyhow::anyhow!("no direct tail"))?;
    assert_eq!(wire.raw, direct.raw);
    response(
        &mut connected.peer,
        &direct,
        Cause::ActivationCon,
        false,
        &mut send,
        3,
    )
    .await?;
    response(
        &mut connected.peer,
        &direct,
        Cause::ActivationTerm,
        false,
        &mut send,
        3,
    )
    .await?;
    let outcome = timeout(Duration::from_secs(2), owner).await???;
    assert!(matches!(outcome, ControlOutcome::ProtocolSucceeded { .. }));
    let grants = audit
        .events
        .lock()
        .map_err(|_| anyhow::anyhow!("audit poisoned"))?
        .iter()
        .filter_map(|event| event.get("dispatch").cloned())
        .collect::<Vec<_>>();
    assert_eq!(grants, vec![json!("select"), json!("operate")]);
    connected.stop().await
}

/// Host cancellation revokes Operate; only the separately granted DEACT_CON releases selection.
#[tokio::test]
async fn refused_operate_cancels_selection_or_keeps_unknown_on_negative_cancel() -> AnyhowResult<()>
{
    for negative in [false, true] {
        let mut connected = Connected::new(config()).await?;
        let audit = Audit::new(65536);
        audit.deny_operate.store(true, Ordering::Release);
        let selected = select_command(7)?;
        let owner = launch(
            &connected,
            vec![selected.clone()],
            context(&audit, Instant::now() + Duration::from_secs(5))?,
            ControlSendPhase::ParameterWrite,
        );
        information(&mut connected.peer).await?;
        let mut send = 0;
        response(
            &mut connected.peer,
            &selected,
            Cause::ActivationCon,
            false,
            &mut send,
            1,
        )
        .await?;
        let cancel = information(&mut connected.peer)
            .await?
            .asdu
            .ok_or_else(|| anyhow::anyhow!("no Cancel"))?;
        assert_eq!(cancel.identifier.transmission.cause, Cause::Deactivation);
        assert_eq!(cancel.raw, selected.raw);
        response(
            &mut connected.peer,
            &cancel,
            Cause::ActivationCon,
            false,
            &mut send,
            2,
        )
        .await?;
        assert!(!owner.is_finished());
        response(
            &mut connected.peer,
            &cancel,
            Cause::DeactivationCon,
            negative,
            &mut send,
            2,
        )
        .await?;
        let outcome = timeout(Duration::from_secs(2), owner).await???;
        if negative {
            assert!(matches!(outcome, ControlOutcome::Indeterminate { .. }));
            let next = Audit::new(65536);
            assert!(matches!(
                connected
                    .session
                    .execute_control(
                        vec![command(7)?],
                        context(&next, Instant::now() + Duration::from_secs(2))?,
                        ControlSendPhase::ParameterWrite
                    )
                    .await?,
                ControlOutcome::NotSent { .. }
            ));
            assert!(next
                .events
                .lock()
                .map_err(|_| anyhow::anyhow!("audit poisoned"))?
                .is_empty());
        } else {
            assert!(matches!(outcome, ControlOutcome::SelectionCancelled { .. }));
        }
        let grants = audit
            .events
            .lock()
            .map_err(|_| anyhow::anyhow!("audit poisoned"))?
            .iter()
            .filter_map(|event| event.get("dispatch").cloned())
            .collect::<Vec<_>>();
        assert_eq!(grants, vec![json!("select"), json!("cancel")]);
        connected.stop().await?;
    }
    Ok(())
}

/// A positive late Select is retained on the original operation and cannot authorize Execute.
#[tokio::test]
async fn late_select_records_original_facts_after_waiter_completion_and_keeps_native_target(
) -> AnyhowResult<()> {
    let mut connected = Connected::new(config()).await?;
    let audit = Audit::new(65536);
    let selected = select_command(7)?;
    let owner = launch(
        &connected,
        vec![selected.clone()],
        context(&audit, Instant::now() + Duration::from_millis(120))?,
        ControlSendPhase::ParameterWrite,
    );
    information(&mut connected.peer).await?;
    connected.peer.send(Apdu::supervisory(1)?).await?;
    time::sleep(Duration::from_millis(160)).await;
    assert!(matches!(
        timeout(Duration::from_secs(2), owner).await???,
        ControlOutcome::Indeterminate { .. }
    ));
    let mut send = 0;
    response(
        &mut connected.peer,
        &selected,
        Cause::ActivationCon,
        false,
        &mut send,
        1,
    )
    .await?;
    let callback = audit.wait_callback("selected").await?;
    let evidence = &callback["selected"];
    assert_eq!(evidence["commands"][0]["result"], "selected");
    assert_eq!(evidence["heldSelections"], json!([0]));
    assert!(
        timeout(Duration::from_millis(60), information(&mut connected.peer))
            .await
            .is_err()
    );
    let next = Audit::new(65536);
    assert!(matches!(
        connected
            .session
            .execute_control(
                vec![command(7)?],
                context(&next, Instant::now() + Duration::from_secs(2))?,
                ControlSendPhase::ParameterWrite
            )
            .await?,
        ControlOutcome::NotSent { .. }
    ));
    connected.stop().await
}

/// Definite mixed-batch results permit partial completion only after all selections are consumed.
#[tokio::test]
async fn mixed_sbo_batch_partial_result_preserves_success_rejection_and_unsent_tail(
) -> AnyhowResult<()> {
    let mut settings = config();
    settings.send_queue_capacity = 4;
    let mut connected = Connected::new(settings).await?;
    let audit = Audit::new(65536);
    let selected = select_command(7)?;
    let owner = launch(
        &connected,
        vec![selected.clone(), command(8)?, command(9)?],
        context(&audit, Instant::now() + Duration::from_secs(5))?,
        ControlSendPhase::Action,
    );
    information(&mut connected.peer).await?;
    let mut send = 0;
    response(
        &mut connected.peer,
        &selected,
        Cause::ActivationCon,
        false,
        &mut send,
        1,
    )
    .await?;
    let execute = information(&mut connected.peer)
        .await?
        .asdu
        .ok_or_else(|| anyhow::anyhow!("no Execute"))?;
    response(
        &mut connected.peer,
        &execute,
        Cause::ActivationCon,
        false,
        &mut send,
        2,
    )
    .await?;
    response(
        &mut connected.peer,
        &execute,
        Cause::ActivationTerm,
        false,
        &mut send,
        2,
    )
    .await?;
    let rejected = information(&mut connected.peer)
        .await?
        .asdu
        .ok_or_else(|| anyhow::anyhow!("no second command"))?;
    response(
        &mut connected.peer,
        &rejected,
        Cause::ActivationCon,
        true,
        &mut send,
        3,
    )
    .await?;
    let outcome = timeout(Duration::from_secs(2), owner).await???;
    let ControlOutcome::PartialProtocolCompletion { evidence } = outcome else {
        anyhow::bail!("all effects are definite");
    };
    assert_eq!(evidence["heldSelections"], json!([]));
    assert_eq!(evidence["commands"][1]["result"], "protocolSucceeded");
    assert_eq!(evidence["commands"][2]["result"], "protocolRejected");
    assert_eq!(evidence["commands"][3]["result"], "notSent");
    assert!(
        timeout(Duration::from_millis(40), information(&mut connected.peer))
            .await
            .is_err()
    );
    connected.stop().await
}

/// Rejection of an SBO Execute cannot pretend the preceding remote selection was released.
#[tokio::test]
async fn rejected_sbo_execute_retains_unknown_selection_and_known_prior_completion(
) -> AnyhowResult<()> {
    let mut connected = Connected::new(config()).await?;
    let audit = Audit::new(65536);
    let first = select_command(7)?;
    let second = select_command(8)?;
    let owner = launch(
        &connected,
        vec![first.clone(), second.clone()],
        context(&audit, Instant::now() + Duration::from_secs(5))?,
        ControlSendPhase::Action,
    );
    let mut send = 0;
    for (request, nr) in [(&first, 1), (&second, 2)] {
        information(&mut connected.peer).await?;
        response(
            &mut connected.peer,
            request,
            Cause::ActivationCon,
            false,
            &mut send,
            nr,
        )
        .await?;
    }
    let execute = information(&mut connected.peer)
        .await?
        .asdu
        .ok_or_else(|| anyhow::anyhow!("no first Execute"))?;
    response(
        &mut connected.peer,
        &execute,
        Cause::ActivationCon,
        false,
        &mut send,
        3,
    )
    .await?;
    response(
        &mut connected.peer,
        &execute,
        Cause::ActivationTerm,
        false,
        &mut send,
        3,
    )
    .await?;
    let execute = information(&mut connected.peer)
        .await?
        .asdu
        .ok_or_else(|| anyhow::anyhow!("no second Execute"))?;
    response(
        &mut connected.peer,
        &execute,
        Cause::ActivationCon,
        true,
        &mut send,
        4,
    )
    .await?;
    let ControlOutcome::Indeterminate {
        evidence: Some(evidence),
        ..
    } = timeout(Duration::from_secs(2), owner).await???
    else {
        anyhow::bail!("selection remains unresolved");
    };
    assert_eq!(evidence["heldSelections"], json!([1]));
    assert_eq!(evidence["commands"][2]["result"], "protocolSucceeded");
    assert_eq!(evidence["commands"][3]["result"], "protocolRejected");
    connected.stop().await
}

/// A partly selected action cancels only its confirmed subset and proves every Execute unsent.
#[tokio::test]
async fn partial_selection_rejection_releases_confirmed_subset_without_execute() -> AnyhowResult<()>
{
    let mut connected = Connected::new(config()).await?;
    let audit = Audit::new(65536);
    let first = select_command(7)?;
    let second = select_command(8)?;
    let owner = launch(
        &connected,
        vec![first.clone(), second.clone()],
        context(&audit, Instant::now() + Duration::from_secs(5))?,
        ControlSendPhase::Action,
    );
    let mut send = 0;
    for (request, nr, negative) in [(&first, 1, false), (&second, 2, true)] {
        information(&mut connected.peer).await?;
        response(
            &mut connected.peer,
            request,
            Cause::ActivationCon,
            negative,
            &mut send,
            nr,
        )
        .await?;
    }
    let cancel = information(&mut connected.peer)
        .await?
        .asdu
        .ok_or_else(|| anyhow::anyhow!("no subset Cancel"))?;
    assert_eq!(cancel.identifier.transmission.cause, Cause::Deactivation);
    assert_eq!(cancel.raw, first.raw);
    response(
        &mut connected.peer,
        &cancel,
        Cause::DeactivationCon,
        false,
        &mut send,
        3,
    )
    .await?;
    let ControlOutcome::SelectionCancelled { evidence } =
        timeout(Duration::from_secs(2), owner).await???
    else {
        anyhow::bail!("confirmed subset must be released");
    };
    let commands = evidence["commands"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("native phase evidence absent"))?;
    assert_eq!(
        commands
            .iter()
            .filter(|item| item["phase"] == "execute" && item["result"] == "notSent")
            .count(),
        2
    );
    assert_eq!(
        commands
            .iter()
            .filter(|item| item["phase"] == "cancel")
            .count(),
        1
    );
    assert_eq!(evidence["heldSelections"], json!([]));
    connected.stop().await
}

/// Authority loss denies Cancel as well as Operate; the peer sees no additional side effect.
#[tokio::test]
async fn denied_cancel_keeps_selection_and_has_zero_cancel_wire_bytes() -> AnyhowResult<()> {
    let mut connected = Connected::new(config()).await?;
    let audit = Audit::new(65536);
    audit.deny_operate.store(true, Ordering::Release);
    audit.deny_cancel.store(true, Ordering::Release);
    let selected = select_command(7)?;
    let owner = launch(
        &connected,
        vec![selected.clone()],
        context(&audit, Instant::now() + Duration::from_secs(5))?,
        ControlSendPhase::ParameterWrite,
    );
    information(&mut connected.peer).await?;
    let mut send = 0;
    response(
        &mut connected.peer,
        &selected,
        Cause::ActivationCon,
        false,
        &mut send,
        1,
    )
    .await?;
    let ControlOutcome::Indeterminate {
        evidence: Some(evidence),
        ..
    } = timeout(Duration::from_secs(2), owner).await???
    else {
        anyhow::bail!("unreleased selection cannot complete");
    };
    assert_eq!(evidence["heldSelections"], json!([0]));
    assert_eq!(evidence["commands"][1]["result"], "notSent");
    assert!(
        timeout(Duration::from_millis(50), information(&mut connected.peer))
            .await
            .is_err()
    );
    connected.stop().await
}

/// Cancel uses the original deadline; its late positive reply releases only the original selection.
#[tokio::test]
async fn late_cancel_reply_is_joined_without_extending_any_send_deadline() -> AnyhowResult<()> {
    let mut connected = Connected::new(config()).await?;
    let audit = Audit::new(65536);
    audit.deny_operate.store(true, Ordering::Release);
    let selected = select_command(7)?;
    let owner = launch(
        &connected,
        vec![selected.clone()],
        context(&audit, Instant::now() + Duration::from_millis(180))?,
        ControlSendPhase::ParameterWrite,
    );
    information(&mut connected.peer).await?;
    let mut send = 0;
    response(
        &mut connected.peer,
        &selected,
        Cause::ActivationCon,
        false,
        &mut send,
        1,
    )
    .await?;
    let cancel = information(&mut connected.peer)
        .await?
        .asdu
        .ok_or_else(|| anyhow::anyhow!("no Cancel"))?;
    assert_eq!(cancel.identifier.transmission.cause, Cause::Deactivation);
    connected.peer.send(Apdu::supervisory(2)?).await?;
    time::sleep(Duration::from_millis(220)).await;
    assert!(matches!(
        timeout(Duration::from_secs(2), owner).await???,
        ControlOutcome::Indeterminate { .. }
    ));
    response(
        &mut connected.peer,
        &cancel,
        Cause::DeactivationCon,
        false,
        &mut send,
        2,
    )
    .await?;
    let callback = audit.wait_callback("cancelled").await?;
    assert_eq!(callback["cancelled"]["heldSelections"], json!([]));
    assert!(
        timeout(Duration::from_millis(40), information(&mut connected.peer))
            .await
            .is_err()
    );
    connected.stop().await
}

/// Phase images consume retained bytes, while a single logical control needs one count slot.
#[tokio::test]
async fn one_sbo_control_completes_with_one_native_count_slot() -> AnyhowResult<()> {
    let mut settings = config();
    settings.send_queue_capacity = 1;
    let mut connected = Connected::new(settings).await?;
    let audit = Audit::new(65536);
    let selected = select_command(7)?;
    let owner = launch(
        &connected,
        vec![selected.clone()],
        context(&audit, Instant::now() + Duration::from_secs(5))?,
        ControlSendPhase::ParameterWrite,
    );
    information(&mut connected.peer).await?;
    let mut send = 0;
    response(
        &mut connected.peer,
        &selected,
        Cause::ActivationCon,
        false,
        &mut send,
        1,
    )
    .await?;
    let execute = information(&mut connected.peer)
        .await?
        .asdu
        .ok_or_else(|| anyhow::anyhow!("no Execute"))?;
    response(
        &mut connected.peer,
        &execute,
        Cause::ActivationCon,
        false,
        &mut send,
        2,
    )
    .await?;
    response(
        &mut connected.peer,
        &execute,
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

/// A missing application reply cannot keep the caller in front of actual association shutdown.
#[tokio::test]
async fn link_ack_without_select_confirmation_finishes_waiter_but_retains_native_work(
) -> AnyhowResult<()> {
    let mut connected = Connected::new(config()).await?;
    let audit = Audit::new(65536);
    let selected = select_command(7)?;
    let owner = launch(
        &connected,
        vec![selected],
        context(&audit, Instant::now() + Duration::from_millis(120))?,
        ControlSendPhase::ParameterWrite,
    );
    information(&mut connected.peer).await?;
    connected.peer.send(Apdu::supervisory(1)?).await?;
    assert!(matches!(
        timeout(Duration::from_secs(2), owner).await???,
        ControlOutcome::Indeterminate { .. }
    ));
    assert!(connected.session.is_active().await);
    let next = Audit::new(65536);
    assert!(matches!(
        connected
            .session
            .execute_control(
                vec![command(7)?],
                context(&next, Instant::now() + Duration::from_secs(2))?,
                ControlSendPhase::ParameterWrite
            )
            .await?,
        ControlOutcome::NotSent { .. }
    ));
    assert!(next
        .events
        .lock()
        .map_err(|_| anyhow::anyhow!("audit poisoned"))?
        .is_empty());
    timeout(Duration::from_secs(2), connected.stop()).await??;
    Ok(())
}

/// An original late negative Select is definite rejection, without a new Execute or Cancel.
#[tokio::test]
async fn late_negative_select_records_original_rejection_after_waiter_completion(
) -> AnyhowResult<()> {
    let mut connected = Connected::new(config()).await?;
    let audit = Audit::new(65536);
    let selected = select_command(7)?;
    let owner = launch(
        &connected,
        vec![selected.clone()],
        context(&audit, Instant::now() + Duration::from_millis(120))?,
        ControlSendPhase::ParameterWrite,
    );
    information(&mut connected.peer).await?;
    connected.peer.send(Apdu::supervisory(1)?).await?;
    assert!(matches!(
        timeout(Duration::from_secs(2), owner).await???,
        ControlOutcome::Indeterminate { .. }
    ));
    let mut send = 0;
    response(
        &mut connected.peer,
        &selected,
        Cause::ActivationCon,
        true,
        &mut send,
        1,
    )
    .await?;
    let callback = audit.wait_callback("completion").await?;
    assert_eq!(callback["completion"], "Rejected");
    assert!(
        timeout(Duration::from_millis(60), information(&mut connected.peer))
            .await
            .is_err()
    );
    connected.stop().await
}
