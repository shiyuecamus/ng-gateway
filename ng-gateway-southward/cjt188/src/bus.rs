//! Exclusive metered transport owner with original queue/quiet/send/receive cancellation budgets.

#[cfg(test)]
#[path = "../tests/unit/bus.rs"]
mod tests;
mod write_guard;

use crate::{error::Error, framing::Framing};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use ng_gateway_runtime::cancellation::Cancellation;
use ng_proto_cjt188::{
    error::Error as NativeError,
    frame::MAX_FRAME_BYTES,
    record::Record,
    request::{Bus as NativeBus, Read},
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    sync::{Mutex, Semaphore},
};
use tokio_util::{codec::Framed, sync::CancellationToken};
use write_guard::Guarded;

/// Attempt-scoped bounded transport configuration, independent of SDK values.
pub struct Config {
    /// Native wakeup octets, empty or two to four FEH.
    pub wakeup_preamble: Vec<u8>,
    /// Original line-idle duration, at least thirty milliseconds.
    pub idle: Duration,
    /// Cumulative discarded original noise octets per exchange.
    pub noise_bytes: usize,
    /// Count bound for active plus waiting original communications.
    pub pending_requests: usize,
}
impl Config {
    /// Validate complete attempt budgets before any real metered transport is created.
    pub fn validate(&self) -> Result<(), Error> {
        if !self.wakeup_preamble.is_empty()
            && (!(2..=4).contains(&self.wakeup_preamble.len())
                || self.wakeup_preamble.iter().any(|byte| *byte != 0xfe))
        {
            return Err(NativeError::Unsupported {
                feature: "wakeup other than two to four FEH",
            }
            .into());
        }
        if !(1..=1024).contains(&self.pending_requests) || !(1..=65536).contains(&self.noise_bytes)
        {
            return Err(Error::Capacity);
        }
        NativeBus::new(Instant::now(), self.idle)?;
        Ok(())
    }
}
/// Completely qualified original record and its actual final frame reception time.
pub struct Observation {
    /// Complete native record; no partially projected record bypasses admission.
    pub record: Record,
    /// Reception time never substitutes for the meter's source calendar.
    pub received_at: DateTime<Utc>,
}
/// Actual serial/TCP adapter boundary, owned by exactly one supervised attempt.
#[async_trait]
pub trait Bus: Send + Sync {
    /// One prepared original native read retains its queue/quiet/send/read deadline and cancellation.
    async fn read(
        &self,
        read: Read,
        deadline: Instant,
        cancel: Cancellation,
    ) -> Result<Observation, Error>;
    /// Cancel owners before withdrawing and closing the only native transport.
    async fn close(&self) -> Result<(), Error>;
}
struct Lease<T> {
    stream: Framed<Guarded<T>, Framing>,
    native: NativeBus,
}
/// Exclusive native request owner; taking its transport retires dropped or timed-out work.
pub struct MeterBus<T> {
    lease: Mutex<Option<Lease<T>>>,
    config: Config,
    owner: CancellationToken,
    requests: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + Sync + 'static> MeterBus<T> {
    /// Accept one connector-created metered transport with complete bounded configuration.
    pub fn with_stream(io: T, config: Config, owner: CancellationToken) -> Result<Self, Error> {
        config.validate()?;
        let requests = Arc::new(Semaphore::new(config.pending_requests));
        let bytes = Arc::new(Semaphore::new(config.pending_requests * MAX_FRAME_BYTES));
        let lease = Lease {
            stream: Framed::new(
                Guarded::new(io, owner.clone()),
                Framing::new(config.noise_bytes),
            ),
            native: NativeBus::new(Instant::now(), config.idle)?,
        };
        Ok(Self {
            lease: Mutex::new(Some(lease)),
            config,
            owner,
            requests,
            bytes,
        })
    }
}
#[async_trait]
impl<T: AsyncRead + AsyncWrite + Unpin + Send + Sync + 'static> Bus for MeterBus<T> {
    async fn read(
        &self,
        read: Read,
        deadline: Instant,
        cancel: Cancellation,
    ) -> Result<Observation, Error> {
        let _count = Arc::clone(&self.requests)
            .try_acquire_owned()
            .map_err(|_| Error::Capacity)?;
        let _bytes = Arc::clone(&self.bytes)
            .try_acquire_many_owned(16)
            .map_err(|_| Error::Capacity)?;
        let mut holder = tokio::select! {biased;
            _=self.owner.cancelled()=>return Err(Error::Cancelled),
            _=cancel.cancelled()=>return Err(Error::AdmissionCancelled),
            result=tokio::time::timeout_at(deadline.into(),self.lease.lock())=>result.map_err(|_|Error::AdmissionExpired)?,
        };
        // Await the quiet window while leaving the idle stream in its holder. A queued or
        // quiet-window cancellation transfers no bytes and does not poison an untouched stream.
        let ready = holder.as_ref().ok_or(Error::Retired)?.native.ready_at();
        tokio::select! {biased;
            _=self.owner.cancelled()=>return Err(Error::Cancelled),
            _=cancel.cancelled()=>return Err(Error::AdmissionCancelled),
            result=tokio::time::timeout_at(deadline.into(),tokio::time::sleep_until(ready.into()))=>result.map_err(|_|Error::AdmissionExpired)?,
        };
        if cancel.is_cancelled() {
            return Err(Error::AdmissionCancelled);
        }
        if Instant::now() >= deadline {
            return Err(Error::AdmissionExpired);
        }
        let mut lease = holder.take().ok_or(Error::Retired)?;
        let wire = lease.native.begin(read, deadline, Instant::now())?;
        lease.stream.codec_mut().begin();
        lease.stream.get_mut().begin(deadline, cancel.clone());
        let result = tokio::select! {biased;
            _=self.owner.cancelled()=>Err(Error::Cancelled),
            _=cancel.cancelled()=>Err(Error::Cancelled),
            result=tokio::time::timeout_at(deadline.into(),async {
                if !self.config.wakeup_preamble.is_empty(){lease.stream.get_mut().write_all(&self.config.wakeup_preamble).await?;}
                lease.stream.get_mut().write_all(&wire).await?;lease.stream.get_mut().flush().await?;lease.native.sent(Instant::now())?;
                let frame=lease.stream.next().await.ok_or(Error::Retired)??;let received_at=Utc::now();
                if !lease.stream.read_buffer().is_empty() {
                    return Err(NativeError::Unsupported { feature: "unsolicited trailing original response bytes" }.into());
                }
                let record=lease.native.complete(&frame,Instant::now())?;Ok::<_,Error>(Observation{record,received_at})
            })=>result.unwrap_or(Err(Error::Deadline)),
        };
        if (result.is_ok() || matches!(result, Err(Error::Native(NativeError::Rejected { .. }))))
            && lease.stream.read_buffer().is_empty()
        {
            lease.stream.get_mut().clear();
            *holder = Some(lease);
        }
        result
    }
    async fn close(&self) -> Result<(), Error> {
        self.owner.cancel();
        drop(self.lease.lock().await.take());
        Ok(())
    }
}
