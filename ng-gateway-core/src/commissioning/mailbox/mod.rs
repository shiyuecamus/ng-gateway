//! Storage for commissioning command and evidence channels. Variable data has
//! its own moving lease. Either endpoint can outlive the worker that created it.
use ng_gateway_domain::error::{engineering::EngineeringError, NGResult};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::Shared,
};
use std::mem::size_of;
use tokio::sync::{
    mpsc::{self, Receiver as MpscReceiver, Sender as MpscSender},
    Semaphore,
};

/// Serialized writers hold a single task or state writer lock. Delivery
/// acknowledgements can race on independent northbound actors.
#[derive(Clone, Copy)]
pub(super) enum Writers {
    Serialized,
    Concurrent,
}

pub(super) struct Sender<T> {
    pub channel: MpscSender<T>,
    _storage: Shared<ByteLease>,
}

pub(super) struct Receiver<T> {
    pub channel: MpscReceiver<T>,
    _storage: Shared<ByteLease>,
}

impl Writers {
    // Tokio 1.53.3, sync/mpsc/{block,list,chan}. BLOCK_CAP is 32 on LP64.
    // Count active blocks, the partially consumed head, a delayed reclamation
    // interval, the three recycled blocks and a close marker. Each racing
    // producer can append one additional block even after a failed tail CAS.
    // No send awaits space: there is no heap queue of pending senders.
    fn storage<T>(self, depth: usize) -> Option<usize> {
        const SLOTS: usize = usize::BITS as usize / 2;
        const CONTROL: usize = 4096;
        let writers = match self {
            Self::Serialized => 1,
            Self::Concurrent => depth,
        };
        let blocks = depth
            .div_ceil(SLOTS)
            .checked_mul(2)?
            .checked_add(5)?
            .checked_add(writers)?;
        let bytes = SLOTS
            .checked_mul(size_of::<T>())?
            .checked_add(size_of::<[usize; 4]>())?
            .checked_add(align_of::<T>() - 1)?;
        blocks.checked_mul(bytes)?.checked_add(CONTROL)
    }

    /// Refuse before the first allocation. The shared lease is the last field
    /// on both halves so its final drop follows Tokio's destruction of the list.
    pub(super) fn open<T>(
        self,
        budget: &ByteBudget,
        depth: usize,
    ) -> NGResult<(Sender<T>, Receiver<T>)> {
        let credit = self
            .storage::<T>(depth)
            .filter(|_| (1..=Semaphore::MAX_PERMITS).contains(&depth))
            .and_then(|bytes| budget.reserve(bytes))
            .ok_or(EngineeringError::Capacity("commissioning mailbox"))?;
        let storage = Shared::try_new(budget, || credit)?;
        let (tx, rx) = mpsc::channel(depth);
        Ok((
            Sender {
                channel: tx,
                _storage: storage.clone(),
            },
            Receiver {
                channel: rx,
                _storage: storage,
            },
        ))
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/commissioning_mailbox.rs"]
mod tests;
