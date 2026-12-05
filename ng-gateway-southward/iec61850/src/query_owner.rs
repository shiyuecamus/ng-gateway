//! Observation work belongs to the sole MMS owner, including retired native requests.

use crate::{
    association::{error, Link, PendingWrite, RequestDeadlines},
    query::Query,
};
use mms::Pdu;
use mpsc::Receiver;
use ng_gateway_sdk::{
    cancellation::Cancellation,
    capability::{Context, Reply},
    error::{DriverError, DriverResult},
    ingress::IngressGeneration,
};
use oneshot::Sender;

use ng_proto_iec61850::mms::{
    codec as mms,
    owner::{Retirement, Ticket},
};
use std::{
    mem,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit};
use tokio_util::sync::CancellationToken;

pub(crate) struct Job {
    pub query: Query,
    pub context: Context,
    pub generation: IngressGeneration,
    pub reply: Option<Sender<DriverResult<Reply>>>,
    pub count: OwnedSemaphorePermit,
    pub bytes: OwnedSemaphorePermit,
}
impl Job {
    fn respond(&mut self, result: DriverResult<Reply>) {
        if let Some(sender) = self.reply.take() {
            if sender.send(result).is_err() {
                tracing::debug!("MMS observation completed after caller departure");
            }
        }
    }
    fn abandoned(&self) -> bool {
        self.context.check().is_err() || self.reply.as_ref().is_none_or(Sender::is_closed)
    }
}
impl Drop for Job {
    fn drop(&mut self) {
        debug_assert_eq!(self.count.num_permits(), 1);
        debug_assert!(self.bytes.num_permits() >= mem::size_of::<Self>());
        self.respond(Err(DriverError::ServiceUnavailable));
    }
}
struct Work {
    job: Job,
    ticket: Option<Ticket>,
    retired: bool,
    done: CancellationToken,
}
impl Drop for Work {
    fn drop(&mut self) {
        self.done.cancel();
    }
}
pub(crate) struct Owner {
    works: Vec<Work>,
}
impl Owner {
    pub(crate) fn new() -> Self {
        Self { works: Vec::new() }
    }
    pub(crate) fn len(&self) -> usize {
        self.works.len()
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.works.is_empty()
    }
    pub(crate) fn in_flight(&self) -> bool {
        self.works.iter().any(|work| work.ticket.is_some())
    }
    pub(crate) fn owns(&self, ticket: Ticket) -> bool {
        self.works.iter().any(|work| work.ticket == Some(ticket))
    }
    pub(crate) fn retired(&self, ticket: Ticket) -> bool {
        self.works
            .iter()
            .any(|work| work.ticket == Some(ticket) && work.retired)
    }
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.works
            .iter()
            .filter(|work| !work.retired)
            .map(|work| work.job.context.deadline())
            .min()
    }
    pub(crate) fn admit(
        &mut self,
        mut job: Job,
        generation: IngressGeneration,
    ) -> Option<(Cancellation, CancellationToken)> {
        if job.generation != generation || job.abandoned() {
            job.respond(Err(DriverError::ServiceUnavailable));
            return None;
        }
        let done = CancellationToken::new();
        let signals = (job.context.cancellation().clone(), done.clone());
        self.works.push(Work {
            job,
            ticket: None,
            retired: false,
            done,
        });
        Some(signals)
    }
    /// Retained work is released only when native retirement has actually settled.
    pub(crate) fn retirement(&mut self, retirement: Retirement) -> bool {
        let ticket = match retirement {
            Retirement::NotSent { ticket, .. } | Retirement::Unconfirmed { ticket, .. } => ticket,
        };
        let Some(index) = self
            .works
            .iter()
            .position(|work| work.ticket == Some(ticket))
        else {
            return false;
        };
        self.works[index]
            .job
            .respond(Err(DriverError::Timeout(Duration::ZERO)));
        self.works[index].done.cancel();
        match retirement {
            Retirement::NotSent { .. } => {
                self.works.swap_remove(index);
            }
            Retirement::Unconfirmed { .. } => self.works[index].retired = true,
        }
        true
    }
    pub(crate) fn tick(&mut self, link: &mut Link) -> DriverResult<()> {
        let mut index = 0;
        while index < self.works.len() {
            if self.works[index].retired || !self.works[index].job.abandoned() {
                index += 1;
                continue;
            }
            let cause = self.works[index]
                .job
                .context
                .check()
                .err()
                .map(DriverError::from)
                .unwrap_or(DriverError::ServiceUnavailable);
            self.works[index].job.respond(Err(cause));
            self.works[index].done.cancel();
            if let Some(ticket) = self.works[index].ticket {
                let sweep = link.cancel(ticket)?;
                for retirement in sweep.retired {
                    self.retirement(retirement);
                }
                if sweep.close_required {
                    return Err(error(
                        "cancelled observation requires native association closure",
                    ));
                }
                if index < self.works.len() && self.works[index].ticket == Some(ticket) {
                    index += 1;
                }
            } else {
                self.works.swap_remove(index);
            }
        }
        Ok(())
    }
    pub(crate) fn prepare(
        &mut self,
        link: &mut Link,
        read_timeout: Duration,
    ) -> DriverResult<Option<PendingWrite>> {
        while let Some(index) = self.works.iter().position(|work| work.ticket.is_none()) {
            if let Err(cause) = self.works[index].job.context.check() {
                self.works.swap_remove(index).job.respond(Err(cause.into()));
                continue;
            }
            let request = self.works[index].job.query.request();
            if !link.supports_service(request.service())? {
                self.works
                    .swap_remove(index)
                    .job
                    .respond(Err(DriverError::ValidationError(
                        "IED did not advertise this MMS observation service".into(),
                    )));
                continue;
            }
            let deadline = self.works[index].job.context.deadline();
            let wire_deadline = Instant::now()
                .checked_add(read_timeout)
                .ok_or_else(|| error("MMS observation wire deadline overflow"))?
                .min(deadline);
            let pending = link.prepare_request(
                &request,
                RequestDeadlines {
                    send: wire_deadline,
                    response: wire_deadline,
                },
            )?;
            self.works[index].ticket = Some(pending.ticket);
            return Ok(Some(pending));
        }
        Ok(None)
    }
    pub(crate) fn response(&mut self, ticket: Ticket, pdu: &Pdu<'_>) -> DriverResult<bool> {
        let Some(index) = self
            .works
            .iter()
            .position(|work| work.ticket == Some(ticket))
        else {
            return Ok(false);
        };
        let mut work = self.works.swap_remove(index);
        let result = work
            .job
            .query
            .respond(&work.job.context, work.job.generation, pdu);
        let invalid = matches!(
            &result,
            Err(DriverError::ExecutionError(_)
                | DriverError::ReceivedExecutionError(_)
                | DriverError::SessionError(_))
        );
        work.job.respond(result);
        if invalid {
            return Err(error("MMS observation response invalidated association"));
        }
        Ok(true)
    }
    pub(crate) fn late(&mut self, invoke_id: u32) {
        if let Some(index) = self.works.iter().position(|work| {
            work.ticket
                .is_some_and(|ticket| ticket.invoke_id == invoke_id)
        }) {
            let mut work = self.works.swap_remove(index);
            work.job.respond(Err(DriverError::Timeout(Duration::ZERO)));
        }
    }
}
pub(crate) fn close(receiver: &mut Receiver<Job>) {
    receiver.close();
    while let Ok(mut job) = receiver.try_recv() {
        job.respond(Err(DriverError::ServiceUnavailable));
    }
}
