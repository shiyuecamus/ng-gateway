//! Pure reply receiving ownership; no control execution or Session is started.

use super::*;
use crate::northward::latest_delivery;
use ng_gateway_domain::json_copy;
use ng_gateway_models::control::state::ControlOperationState;
use ng_gateway_native::budget::HostBudgetProvider;
use ng_gateway_runtime::admission::ByteLease as HostLease;
use ng_gateway_sdk::{
    control_operation::ControlReceipt, northward::model::WritePointResponseTarget,
};
use std::{
    alloc::Layout,
    error::Error as StdError,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
};
use tokio::time;

type TestResult<T = ()> = Result<T, Box<dyn StdError>>;

/// Receive actual typed graph, text and both Arc layers before constructing a native reply.
fn received_reply(
    receiving: &HostShared<HostDataLease>,
    reply: Shared<DataLease>,
) -> TestResult<Arc<NorthwardData>> {
    let labels = ["device", "value"]
        .into_iter()
        .try_fold(0usize, |total, text| {
            let layout = Layout::new::<[usize; 2]>()
                .extend(Layout::array::<u8>(text.len()).ok()?)
                .ok()?
                .0
                .pad_to_align();
            total.checked_add(layout.size())
        })
        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
    let envelope = Layout::new::<[usize; 2]>()
        .extend(Layout::new::<NorthwardData>())?
        .0
        .pad_to_align();
    receiving.grow(
        labels
            .checked_add(envelope.size())
            .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?,
    )?;
    // This is fixture source text. The actual resulting Value graph is admitted by production json_copy.
    let text = format!("[{}]", vec!["0"; 512].join(","));
    let evidence = json_copy::parse(receiving, &text)?.transfer(receiving)?;
    let target = WritePointResponseTarget {
        request_id: receiving.format(format_args!("native-owner-reply"))?,
        point_id: 7,
        device_id: 3,
        device_name: Arc::from("device"),
        point_key: Arc::from("value"),
    };
    let receipt = ControlReceipt {
        operation_id: Uuid::from_u128(1).try_into().expect("fixture operation"),
        state: ControlOperationState::ServiceAccepted,
        phase: None,
        reason: receiving.format(format_args!("retained history reason"))?,
        evidence: Some(evidence),
    };
    Ok(Arc::new(NorthwardData::WritePointResponse(
        WritePointResponse::operation(target, receipt, Utc::now(), reply),
    )))
}

fn host_receiving(original: &HostBudget) -> StdResult<HostShared<HostDataLease>> {
    HostShared::try_new(original, || {
        HostDataLease::from(HostLease::new(original.clone()))
    })
}

/// Queueing and dequeueing retain the actual reply graph until its last immutable Arc retires.
#[tokio::test]
async fn real_event_queue_retains_received_reply_until_last_arc() -> TestResult {
    let original = HostBudget::try_new(32 * 1024 * 1024)?;
    let (actor, _submitted, _state) = fixture(original.clone())?;
    // No actor start, plugin call, delivery task, registration or protocol is involved.
    actor
        .state
        .store(AppActorState::Running as u8, Ordering::Release);
    let baseline = original.used_bytes();
    let receiving = host_receiving(&original)?;
    let data = received_reply(&receiving, actor.retain_control_reply(receiving.clone())?)?;
    let encoded = latest_delivery::encoded_size(data.as_ref(), 16 * 1024)?;
    assert!(
        receiving.bytes() > encoded,
        "encoded bytes cannot stand in for the real Value graph"
    );
    let pointer = Arc::as_ptr(&data);
    assert!(actor.send_data(data).await?);
    drop(receiving);
    assert!(original.used_bytes() > baseline);
    let mut receiver = actor
        .reply_rx
        .lock()
        .map_err(|_| "fixture receiver poisoned")?
        .take()
        .ok_or("fixture receiver missing")?;
    let queued = time::timeout(Duration::from_secs(3), receiver.recv())
        .await?
        .ok_or("accepted reply was not queued")?
        .data;
    assert_eq!(Arc::as_ptr(&queued), pointer);
    let last = Arc::clone(&queued);
    drop(queued);
    assert!(original.used_bytes() > baseline);
    drop(last);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}

/// Decode cannot mint a receipt and neither quota equality nor a mixed-domain wrapper can bypass admission.
#[tokio::test]
async fn event_admission_rejects_unowned_foreign_and_mixed_domain_replies() -> TestResult {
    let original = HostBudget::try_new(32 * 1024 * 1024)?;
    let (actor, _submitted, _state) = fixture(original.clone())?;
    actor
        .state
        .store(AppActorState::Running as u8, Ordering::Release);
    let baseline = original.used_bytes();
    let receiving = host_receiving(&original)?;
    let source = received_reply(&receiving, actor.retain_control_reply(receiving.clone())?)?;
    let bytes = serde_json::to_vec(source.as_ref())?;
    let decoded: NorthwardData = serde_json::from_slice(&bytes)?;
    assert!(
        matches!(&decoded, NorthwardData::WritePointResponse(reply) if reply.receiving().is_none())
    );
    assert!(matches!(
        actor.send_data(Arc::new(decoded)).await,
        Err(NGError::DataAdmission)
    ));
    drop(source);
    drop(receiving);
    assert_eq!(original.used_bytes(), baseline);

    let foreign = HostBudget::try_new(original.limit())?;
    let sdk_foreign = HostBudgetProvider::retained_sdk(&foreign)?;
    let foreign_baseline = foreign.used_bytes();
    for mixed_control in [false, true] {
        let control = if mixed_control {
            &actor.reply_budget
        } else {
            &sdk_foreign
        };
        let receiving = host_receiving(&foreign)?;
        assert!(matches!(
            actor.retain_control_reply(receiving.clone()),
            Err(NGError::DataAdmission)
        ));
        let reply = Shared::try_new(control, || {
            (
                DataLease::from(ByteLease::new(sdk_foreign.clone())),
                receiving.clone(),
            )
        })?
        .map(|owner| &owner.0);
        let data = received_reply(&receiving, reply)?;
        assert!(matches!(
            actor.send_data(data).await,
            Err(NGError::DataAdmission)
        ));
        drop(receiving);
        assert_eq!(original.used_bytes(), baseline);
        assert_eq!(foreign.used_bytes(), foreign_baseline);
    }
    Ok(())
}

