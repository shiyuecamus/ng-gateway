//! Bounded read-only query ownership, including post-deadline response fences.

use super::{
    application, state::ConnectionConfig, Connection, Error, OutboundI, Priority, TransportWritten,
};
use ng_proto_iec104::{asdu::Asdu, frame::Apdu};
use ng_proto_iec104::{
    command::{Message, Request},
    frame::Sequence,
    interrogation::{Conclusion, Kind, Progress, Target, Transaction},
};
use std::{sync::Arc, time::Instant};
use tokio::sync::{oneshot, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

/// Logical query retention is independent from control and APCI in-flight budgets.
#[derive(Debug)]
pub(super) struct Budget {
    count: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
}

impl Budget {
    pub(super) fn new(config: &ConnectionConfig) -> Option<Self> {
        if config.send_queue_capacity == 0
            || config.send_queue_capacity > u32::MAX as usize
            || config.send_queue_capacity > Semaphore::MAX_PERMITS
            || config.max_pending_asdu_bytes == 0
            || config.max_pending_asdu_bytes > u32::MAX as usize
            || config.max_pending_asdu_bytes > Semaphore::MAX_PERMITS
        {
            return None;
        }
        Some(Self {
            count: Arc::new(Semaphore::new(config.send_queue_capacity)),
            bytes: Arc::new(Semaphore::new(config.max_pending_asdu_bytes)),
        })
    }

    fn reserve(&self, asdu: &Asdu) -> Result<Reservation, Error> {
        let retained = std::mem::size_of::<application::Pending>()
            + std::mem::size_of::<Asdu>()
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
}

/// The caller may leave; native matching facts and reservations remain until
/// actual termination or association teardown, preventing cross-query inheritance.
#[derive(Debug)]
pub(super) struct Pending {
    transaction: Transaction,
    written: Option<TransportWritten>,
    ordinal: u64,
    acceptance: Option<(u8, u16, u16)>,
    reply: oneshot::Sender<Completion>,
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
        cancel: CancellationToken,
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
        let cancel = cancel.child_token();
        let _caller = cancel.clone().drop_guard();
        let (reply, response) = oneshot::channel();
        let mut outbound = OutboundI::new(asdu, Priority::High)?;
        outbound.application = Some(Box::new(application::Pending::Interrogation(Pending {
            transaction,
            written: None,
            ordinal: 0,
            acceptance: None,
            reply,
            _reservation: reservation,
        })));
        self.submit_control(outbound, deadline, cancel.clone())
            .await?;
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(Error::ErrInterrogationCancelled),
            _ = tokio::time::sleep_until(deadline.into()) => Err(Error::ErrInterrogationTimeout),
            result = response => result.map_err(|_| Error::ErrUseClosedConnection),
        }
    }
}

pub(super) fn receive(
    owners: &mut application::Owners,
    asdu: &Asdu,
    send: Sequence,
    receive: Sequence,
    acknowledged_count: u64,
) -> bool {
    let kind = if asdu.identifier.type_id == ng_proto_iec104::asdu::TypeId::C_IC_NA_1 {
        Kind::General
    } else {
        Kind::Counter
    };
    let key = application::Target::Interrogation(Target {
        common_address: asdu.identifier.common_address,
        kind,
    });
    let Some(pending) = owners.get_mut(&key) else {
        return false;
    };
    let application::Pending::Interrogation(pending) = pending.as_mut() else {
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
        result,
    };
    if let Some(owner) = owners.remove(&key) {
        if let application::Pending::Interrogation(pending) = *owner {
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
