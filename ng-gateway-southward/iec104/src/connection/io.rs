//! One IEC104 I/O owner drives link, confirmations and read-service candidates.
use super::{
    application,
    interrogation::Boundary,
    state::{ConnectionLifecycle, Observation, SessionEvent, SessionState},
    Connection, ConnectionConfig, OutboundI, Priority, ReceivedAsdu, Request, Transport,
    TransportWritten, CONTROL_QUEUED, CONTROL_WRITING,
};
use crate::{commissioning, connection::application::Owners, error::Error, framing::Codec};
use bytes::Bytes;
use chrono::Utc;
use futures::StreamExt;
use futures_util::SinkExt;
use ng_proto_iec104::{
    asdu::Asdu,
    frame::{Apdu, Error as FrameError, Function, Kind, Sequence},
    link::{Due, Error as LinkError},
    window::ReceiveAck,
};
use std::{
    collections::VecDeque,
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};
use tokio::{
    select,
    sync::mpsc,
    task::JoinSet,
    time::{interval, sleep_until, Instant as TimeInstant},
};
use tokio_util::{codec::Framed, sync::CancellationToken};

pub(super) async fn run_connection_with_stream(
    session: Arc<Connection>,
    transport: Transport,
    config: ConnectionConfig,
    cancel: CancellationToken,
) {
    let mut framed = Framed::new(transport, Codec);
    if session.control_budget.is_none() || session.interrogation_budget.is_none() {
        let _ = session.lifecycle_tx.send(ConnectionLifecycle::Failed(
            "invalid IEC104 application count or byte budget".into(),
        ));
        return;
    }
    let mut state = match SessionState::new(&config, Instant::now()) {
        Ok(state) => state,
        Err(error) => {
            let _ = session
                .lifecycle_tx
                .send(ConnectionLifecycle::Failed(error.to_string()));
            return;
        }
    };
    let (tx, mut rx) = mpsc::channel::<Request>(config.send_queue_capacity);
    session.sender.store(Some(Arc::new(tx.clone())));
    let _ = session.events_tx.send(SessionEvent::LifecycleChanged(
        ConnectionLifecycle::Handshaking,
    ));
    let _ = session.lifecycle_tx.send(ConnectionLifecycle::Handshaking);

    let mut tick = interval(Duration::from_millis(100));

    // high-priority backlog when window is full; bounded VecDeque
    let mut hi_queue: VecDeque<(OutboundI, usize)> = VecDeque::new();
    let mut hi_queue_bytes: usize = 0;
    let mut applications = Owners::new();
    let mut boundary = Boundary::default();
    let mut controls = JoinSet::new();
    let control_stop = CancellationToken::new();

    // default to inactive, require STARTDT confirm
    let _ = session.events_tx.send(SessionEvent::LifecycleChanged(
        ConnectionLifecycle::Inactive,
    ));
    let _ = session.lifecycle_tx.send(ConnectionLifecycle::Inactive);
    if let Err(e) = send_link_frame(
        &mut framed,
        Apdu::unnumbered(Function::StartActivation),
        &cancel,
        Duration::from_millis(config.t1_ms),
    )
    .await
    {
        tracing::warn!(error=%e, "send STARTDT failed");
        let _ = session
            .events_tx
            .send(SessionEvent::LifecycleChanged(ConnectionLifecycle::Closing));
        let _ = session.lifecycle_tx.send(ConnectionLifecycle::Closing);
        // Drop buffered bytes; close() could flush an interrupted frame.
        drop(framed);
        session.sender.store(None);
        let _ = session
            .events_tx
            .send(SessionEvent::LifecycleChanged(ConnectionLifecycle::Closed));
        let _ = session.lifecycle_tx.send(ConnectionLifecycle::Closed);
        return;
    }

    if let Err(error) = Duration::try_from(Observation {
        origin: state.origin,
        observed: Instant::now(),
    })
    .map_err(|_| LinkError::Time)
    .and_then(|time| state.link.written(Function::StartActivation, time))
    {
        tracing::error!(%error,"initial STARTDT write could not establish link obligation");
        session.sender.store(None);
        let _ = session.lifecycle_tx.send(ConnectionLifecycle::Closed);
        return;
    }

    'connection: loop {
        // The peer may have no send slots left once w is reached. Neither
        // the housekeeping period nor a busy caller may defer this receipt.
        let wake = match state.window.receive_acknowledgement(state.origin.elapsed()) {
            Ok(ReceiveAck::Idle) => None,
            Ok(ReceiveAck::At(at)) => {
                let Some(deadline) = state.origin.checked_add(at) else {
                    tracing::error!("IEC104 receive timer overflow");
                    break;
                };
                Some(TimeInstant::from_std(deadline))
            }
            Ok(ReceiveAck::Due) => {
                let ack = Apdu::supervisory(u16::from(state.window.receive_sequence()));
                if let Err(error) = send_link_frame(
                    &mut framed,
                    ack,
                    &cancel,
                    Duration::from_millis(config.t1_ms),
                )
                .await
                {
                    tracing::warn!(%error,"send S-ACK failed");
                    break;
                }
                state.window.receive_acknowledgement_written();
                if let Err(error) = state.link.traffic(state.origin.elapsed()) {
                    tracing::error!(%error,"S-frame receipt time invalid");
                    break;
                }
                None
            }
            Err(error) => {
                tracing::error!(%error,"invalid receive acknowledgement time");
                break;
            }
        };
        // Keep inbound acknowledgements fair against a continuously busy caller queue.
        select! {
            _ = cancel.cancelled() => { break; }
            _ = async { if let Some(at)=wake{sleep_until(at).await;} }, if wake.is_some()=>continue,
            completed = controls.join_next(), if !controls.is_empty() => {
                if !matches!(completed, Some(Ok(Ok(())))) {
                    tracing::error!(?completed, "IEC104 confirmation owner failed; closing association");
                    break;
                }
            }
            _ = tick.tick() => {
                let now = Instant::now();
                let Some(elapsed)=now.checked_duration_since(state.origin) else {
                    tracing::error!("monotonic window origin is in the future");break;
                };
                // Expired controls must release backlog capacity even while k is full.
                prune_abandoned_controls(&mut hi_queue, &mut hi_queue_bytes);
                // Periodic supervision is independent of the receive threshold.
                // A missing peer acknowledgement terminates this association.
                // Expiry cannot advance N(R) or open a slot for a queued command.
                let expired = match state.window.expired(elapsed) {
                    Ok(value)=>value,
                    Err(error)=> { tracing::error!(%error,"invalid transmission expiry time");break; }
                };
                if let Some(sequence) = expired {
                    let _ = session.events_tx.send(SessionEvent::T1Timeout);
                    tracing::warn!(sequence=u16::from(sequence), "t1 acknowledgement timeout; closing session");
                    break;
                }

                let link_due=match state.link.due(elapsed) {
                    Ok(due)=>due,
                    Err(error)=>{tracing::error!(%error,"invalid link timer input");break;}
                };
                match link_due {
                    Due::Expired(function)=>{tracing::error!(?function,"t1 link confirmation timeout");break;}
                    Due::Test=>{
                        if let Err(error)=state.link.prepare(Function::TestActivation) {tracing::error!(%error,"TESTFR already pending");break;}
                        if let Err(error)=send_link_frame(&mut framed,Apdu::unnumbered(Function::TestActivation),&cancel,Duration::from_millis(config.t1_ms)).await {tracing::warn!(%error,"send TESTFR failed");break;}
                        if let Err(error)=Duration::try_from(Observation {origin:state.origin,observed:Instant::now()}).map_err(|_|LinkError::Time).and_then(|time|state.link.written(Function::TestActivation,time)) {tracing::error!(%error,"TESTFR receipt invalid");break;}
                    }
                    Due::None=>{},
                }

                // flush high-priority backlog first when window allows
                if state.link.active()
                    && state.window.available_slots()>0
                {
                    let mut slots = state.window.available_slots();
                    while slots > 0 {
                        if let Some((request, size_bytes)) = hi_queue.pop_front() {
                            hi_queue_bytes = hi_queue_bytes.saturating_sub(size_bytes);
                            match write_i_frame(&mut framed, &mut state, request, &cancel, &mut applications).await {
                                WriteDisposition::Written => slots -= 1,
                                WriteDisposition::Skipped => {},
                                WriteDisposition::Close => break 'connection,
                            }
                        } else {
                            break;
                        }
                    }
                    // low-priority: flush by age or when empty window
                    if hi_queue.is_empty()
                        && config.low_prio_flush_max_age_ms > 0
                        && state.should_flush_low_prio(now, config.low_prio_flush_max_age_ms)
                    {
                        if let Some(asdu) = state.take_last_low_prio() {
                            match OutboundI::new(asdu, Priority::Low) {
                                Ok(request) => { let _ = tx.try_send(Request::I(request)); },
                                Err(error) => tracing::warn!(%error, "invalid merged ASDU"),
                            }
                        }
                    }
                }


            }

            // app -> wire
            maybe_req = rx.recv() => {
                match maybe_req {
                    Some(Request::I(mut request)) => {
                        prune_abandoned_controls(&mut hi_queue, &mut hi_queue_bytes);
                        // Admission and dequeue share one absolute operation boundary.
                        if let Some(error) = request.rejection() {
                            request.reject(error);
                            continue;
                        }
                        if !state.link.active() {
                            request.reject(Error::ErrNotActive);
                            continue;
                        }
                        let size_bytes = Apdu::information_wire_size(&request.asdu);
                        let has_bytes = state.window.pending_bytes()
                            .saturating_add(hi_queue_bytes)
                            .saturating_add(size_bytes) <= config.max_pending_asdu_bytes;
                        if state.window.available_slots()==0 || !hi_queue.is_empty() {
                            match request.priority {
                                Priority::High => {
                                    if hi_queue.len() < config.send_queue_capacity && has_bytes {
                                        hi_queue.push_back((request, size_bytes));
                                        hi_queue_bytes += size_bytes;
                                    } else {
                                        request.reject(Error::ErrControlQueueFull);
                                        let _ = session.events_tx.send(SessionEvent::WindowFullDrop);
                                    }
                                }
                                Priority::Low => {
                                    if config.discard_low_priority_when_window_full {
                                        let _ = session.events_tx.send(SessionEvent::WindowFullDrop);
                                    } else if config.merge_low_priority {
                                        state.set_last_low_prio(request.asdu, Instant::now());
                                        let _ = session.events_tx.send(SessionEvent::LowPriorityMerged);
                                    } else if hi_queue.len() < config.send_queue_capacity && has_bytes {
                                        hi_queue.push_back((request, size_bytes));
                                        hi_queue_bytes += size_bytes;
                                    } else {
                                        let _ = session.events_tx.send(SessionEvent::WindowFullDrop);
                                    }
                                }
                            }
                            continue;
                        }
                        if !has_bytes {
                            request.reject(Error::ErrControlQueueFull);
                            let _ = session.events_tx.send(SessionEvent::MemoryBudgetDrop);
                            continue;
                        }
                        if matches!(write_i_frame(&mut framed, &mut state, request, &cancel, &mut applications).await, WriteDisposition::Close) {
                            break;
                        }
                    }
                    Some(Request::U(u)) => {
                        if let Err(error)=state.link.prepare(u) {tracing::warn!(%error,"duplicate link activation refused");continue;}
                        if let Err(error)=send_link_frame(&mut framed,Apdu::unnumbered(u),&cancel,Duration::from_millis(config.t1_ms)).await {tracing::warn!(%error,"send U-frame failed");break;}
                        if let Err(error)=Duration::try_from(Observation {origin:state.origin,observed:Instant::now()}).map_err(|_|LinkError::Time).and_then(|time|state.link.written(u,time)) {tracing::error!(%error,"U-frame receipt invalid");break;}
                    }
                    Some(Request::Batch(batch)) => {
                        if controls.len() >= config.send_queue_capacity {
                            batch.reject();
                        } else {
                            controls.spawn(batch.run(Arc::clone(&session), control_stop.clone()));
                        }
                    }
                    None => { break; }
                }
            }

            // wire -> app
            maybe_apdu = framed.next() => {
                match maybe_apdu {
                    Some(Ok(apdu)) => {
                        let now=Instant::now();
                        let Some(elapsed)=now.checked_duration_since(state.origin) else {
                            tracing::error!("monotonic window origin is in the future");break;
                        };
                        if let Err(error)=state.link.traffic(elapsed) {tracing::error!(%error,"invalid received link time");break;}
                        match apdu.header.kind() {
                            Kind::Information {send,receive} => {
                                if !state.link.active() {tracing::error!("I-frame arrived before active data transfer");break;}
                                if state.window.received(send, receive, elapsed).is_err() {
                                    tracing::error!("invalid ack or seq"); break;
                                }

                                if let Some(asdu) = apdu.asdu {
                                    if !application::receive(&mut applications, &asdu, send, receive, state.window.acknowledged_count(),boundary) {
                                        let received = ReceivedAsdu { asdu, received_at: now, received_time: Utc::now() };
                                        let Some(ordinal)=boundary.enqueued.checked_add(boundary.dropped).and_then(|n|n.checked_add(1)) else {
                                            tracing::error!("IEC104 source sequence exhausted");
                                            break;
                                        };
                                        // Only the detached payload can remain in the queue.
                                        // The optional observer borrows the original codec frame.
                                        let queued = ReceivedAsdu {
                                            asdu: Asdu {identifier:received.asdu.identifier, raw:Bytes::copy_from_slice(&received.asdu.raw)},
                                            ..received
                                        };
                                        let result = session.asdu_tx.offer(queued,ordinal,u16::from(send));
                                        if let Some(admitted) = result {
                                            commissioning::observe(&session.observation,&received,admitted);
                                        }
                                        match result {
                                            Some(true) => {
                                                let Some(next)=boundary.enqueued.checked_add(1) else{tracing::error!("IEC104 monitor sequence exhausted");break;};
                                                boundary.enqueued=next;
                                            },
                                            Some(false) => {
                                                boundary.dropped+=1;
                                                if session.asdu_drops.try_update(Ordering::AcqRel, Ordering::Acquire, |value|value.checked_add(1)).is_err() {
                                                    tracing::error!("IEC104 inbound loss counter exhausted");break;
                                                }
                                            },
                                            None => {
                                                tracing::warn!("IEC104 application consumer closed");break;
                                            }
                                        }
                                    }
                                }
                            }
                            Kind::Unnumbered(function) => {
                                match function {
                                    Function::StartConfirmation => {
                                        if let Err(error)=state.link.confirmed(function,elapsed) {tracing::error!(%error,"invalid STARTDT confirmation");break;}
                                        let _ = session.events_tx.send(SessionEvent::LifecycleChanged(ConnectionLifecycle::Active));
                                        let _ = session.lifecycle_tx.send(ConnectionLifecycle::Active);
                                    }
                                    Function::StopConfirmation => {
                                        if let Err(error)=state.link.confirmed(function,elapsed) {tracing::error!(%error,"invalid STOPDT confirmation");break;}
                                        let _ = session.events_tx.send(SessionEvent::LifecycleChanged(ConnectionLifecycle::Inactive));
                                        let _ = session.lifecycle_tx.send(ConnectionLifecycle::Inactive);
                                    }
                                    Function::TestConfirmation => {
                                        if let Err(error)=state.link.confirmed(function,elapsed) {tracing::error!(%error,"invalid TESTFR confirmation");break;}
                                    }
                                    Function::StartActivation => {
                                        if let Err(e) = send_link_frame(&mut framed, Apdu::unnumbered(Function::StartConfirmation), &cancel,Duration::from_millis(config.t1_ms)).await {
                                            tracing::warn!(error=%e, "send STARTDT_CONFIRM failed");
                                            break;
                                        } else {
                                            if let Err(error)=Duration::try_from(Observation {origin:state.origin,observed:Instant::now()}).map_err(|_|LinkError::Time).and_then(|time|state.link.written(Function::StartConfirmation,time)) {tracing::error!(%error,"link response receipt invalid");break;}
                                            let _ = session.events_tx.send(SessionEvent::LifecycleChanged(ConnectionLifecycle::Active));
                                            let _ = session.lifecycle_tx.send(ConnectionLifecycle::Active);
                                        }
                                    }
                                    Function::StopActivation => {
                                        if let Err(e) = send_link_frame(&mut framed, Apdu::unnumbered(Function::StopConfirmation), &cancel,Duration::from_millis(config.t1_ms)).await {
                                            tracing::warn!(error=%e, "send STOPDT_CONFIRM failed");
                                            break;
                                        } else {
                                            if let Err(error)=Duration::try_from(Observation {origin:state.origin,observed:Instant::now()}).map_err(|_|LinkError::Time).and_then(|time|state.link.written(Function::StopConfirmation,time)) {tracing::error!(%error,"link response receipt invalid");break;}
                                            let _ = session.events_tx.send(SessionEvent::LifecycleChanged(ConnectionLifecycle::Inactive));
                                            let _ = session.lifecycle_tx.send(ConnectionLifecycle::Inactive);
                                        }
                                    }
                                    Function::TestActivation => {
                                         if let Err(e) = send_link_frame(&mut framed, Apdu::unnumbered(Function::TestConfirmation), &cancel,Duration::from_millis(config.t1_ms)).await {
                                            tracing::warn!(error=%e, "send TESTFR_CONFIRM failed");
                                            break;
                                        }
                                        if let Err(error)=Duration::try_from(Observation {origin:state.origin,observed:Instant::now()}).map_err(|_|LinkError::Time).and_then(|time|state.link.written(Function::TestConfirmation,time)) {tracing::error!(%error,"TESTFR response receipt invalid");break;}
                                    }
                                }
                            }
                            Kind::Supervisory {receive} => {
                                if state.window.acknowledge(receive).is_err() { tracing::error!("invalid s-ack"); break; }
                            }
                        }
                    }
                    Some(Err(error)) => {
                        tracing::warn!(%error, "IEC104 frame receive failed");
                        break;
                    }
                    None => { break; }
                }
            }
        }
    }
    // on exit, ensure lifecycle transitions to Closing -> Closed once
    // avoid duplicate Closing if already set
    match session.current_lifecycle() {
        ConnectionLifecycle::Closing
        | ConnectionLifecycle::Closed
        | ConnectionLifecycle::Failed(_) => {}
        _ => {
            let _ = session
                .events_tx
                .send(SessionEvent::LifecycleChanged(ConnectionLifecycle::Closing));
            let _ = session.lifecycle_tx.send(ConnectionLifecycle::Closing);
        }
    }
    // Closing a Sink flushes its write buffer. An interrupted control frame must
    // never escape on a later flush, so this association is discarded instead.
    drop(framed);
    session.sender.store(None);
    control_stop.cancel();
    applications.clear();
    for (mut request, _) in hi_queue {
        request.reject(Error::ErrControlNotSent);
    }
    while let Ok(request) = rx.try_recv() {
        match request {
            Request::I(mut request) => request.reject(Error::ErrControlNotSent),
            Request::Batch(batch) => batch.reject(),
            Request::U(_) => {}
        }
    }
    drop(rx);
    while let Some(result) = controls.join_next().await {
        if !matches!(result, Ok(Ok(()))) {
            tracing::error!(?result, "IEC104 confirmation owner failed during drain");
        }
    }
    let _ = session
        .events_tx
        .send(SessionEvent::LifecycleChanged(ConnectionLifecycle::Closed));
    let _ = session.lifecycle_tx.send(ConnectionLifecycle::Closed);
}

