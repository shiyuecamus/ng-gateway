//! Exclusive metered serial/TCP owner; no request can interleave another read's continuations.

mod write_guard;

#[cfg(test)]
#[path = "../tests/unit/bus.rs"]
mod tests;

use crate::{error::Error, framing::Framing};
use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use ng_gateway_runtime::cancellation::Cancellation;
use ng_proto_dlt645::{
    address::Address,
    control::Version,
    di::Di,
    frame::MAX_FRAME_BYTES,
    read::{Limits, Read},
    request::Request,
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

/// Runtime bounds and native edition fixed by a supervised attempt.
pub struct Config {
    /// Native edition fixed for the complete supervised attempt.
    pub version: Version,
    /// Empty or four FE octets, guarded by the same original send authority.
    pub wakeup_preamble: Vec<u8>,
    /// Complete logical value/frame reservation, including all continuation services.
    pub response: Limits,
    /// Discarded byte budget across the complete original exchange.
    pub noise_bytes: usize,
    /// Count of active plus waiting native requests; byte admission is separately reserved.
    pub pending_requests: usize,
}
impl Config {
    /// Reject invalid resource or wakeup configuration before connecting any transport.
    pub fn validate(&self) -> Result<(), Error> {
        if self.response.frames == 0
            || self.response.frames > 256
            || self.response.bytes == 0
            || self.response.bytes > self.response.frames * 200
            || self.pending_requests == 0
            || self.pending_requests > 1024
            || self.noise_bytes == 0
            || self.noise_bytes > 65536
        {
            return Err(ng_proto_dlt645::error::Error::Field {
                field: "bus resource bounds",
                value: 0,
            }
            .into());
        }
        if !self.wakeup_preamble.is_empty() && self.wakeup_preamble != [0xfe; 4] {
            return Err(ng_proto_dlt645::error::Error::Unsupported {
                service: "wakeup preamble other than four FE octets",
            }
            .into());
        }
        Ok(())
    }
}
/// A complete logical read preserves the final original frame receive time.
pub struct Observation {
    /// Completely qualified native value bytes, with repeated DI/SEQ fields removed.
    pub data: Bytes,
    /// The final original response frame's receive time; it is never a meter source timestamp.
    pub received_at: DateTime<Utc>,
}

/// The actual transport adapter boundary shared by metered TCP and serial attempts.
#[async_trait]
pub trait Bus: Send + Sync {
    /// One original read owns its complete response and every subsequent request.
    async fn read(
        &self,
        address: Address,
        di: Di,
        deadline: Instant,
        cancel: Cancellation,
    ) -> Result<Observation, Error>;
    /// Completely prepared native control; successful send-only returns false.
    async fn control(
        &self,
        request: Request,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<bool, Error>;
    /// Cancel active owners before taking and dropping the sole native transport.
    async fn close(&self) -> Result<(), Error>;
}

/// Exactly one current stream; taking the lease makes dropped operations retire it automatically.
pub struct MeterBus<T> {
    stream: Mutex<Option<Framed<Guarded<T>, Framing>>>,
    config: Config,
    owner: CancellationToken,
    requests: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + Sync + 'static> MeterBus<T> {
    /// Accept only a connector-created metered stream and validated attempt configuration.
    pub fn with_stream(io: T, config: Config) -> Result<Self, Error> {
        config.validate()?;
        let owner = CancellationToken::new();
        let stream = Framed::new(
            Guarded::new(io, owner.clone()),
            Framing::new(config.version, config.noise_bytes),
        );
        let requests = Arc::new(Semaphore::new(config.pending_requests));
        let bytes = Arc::new(Semaphore::new(config.pending_requests * MAX_FRAME_BYTES));
        Ok(Self {
            stream: Mutex::new(Some(stream)),
            config,
            owner,
            requests,
            bytes,
        })
    }
    async fn lock(
        &self,
        deadline: Instant,
        cancel: &Cancellation,
    ) -> Result<tokio::sync::MutexGuard<'_, Option<Framed<Guarded<T>, Framing>>>, Error> {
        tokio::select! {biased;
            _=self.owner.cancelled()=>Err(Error::Cancelled),
            _=cancel.cancelled()=>Err(Error::Cancelled),
            result=tokio::time::timeout_at(deadline.into(),self.stream.lock())=>result.map_err(|_|Error::Timeout(Duration::ZERO)),
        }
    }
    async fn send(
        &self,
        stream: &mut Framed<Guarded<T>, Framing>,
        request: &Request,
    ) -> Result<(), Error> {
        if !self.config.wakeup_preamble.is_empty() {
            stream
                .get_mut()
                .write_all(&self.config.wakeup_preamble)
                .await?;
        }
        stream.get_mut().write_all(request.wire()).await?;
        stream.get_mut().flush().await?;
        Ok(())
    }
}
#[async_trait]
impl<T: AsyncRead + AsyncWrite + Unpin + Send + Sync + 'static> Bus for MeterBus<T> {
    async fn read(
        &self,
        address: Address,
        di: Di,
        deadline: Instant,
        cancel: Cancellation,
    ) -> Result<Observation, Error> {
        let _count = Arc::clone(&self.requests)
            .try_acquire_owned()
            .map_err(|_| Error::Capacity)?;
        let _bytes = Arc::clone(&self.bytes)
            .try_acquire_many_owned(17)
            .map_err(|_| Error::Capacity)?;
        // Allocation and first native request are admitted only after the exclusive lease.
        let mut lease = self.lock(deadline, &cancel).await?;
        let mut read = Read::new(
            self.config.version,
            address,
            di,
            self.config.response,
            deadline,
            Instant::now(),
        )?;
        let mut stream = lease.take().ok_or(Error::Transport("retired bus lease"))?;
        stream.get_mut().begin(deadline, cancel.clone());
        stream.codec_mut().begin();
        let result = tokio::select! {biased;
            _=self.owner.cancelled()=>Err(Error::Cancelled),
            _=cancel.cancelled()=>Err(Error::Cancelled),
            result=tokio::time::timeout_at(deadline.into(),async {
                loop {
                    self.send(&mut stream,read.request()).await?;read.sent(Instant::now())?;
                    let frame=stream.next().await.ok_or(Error::Transport("EOF during original read"))??;
                    let received_at=Utc::now();
                    if let Some(data)=read.accept(&frame,Instant::now())?{break Ok(Observation{data,received_at});}
                }
            })=>result.map_err(|_|Error::Timeout(Duration::ZERO))?,
        };
        let result = result
            .map_err(|error| error.normalize(cancel.is_cancelled() || self.owner.is_cancelled()));
        if (result.is_ok()
            || matches!(
                result,
                Err(Error::Native(
                    ng_proto_dlt645::error::Error::Exception { .. }
                ))
            ))
            && stream.read_buffer().is_empty()
        {
            stream.get_mut().clear();
            *lease = Some(stream);
        }
        result
    }
    async fn control(
        &self,
        request: Request,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<bool, Error> {
        let cancel = Cancellation::from(cancel);
        let not_sent = |error: Error| Error::NotSent(error.to_string());
        let _count = Arc::clone(&self.requests)
            .try_acquire_owned()
            .map_err(|_| not_sent(Error::Capacity))?;
        let _bytes = Arc::clone(&self.bytes)
            .try_acquire_many_owned(request.wire().len() as u32)
            .map_err(|_| not_sent(Error::Capacity))?;
        let mut lease = self.lock(deadline, &cancel).await.map_err(not_sent)?;
        let mut stream = lease
            .take()
            .ok_or_else(|| not_sent(Error::Transport("retired bus lease")))?;
        stream.get_mut().begin(deadline, cancel.clone());
        stream.codec_mut().begin();
        let result = tokio::select! {biased;
            _=self.owner.cancelled()=>Err(Error::Cancelled),
            _=cancel.cancelled()=>Err(Error::Cancelled),
            result=tokio::time::timeout_at(deadline.into(),async {
                self.send(&mut stream,&request).await?;
                if !request.expects_response(){return Ok(false);}
                let frame=stream.next().await.ok_or(Error::Transport("EOF during original control"))??;
                if Instant::now()>=deadline{return Err(Error::Timeout(Duration::ZERO));}
                request.response(&frame)?;Ok(true)
            })=>result.unwrap_or(Err(Error::Timeout(Duration::ZERO))),
        };
        let result = result
            .map_err(|error| error.normalize(cancel.is_cancelled() || self.owner.is_cancelled()));
        let result = match result {
            Err(error) if stream.get_ref().written == 0 => Err(not_sent(error)),
            other => other,
        };
        if (result.is_ok()
            || matches!(
                result,
                Err(Error::Native(
                    ng_proto_dlt645::error::Error::Exception { .. }
                ))
            ))
            && stream.read_buffer().is_empty()
        {
            stream.get_mut().clear();
            *lease = Some(stream);
        }
        result
    }
    async fn close(&self) -> Result<(), Error> {
        self.owner.cancel();
        drop(self.stream.lock().await.take());
        Ok(())
    }
}
