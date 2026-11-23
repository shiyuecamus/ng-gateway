use super::slots::SlabStorage;
use ng_gateway_runtime::admission::ByteBudget;
use std::io;

/// Buffers frames for multiple streams.
#[derive(Debug)]
pub struct Buffer<T> {
    slab: SlabStorage<Slot<T>>,
}

/// A sequence of frames in a `Buffer`
#[derive(Debug)]
pub struct Deque {
    indices: Option<Indices>,
}

/// Tracks the head & tail for a sequence of frames in a `Buffer`.
#[derive(Debug, Default, Copy, Clone)]
struct Indices {
    head: usize,
    tail: usize,
}

#[derive(Debug)]
struct Slot<T> {
    value: T,
    next: Option<usize>,
}

impl<T> Buffer<T> {
    /// Capture the original connection domain before creating native queue slots.
    pub fn new(original: Option<&ByteBudget>) -> Self {
        Buffer {
            slab: SlabStorage::new(original),
        }
    }

    /// Admit native backing before changing protocol state or transferring owners.
    pub fn prepare_insert(&mut self) -> io::Result<()> {
        self.slab.prepare_insert()
    }
}

impl Deque {
    pub fn new() -> Self {
        Deque { indices: None }
    }

    pub fn is_empty(&self) -> bool {
        self.indices.is_none()
    }

    pub fn push_back<T>(&mut self, buf: &mut Buffer<T>, value: T) -> io::Result<()> {
        let key = buf.slab.insert(Slot { value, next: None })?;

        match self.indices {
            Some(ref mut idxs) => {
                buf.slab[idxs.tail].next = Some(key);
                idxs.tail = key;
            }
            None => {
                self.indices = Some(Indices {
                    head: key,
                    tail: key,
                });
            }
        }
        Ok(())
    }

    pub fn push_front<T>(&mut self, buf: &mut Buffer<T>, value: T) -> io::Result<()> {
        let key = buf.slab.insert(Slot { value, next: None })?;

        match self.indices {
            Some(ref mut idxs) => {
                buf.slab[key].next = Some(idxs.head);
                idxs.head = key;
            }
            None => {
                self.indices = Some(Indices {
                    head: key,
                    tail: key,
                });
            }
        }
        Ok(())
    }

    pub fn pop_front<T>(&mut self, buf: &mut Buffer<T>) -> Option<T> {
        match self.indices {
            Some(mut idxs) => {
                let mut slot = buf.slab.remove(idxs.head);

                if idxs.head == idxs.tail {
                    assert!(slot.next.is_none());
                    self.indices = None;
                } else {
                    idxs.head = match slot.next.take() {
                        Some(next) => next,
                        None => unreachable!("a linked non-tail queue node has a successor"),
                    };
                    self.indices = Some(idxs);
                }

                Some(slot.value)
            }
            None => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Buffer, Deque};
    use ng_gateway_runtime::{admission::ByteBudget, allocation::mutable::Mutable};
    use std::{io, thread};

    #[test]
    fn shared_queues_refuse_atomically_and_preserve_both_fifo_orders() -> io::Result<()> {
        let original = ByteBudget::try_new(65536)?;
        let baseline = original.used_bytes();
        let mut buffer = Buffer::new(Some(&original));
        let mut first = Deque::new();
        let mut second = Deque::new();
        first.push_back(&mut buffer, 1usize)?;
        second.push_back(&mut buffer, 2)?;
        first.push_back(&mut buffer, 3)?;
        let held = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or(io::ErrorKind::OutOfMemory)?;
        // Already admitted capacity remains usable under a full source.
        second.push_back(&mut buffer, 4)?;
        let error = first
            .push_back(&mut buffer, 5)
            .expect_err("full replacement must be refused");
        assert_eq!(error.kind(), io::ErrorKind::OutOfMemory);
        assert_eq!(original.used_bytes(), original.limit());
        assert_eq!(first.pop_front(&mut buffer), Some(1));
        assert_eq!(first.pop_front(&mut buffer), Some(3));
        assert_eq!(first.pop_front(&mut buffer), None);
        assert_eq!(second.pop_front(&mut buffer), Some(2));
        assert_eq!(second.pop_front(&mut buffer), Some(4));
        assert_eq!(second.pop_front(&mut buffer), None);
        assert_eq!(original.used_bytes(), original.limit());
        drop(held);
        drop(buffer);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn front_requeue_reuses_the_removed_slot_under_full_source() -> io::Result<()> {
        let original = ByteBudget::try_new(65536)?;
        let baseline = original.used_bytes();
        let mut buffer = Buffer::new(Some(&original));
        let mut queue = Deque::new();
        queue.push_back(&mut buffer, 10usize)?;
        queue.push_back(&mut buffer, 20)?;
        let held = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or(io::ErrorKind::OutOfMemory)?;
        let value = queue
            .pop_front(&mut buffer)
            .ok_or(io::ErrorKind::InvalidData)?;
        queue.push_front(&mut buffer, value)?;
        assert_eq!(queue.pop_front(&mut buffer), Some(10));
        assert_eq!(queue.pop_front(&mut buffer), Some(20));
        assert!(queue.is_empty());
        assert_eq!(original.used_bytes(), original.limit());
        drop(held);
        drop(buffer);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn payload_alias_and_queue_backing_have_distinct_final_owners() -> io::Result<()> {
        let original = ByteBudget::try_new(65536)?;
        let baseline = original.used_bytes();
        let mut payload = Mutable::with_capacity(&original, 32)?;
        payload.extend(&[37; 32])?;
        let payload = payload.freeze();
        let retained_payload_bytes = original.used_bytes() - baseline;
        let alias = payload.clone();
        let mut buffer = Buffer::new(Some(&original));
        let mut queue = Deque::new();
        queue.push_back(&mut buffer, payload)?;
        let queued_bytes = original.used_bytes();
        drop(
            queue
                .pop_front(&mut buffer)
                .ok_or(io::ErrorKind::InvalidData)?,
        );
        assert_eq!(original.used_bytes(), queued_bytes);
        drop(buffer);
        assert_eq!(original.used_bytes() - baseline, retained_payload_bytes);
        drop(alias);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn captured_queue_source_retires_on_an_actual_other_thread() -> io::Result<()> {
        let original = ByteBudget::try_new(65536)?;
        let baseline = original.used_bytes();
        let mut buffer = Buffer::new(Some(&original));
        let mut queue = Deque::new();
        queue.push_back(&mut buffer, 17usize)?;
        thread::spawn(move || {
            assert_eq!(queue.pop_front(&mut buffer), Some(17));
            drop(buffer);
        })
        .join()
        .map_err(|_| io::Error::other("queue retirement thread failed"))?;
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }
}
