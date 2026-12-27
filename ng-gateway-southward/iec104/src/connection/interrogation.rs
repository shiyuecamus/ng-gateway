//! Bounded read-only query ownership, including post-deadline response fences.

use super::{state::ConnectionConfig, Connection, Error, OutboundI, Priority, TransportWritten};
use crate::connection::application::{
    Owners, Pending as ApplicationPending, Target as ApplicationTarget,
};
use ng_gateway_sdk::cancellation::Cancellation;
use ng_proto_iec104::{
    asdu::{Asdu, TypeId},
    command::{Message, Request},
    frame::{Apdu, Sequence, MIN_INFORMATION_BYTES},
    interrogation::{Conclusion, Kind, Progress, Target, Transaction},
};
use oneshot::Sender;
use std::{mem, sync::Arc, time::Instant};
use tokio::{
    sync::{oneshot, OwnedSemaphorePermit, Semaphore},
    time,
};

/// Logical query retention is independent from control and APCI in-flight budgets.
#[derive(Debug)]
pub(super) struct Budget {
    count: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
}

impl Budget {
    pub(super) fn new(config: &ConnectionConfig) -> Option<Self> {
        if config.send_queue_capacity == 0
            || config.send_queue_capacity > ConnectionConfig::MAX_CONTROL_CAPACITY
            || config.max_pending_asdu_bytes < MIN_INFORMATION_BYTES
            || config.max_pending_asdu_bytes > ConnectionConfig::MAX_CONTROL_CAPACITY
        {
            return None;
        }
        Some(Self {
            count: Arc::new(Semaphore::new(config.send_queue_capacity)),
            bytes: Arc::new(Semaphore::new(config.max_pending_asdu_bytes)),
        })
    }

    fn reserve(&self, asdu: &Asdu) -> Result<Reservation, Error> {
        let retained = mem::size_of::<ApplicationPending>()
            + mem::size_of::<Asdu>()
            + 3 * Apdu::information_wire_size(asdu);
        let retained = u32::try_from(retained).map_err(|_| Error::ErrInterrogationCapacity)?;
        let count = Arc::clone(&self.count)
            .try_acquire_owned()
            .map_err(|_| Error::ErrInterrogationCapacity)?;
        let bytes = Arc::clone(&self.bytes)
            .try_acquire_many_owned(retained)
            .map_err(|_| Error::ErrInterrogationCapacity)?;
        Ok(Reservation {
            _count: count,
            _bytes: bytes,
        })
    }
}

#[derive(Debug)]
struct Reservation {
    _count: OwnedSemaphorePermit,
    _bytes: OwnedSemaphorePermit,
}

/// Confirmations and monitoring are delivered on independent queues. The
/// actual association owner stamps both boundaries in receive order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Boundary {
    /// Successfully queued monitoring ASDUs before this confirmation.
    pub enqueued: u64,
    /// Loss observed by the same owner up to this boundary.
    pub dropped: u64,
}

/// A remote lifecycle conclusion does not assert complete gateway point coverage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Completion {
    pub target: Target,
    pub qualifier: u8,
    pub written: TransportWritten,
    pub transmission_ordinal: u64,
    /// Original COT, N(S), N(R) of positive acceptance, if present.
    pub acceptance: Option<(u8, u16, u16)>,
    /// Original COT, N(S), N(R) of the definitive response.
    pub terminal: (u8, u16, u16),
    pub result: Conclusion,
    /// Queue boundary at positive acceptance. A rejected request has no start.
    pub begin: Option<Boundary>,
    /// All entries through this ordinal must be consumed before claiming completion.
    pub end: Boundary,
}

/// The caller may leave; native matching facts and reservations remain until
/// actual termination or association teardown, preventing cross-query inheritance.
#[derive(Debug)]
pub(super) struct Pending {
    transaction: Transaction,
    written: Option<TransportWritten>,
    ordinal: u64,
    acceptance: Option<(u8, u16, u16)>,
    begin: Option<Boundary>,
    reply: Sender<Completion>,
    _reservation: Reservation,
}

impl Pending {
    pub(super) fn target(&self) -> Target {
        self.transaction.target()
    }

    pub(super) fn written(&mut self, receipt: TransportWritten, ordinal: u64) {
        self.written = Some(receipt);
        self.ordinal = ordinal;
    }
}

impl Connection {
    /// Await exact GI/read-CI completion using the original absolute deadline.
    /// Dropping/cancelling before writer admission prevents late transmission;
    /// after a complete write, only the original native owner can clear its fence.
    pub async fn interrogate(
        &self,
        asdu: Asdu,
        deadline: Instant,
        cancel: Cancellation,
    ) -> Result<Completion, Error> {
        let transaction = Transaction::try_from(Request::try_from(Message::try_from((
            asdu.identifier,
            asdu.raw.as_ref(),
        ))?)?)?;
        let reservation = self
            .interrogation_budget
            .as_ref()
            .ok_or(Error::ErrInterrogationCapacity)?
            .reserve(&asdu)?;
        let cancel = cancel.request()?;
        let _caller = cancel.clone().cancel_on_drop();
        let (reply, response) = oneshot::channel();
        let mut outbound = OutboundI::new(asdu, Priority::High)?;
        outbound.application = Some(Box::new(ApplicationPending::Interrogation(Pending {
            transaction,
            written: None,
            ordinal: 0,
            acceptance: None,
            begin: None,
            reply,
            _reservation: reservation,
        })));
        self.submit_control(outbound, deadline, cancel.clone())
            .await?;
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Error::ErrInterrogationCancelled),
            _ = time::sleep_until(deadline.into()) => Err(Error::ErrInterrogationTimeout),
            result = response => result.map_err(|_| Error::ErrUseClosedConnection),
        }
    }
}

pub(super) fn receive(
    owners: &mut Owners,
    asdu: &Asdu,
    send: Sequence,
    receive: Sequence,
    acknowledged_count: u64,
    boundary: Boundary,
) -> bool {
    let kind = if asdu.identifier.type_id == TypeId::C_IC_NA_1 {
        Kind::General
    } else {
        Kind::Counter
    };
    let key = ApplicationTarget::Interrogation(Target {
        common_address: asdu.identifier.common_address,
        kind,
    });
    let Some(pending) = owners.get_mut(&key) else {
        return false;
    };
    let ApplicationPending::Interrogation(pending) = pending.as_mut() else {
        return false;
    };
    let Some(written) = pending.written else {
        return false;
    };
    if acknowledged_count < pending.ordinal {
        return false;
    }
    let Some(progress) = pending.transaction.receive(asdu.identifier, &asdu.raw) else {
        return false;
    };
    let facts = (
        u8::from(asdu.identifier.transmission),
        send.into(),
        receive.into(),
    );
    let result = match progress {
        Progress::Accepted => {
            pending.acceptance = Some(facts);
            pending.begin = Some(boundary);
            return true;
        }
        Progress::Finished(result) => result,
    };
    let completion = Completion {
        target: pending.target(),
        qualifier: pending.transaction.qualifier(),
        written,
        transmission_ordinal: pending.ordinal,
        acceptance: pending.acceptance,
        terminal: facts,
        begin: pending.begin,
        end: boundary,
        result,
    };
    if let Some(owner) = owners.remove(&key) {
        if let ApplicationPending::Interrogation(pending) = *owner {
            if pending.reply.send(completion).is_err() {
                tracing::info!(
                    ?completion,
                    "late interrogation conclusion retained on its original association"
                );
            }
        }
    }
    true
}