/// Cancelled/expired work cannot keep consuming slots until the peer acknowledges.
fn prune_abandoned_controls(queue: &mut VecDeque<(OutboundI, usize)>, bytes: &mut usize) {
    queue.retain_mut(|(request, size)| {
        if let Some(error) = request.rejection() {
            request.reject(error);
            *bytes = bytes.saturating_sub(*size);
            false
        } else {
            true
        }
    });
}

/// Cancellation drops this send future; the caller must then discard Framed.
async fn send_link_frame(
    framed: &mut Framed<Transport, Codec>,
    frame: Result<Apdu, FrameError>,
    cancel: &CancellationToken,
    send_timeout: Duration,
) -> Result<(), Error> {
    let deadline = Instant::now()
        .checked_add(send_timeout)
        .ok_or(Error::ErrSendRequestTimeout)?;
    let frame = frame.map_err(|error| Error::ErrAnyHow(error.into()))?;
    tokio::select! {
        biased;
        _ = sleep_until(TimeInstant::from_std(deadline)) => Err(Error::ErrSendRequestTimeout),
        _ = cancel.cancelled() => Err(Error::ErrUseClosedConnection),
        result = framed.send(frame) => result.map_err(Error::ErrAnyHow),
    }
}

/// An interrupted write always terminates this exact Framed association.
enum WriteDisposition {
    Written,
    Skipped,
    Close,
}