/// Actor and plugin diagnostics retain their real original owner through terminal classification.
#[tokio::test]
async fn received_actor_and_terminal_errors_keep_owner_display_and_retry_classification(
) -> TestResult {
    let original = HostBudget::try_new(32 * 1024 * 1024)?;
    let (actor, _submitted, _state) = fixture(original.clone())?;
    let baseline = original.used_bytes();
    let receiving = host_receiving(&original)?;
    let reply = actor.retain_control_reply(receiving.clone())?;
    let error = actor
        .send_data(received_reply(&receiving, reply)?)
        .await
        .err()
        .ok_or("unstarted actor accepted a reply")?;
    assert!(matches!(&error, NGError::StdError(_)));
    assert_eq!(
        error.to_string(),
        "Invalid state error: App 701 is not running"
    );
    drop(receiving);
    assert!(original.used_bytes() > baseline);
    drop(error);
    assert_eq!(original.used_bytes(), baseline);

    for message in [
        "Write response target differs from the admitted request",
        "OPC UA pending write owner is poisoned",
    ] {
        let receiving = Shared::try_new(&actor.reply_budget, || {
            DataLease::from(ByteLease::new(actor.reply_budget.clone()))
        })?;
        let text = receiving.format(format_args!("{message}"))?;
        let error =
            NorthwardError::ReceivedGatewayError(BackingOwner::new(text, receiving.clone()));
        let terminal = classify_admission(error);
        assert!(
            matches!(&terminal.error, DeliveryError::Transient(text) if text == &format!("Gateway error: {message}"))
        );
        assert_eq!(
            terminal.to_string(),
            format!("transient delivery failure: Gateway error: {message}")
        );
        drop(receiving);
        assert!(original.used_bytes() > baseline);
        drop(terminal);
        assert_eq!(original.used_bytes(), baseline);
    }

    // Admission classification serves every payload. Preserve each native cause
    // and the previous Transient Display without constructing its String in production.
    for kind in [
        StdErrorKind::OutOfMemory,
        StdErrorKind::InvalidInput,
        StdErrorKind::InvalidData,
    ] {
        let native = NorthwardError::MemoryAdmission { kind };
        let previous_display = DeliveryError::Transient(native.to_string()).to_string();
        let before = original.used_bytes();
        let classified = classify_admission(native);
        assert!(matches!(
            &classified.error,
            DeliveryError::ReceivingCapacity { kind: actual } if *actual == kind
        ));
        assert_eq!(classified.to_string(), previous_display);
        assert!(!classified.error.is_rejected());
        // Debug intentionally exposes the new typed shape and the retained kind;
        // it is not claimed to reproduce the old Transient(String) Debug shape.
        let diagnostic = format!("{:?}", classified.error);
        assert!(diagnostic.contains("ReceivingCapacity"));
        assert!(diagnostic.contains(&format!("{kind:?}")));
        drop(classified);
        assert_eq!(original.used_bytes(), before);
    }

    let receiving = Shared::try_new(&actor.reply_budget, || {
        DataLease::from(ByteLease::new(actor.reply_budget.clone()))
    })?;
    let text = receiving.format(format_args!("retained fixed native failure"))?;
    let error = NorthwardError::ReceivedGatewayError(BackingOwner::new(text, receiving.clone()));
    let pressure = original
        .reserve(original.limit() - original.used_bytes())
        .ok_or_else(|| IoError::from(StdErrorKind::OutOfMemory))?;
    let terminal = classify_admission(error);
    assert!(matches!(
        &terminal.error,
        DeliveryError::ReceivingCapacity {
            kind: StdErrorKind::OutOfMemory
        }
    ));
    assert_eq!(
        terminal.to_string(),
        DeliveryError::Transient(
            NorthwardError::MemoryAdmission {
                kind: StdErrorKind::OutOfMemory,
            }
            .to_string()
        )
        .to_string()
    );
    let fixed = classify_admission(NorthwardError::MemoryAdmission {
        kind: StdErrorKind::OutOfMemory,
    });
    assert!(matches!(
        &fixed.error,
        DeliveryError::ReceivingCapacity {
            kind: StdErrorKind::OutOfMemory
        }
    ));
    drop(fixed);
    drop(pressure);
    drop(receiving);
    assert!(original.used_bytes() > baseline);
    drop(terminal);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
