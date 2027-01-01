use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use futures::lock::Mutex;

use crate::{connection::Connection, error::ConsumerError, Error, Executor};

/// The established association outlives its engine and any close observer.
pub(super) struct ConsumerOwner<Exe: Executor> {
    pub(super) association: Mutex<ConsumerAssociation<Exe>>,
    pub(super) stopping: AtomicBool,
    pub(super) _data_owner: Option<bytes::Bytes>,
}

pub(super) struct ConsumerAssociation<Exe: Executor> {
    pub(super) generation: u64,
    pub(super) connection: Arc<Connection<Exe>>,
    pub(super) proof: Arc<AtomicBool>,
}

impl<Exe: Executor> ConsumerOwner<Exe> {
    pub(super) async fn close(&self, consumer_id: u64) -> Result<(), Error> {
        self.stopping.store(true, Ordering::Release);
        self.association.lock().await.retire(consumer_id).await
    }
}

impl<Exe: Executor> ConsumerAssociation<Exe> {
    pub(super) async fn retire(&self, consumer_id: u64) -> Result<(), Error> {
        if self.proof.load(Ordering::Acquire) {
            return Ok(());
        }
        let close_error = self
            .connection
            .sender()
            .close_consumer_with_proof(consumer_id, Some(Arc::clone(&self.proof)))
            .await
            .err();
        if self.proof.load(Ordering::Acquire) {
            return Ok(());
        }
        Err(ConsumerError::UnconfirmedAssociation {
            consumer_id,
            connection_id: self.connection.id(),
            close_error,
        }
        .into())
    }
}

/// A caller retains this scope before polling an exact-topic build. It can then
/// join its actual rollback work even if it canceled the build observer.
#[derive(Default)]
pub struct ExactConsumerBuild {
    retirements: Vec<BuildRetirement>,
    capacity: Option<bytes::Bytes>,
    failure: Option<Error>,
}

struct BuildRetirement {
    armed: Arc<AtomicBool>,
    result: futures::channel::oneshot::Receiver<Result<(), Error>>,
}

pub(super) struct BuildRetirementSender {
    armed: Arc<AtomicBool>,
    result: futures::channel::oneshot::Sender<Result<(), Error>>,
}

impl ExactConsumerBuild {
    pub(super) fn reserve(
        &mut self,
        count: usize,
        admission: Option<crate::executor::PayloadAdmission>,
    ) -> Result<(), Error> {
        if !self.retirements.is_empty() {
            return Err(Error::Custom(
                "Previous exact consumer build still owns retirement work".into(),
            ));
        }
        let capacity = crate::message::admit_metadata(admission.as_ref(), || {
            count.checked_mul(std::mem::size_of::<BuildRetirement>())
        })
        .map_err(crate::error::ConnectionError::from)?;
        self.retirements.try_reserve_exact(count).map_err(|_| {
            crate::error::ConnectionError::Io(std::io::ErrorKind::OutOfMemory.into())
        })?;
        if self.retirements.capacity() != count {
            self.retirements = Vec::new();
            return Err(
                crate::error::ConnectionError::Io(std::io::ErrorKind::OutOfMemory.into()).into(),
            );
        }
        self.capacity = capacity;
        Ok(())
    }

    pub(super) fn register(&mut self) -> BuildRetirementSender {
        let armed = Arc::new(AtomicBool::new(false));
        let (result, receiver) = futures::channel::oneshot::channel();
        self.retirements.push(BuildRetirement {
            armed: Arc::clone(&armed),
            result: receiver,
        });
        BuildRetirementSender { armed, result }
    }

    /// Join the handoff or rollback of every registered topic in this build.
    /// A canceled waiter leaves the remaining receipts available to the next waiter.
    pub async fn retire(&mut self) -> Result<(), Error> {
        while let Some(retirement) = self.retirements.last_mut() {
            let result = match (&mut retirement.result).await {
                Ok(result) => result,
                Err(_) if !retirement.armed.load(Ordering::Acquire) => Ok(()),
                Err(_) => Err(ConsumerError::BuildRetirementLost.into()),
            };
            self.retirements.pop();
            if let Err(error) = result {
                self.failure.get_or_insert(error);
            }
        }
        self.retirements = Vec::new();
        self.capacity = None;
        self.failure.take().map_or(Ok(()), Err)
    }
}

impl<Exe: Executor> ConsumerOwner<Exe> {
    /// Admit rollback before the first Subscribe can enter the writer queue.
    pub(super) fn protect_build(
        self: &Arc<Self>,
        executor: &Exe,
        consumer_id: u64,
        retirement: Option<BuildRetirementSender>,
    ) -> Result<futures::channel::oneshot::Sender<()>, Error> {
        let owner = Arc::clone(self);
        let (publish, published) = futures::channel::oneshot::channel();
        let armed = retirement
            .as_ref()
            .map(|receipt| Arc::clone(&receipt.armed));
        executor
            .spawn(Box::pin(async move {
                let result = if published.await.is_err() {
                    owner.close(consumer_id).await
                } else {
                    Ok(())
                };
                if let Some(retirement) = retirement {
                    let _ = retirement.result.send(result);
                } else if let Err(error) = result {
                    error!("retire unpublished consumer {}: {}", consumer_id, error);
                }
            }))
            .map_err(|_| Error::Executor)?;
        if let Some(armed) = armed {
            armed.store(true, Ordering::Release);
        }
        Ok(publish)
    }
}