async fn write_i_frame(
    framed: &mut Framed<Transport, Codec>,
    state: &mut SessionState,
    mut request: OutboundI,
    session_cancel: &CancellationToken,
    applications: &mut Owners,
) -> WriteDisposition {
    if let Some(error) = request.rejection() {
        request.reject(error);
        return WriteDisposition::Skipped;
    }
    if request
        .application
        .as_ref()
        .is_some_and(|pending| applications.contains_key(&pending.target()))
    {
        request.reject(Error::ErrApplicationTargetBusy);
        return WriteDisposition::Skipped;
    }
    if let Some(control) = request.control.as_ref() {
        if control
            .phase
            .compare_exchange(
                CONTROL_QUEUED,
                CONTROL_WRITING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            request.reject(Error::ErrSendRequestCancelled);
            return WriteDisposition::Skipped;
        }
    }
    let wire_bytes = Apdu::information_wire_size(&request.asdu);
    let send_sequence = u16::from(state.window.send_sequence());
    let frame = match Apdu::information(
        request.asdu,
        send_sequence,
        u16::from(state.window.receive_sequence()),
    ) {
        Ok(frame) => frame,
        Err(error) => {
            if let Some(control) = request.control {
                let _ = control.reply.send(Err(Error::ErrAnyHow(error.into())));
            }
            return WriteDisposition::Skipped;
        }
    };
    let result = if let Some(control) = request.control.as_ref() {
        tokio::select! {
            biased;
            _ = session_cancel.cancelled() => Err(Error::ErrControlWriteCancelled),
            _ = control.cancel.cancelled() => Err(Error::ErrControlWriteCancelled),
            _ = sleep_until(TimeInstant::from_std(control.deadline)) => Err(Error::ErrControlWriteTimeout),
            result = framed.send(frame) => result.map_err(Error::ErrAnyHow),
        }
    } else {
        tokio::select! {
            biased;
            _ = session_cancel.cancelled() => Err(Error::ErrUseClosedConnection),
            result = framed.send(frame) => result.map_err(Error::ErrAnyHow),
        }
    };
    match result {
        Ok(()) => {
            let Some(elapsed) = Instant::now().checked_duration_since(state.origin) else {
                tracing::error!("completed write has an invalid monotonic origin");
                if let Some(control) = request.control {
                    let _ = control.reply.send(Err(Error::ErrControlWriteCancelled));
                }
                return WriteDisposition::Close;
            };
            let sequence = match Sequence::try_from(send_sequence) {
                Ok(sequence) => sequence,
                Err(error) => {
                    tracing::error!(%error,"completed write has invalid sequence");
                    return WriteDisposition::Close;
                }
            };
            if let Err(error) = state.window.written(sequence, wire_bytes, elapsed) {
                tracing::error!(%error,"completed write cannot enter exact window");
                if let Some(control) = request.control {
                    let _ = control.reply.send(Err(Error::ErrAnyHow(error.into())));
                }
                return WriteDisposition::Close;
            }
            if let Err(error) = state.link.traffic(elapsed) {
                tracing::error!(%error,"completed I-frame receipt time invalid");
                if let Some(control) = request.control {
                    let _ = control.reply.send(Err(Error::ErrControlWriteCancelled));
                }
                return WriteDisposition::Close;
            }
            let receipt = TransportWritten {
                send_sequence,
                wire_bytes,
            };
            if let Some(mut pending) = request.application {
                pending.written(receipt, state.window.written_count());
                applications.insert(pending.target(), pending);
            }
            if let Some(control) = request.control {
                if control.reply.send(Ok(receipt)).is_err() {
                    // A cancellation can win on another executor after send() returned
                    // but before the receipt was published. Do not retain an orphan
                    // confirmation or permit later writes on that association.
                    return WriteDisposition::Close;
                }
            }
            WriteDisposition::Written
        }
        Err(error) => {
            tracing::warn!(%error, "I-frame write failed; discarding association without flushing");
            if let Some(control) = request.control {
                let _ = control.reply.send(Err(error));
            }
            WriteDisposition::Close
        }
    }
}
