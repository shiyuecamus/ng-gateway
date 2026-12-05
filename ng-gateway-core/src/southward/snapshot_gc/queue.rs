//! One original-domain FIFO between the snapshot scheduler and a single worker.

use ng_gateway_runtime::{admission::ByteBudget, allocation::Shared};
use parking_lot::Mutex;
use std::io::{ErrorKind as StdErrorKind, Result as StdResult};
use tokio::sync::Notify;

const CAPACITY: usize = 1024;

pub(super) struct Mailbox {
    state: Mutex<Slots>,
    ready: Notify,
}

struct Slots {
    ids: [i32; CAPACITY],
    head: usize,
    len: usize,
    sender_open: bool,
    receiver_open: bool,
}

pub(super) struct Sender(Shared<Mailbox>);
pub(super) struct Receiver(Shared<Mailbox>);

impl Mailbox {
    /// Admit the fixed array and actual shared control before constructing either endpoint.
    pub(super) fn open(original: &ByteBudget) -> StdResult<(Sender, Receiver)> {
        let mailbox = Shared::try_new(original, || Self {
            state: Mutex::new(Slots {
                ids: [0; CAPACITY],
                head: 0,
                len: 0,
                sender_open: true,
                receiver_open: true,
            }),
            ready: Notify::new(),
        })?;
        Ok((Sender(mailbox.clone()), Receiver(mailbox)))
    }
}

impl Sender {
    /// Refuse a full or retired worker without evicting any previously accepted device.
    pub(super) fn try_send(&mut self, device_id: i32) -> StdResult<()> {
        {
            let mut slots = self.0.state.lock();
            if !slots.receiver_open {
                return Err(StdErrorKind::BrokenPipe.into());
            }
            if slots.len == CAPACITY {
                return Err(StdErrorKind::WouldBlock.into());
            }
            let tail = (slots.head + slots.len) % CAPACITY;
            slots.ids[tail] = device_id;
            slots.len += 1;
        }
        self.0.ready.notify_one();
        Ok(())
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.0.state.lock().sender_open = false;
        self.0.ready.notify_one();
    }
}

impl Receiver {
    /// Remove one device without holding the queue lock during its synchronous prune.
    pub(super) async fn recv(&mut self) -> Option<i32> {
        loop {
            {
                let mut slots = self.0.state.lock();
                if slots.len != 0 {
                    let id = slots.ids[slots.head];
                    slots.head = (slots.head + 1) % CAPACITY;
                    slots.len -= 1;
                    return Some(id);
                }
                if !slots.sender_open {
                    return None;
                }
            }
            // There is exactly one receiver. A send or close racing with this
            // transition leaves a Notify permit until that receiver observes it.
            self.0.ready.notified().await;
        }
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        let mut slots = self.0.state.lock();
        slots.receiver_open = false;
        slots.len = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::{Mailbox, CAPACITY};
    use ng_gateway_runtime::admission::ByteBudget;
    use std::{
        future::{poll_fn, Future},
        io::{Error, ErrorKind as StdErrorKind, Result as StdResult},
        mem::size_of,
        pin::pin,
        task::Poll,
        time::Duration,
    };
    use tokio::time;

    #[tokio::test]
    async fn full_fifo_reuses_backing() -> StdResult<()> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let baseline = original.used_bytes();
        let (mut sender, mut receiver) = Mailbox::open(&original)?;
        let receipt = sender.0.retained_bytes();
        assert!(receipt >= CAPACITY * size_of::<i32>());
        assert_eq!(receiver.0.retained_bytes(), receipt);
        assert!(sender.0.is_admitted_by(&original));
        let retained = baseline + receipt;
        assert_eq!(original.used_bytes(), retained);
        for id in 0..CAPACITY as i32 {
            sender.try_send(id)?;
        }
        assert_eq!(
            sender.try_send(CAPACITY as i32).unwrap_err().kind(),
            StdErrorKind::WouldBlock
        );
        assert_eq!(original.used_bytes(), retained);
        for id in 0..16 {
            assert_eq!(receiver.recv().await, Some(id));
            sender.try_send(CAPACITY as i32 + id)?;
        }
        drop(sender);
        assert_eq!(original.used_bytes(), retained);
        for id in 16..CAPACITY as i32 + 16 {
            assert_eq!(receiver.recv().await, Some(id));
        }
        assert_eq!(receiver.recv().await, None);
        assert_eq!(original.used_bytes(), retained);
        drop(receiver);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn fifo_refuses_before_allocation() -> StdResult<()> {
        let sizing = ByteBudget::try_new(64 * 1024)?;
        let (sized, sized_rx) = Mailbox::open(&sizing)?;
        let capacity = sizing.used_bytes();
        drop((sized, sized_rx));

        let original = ByteBudget::try_new(capacity)?;
        let baseline = original.used_bytes();
        let remaining = original.reserve(1).ok_or(StdErrorKind::OutOfMemory)?;
        assert!(matches!(
            Mailbox::open(&original),
            Err(error) if error.kind() == StdErrorKind::OutOfMemory
        ));
        assert_eq!(original.used_bytes(), baseline + 1);
        drop(remaining);
        let (mut sender, receiver) = Mailbox::open(&original)?;
        assert_eq!(original.used_bytes(), capacity);
        drop(receiver);
        assert_eq!(original.used_bytes(), capacity);
        assert_eq!(
            sender.try_send(7).unwrap_err().kind(),
            StdErrorKind::BrokenPipe
        );
        drop(sender);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[tokio::test]
    async fn dropped_wait_preserves_wake() -> StdResult<()> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let (mut sender, mut receiver) = Mailbox::open(&original)?;
        {
            let mut waiting = pin!(receiver.recv());
            poll_fn(|cx| {
                assert!(waiting.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
        }
        sender.try_send(11)?;
        assert_eq!(
            time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .map_err(Error::other)?,
            Some(11)
        );
        let mut waiting = pin!(receiver.recv());
        poll_fn(|cx| {
            // A permit left by a drained item must not pretend another item exists.
            assert!(waiting.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        drop(sender);
        assert_eq!(
            time::timeout(Duration::from_secs(1), waiting)
                .await
                .map_err(Error::other)?,
            None
        );
        Ok(())
    }
}
