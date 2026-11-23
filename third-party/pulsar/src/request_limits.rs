//! Outstanding request admission follows the actual correlation owner, not its observer.
use crate::error::ConnectionError;
use std::{
    io,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

/// Independent request slots and per-queue control and authentication notification capacity.
#[derive(Clone, Copy, Debug)]
pub struct RequestLimits {
    pub(crate) data_requests: usize,
    pub(crate) control_requests: usize,
    pub(crate) control_messages: usize,
    pub(crate) cached_responses: usize,
}
impl RequestLimits {
    /// Supply explicit policy; control requests remain admissible when data slots are full.
    pub fn new(
        data_requests: usize,
        control_requests: usize,
        control_messages: usize,
    ) -> io::Result<Self> {
        if [data_requests, control_requests, control_messages]
            .into_iter()
            .any(|count| !(1..=u32::MAX as usize).contains(&count))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid native request limits",
            ));
        }
        let cached_responses = data_requests
            .checked_add(control_requests)
            .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(Self {
            data_requests,
            control_requests,
            control_messages,
            cached_responses,
        })
    }
}

#[derive(Clone, Copy)]
pub(crate) enum RequestClass {
    Data,
    Control,
}
struct Counters {
    data: AtomicUsize,
    control: AtomicUsize,
    limits: RequestLimits,
}
#[derive(Clone)]
pub(crate) struct RequestSlots(Arc<Counters>);
pub(crate) struct RequestPermit {
    counters: Arc<Counters>,
    kind: RequestClass,
}
impl RequestSlots {
    pub(crate) fn new(limits: RequestLimits) -> Self {
        Self(Arc::new(Counters {
            data: AtomicUsize::new(0),
            control: AtomicUsize::new(0),
            limits,
        }))
    }
    pub(crate) fn acquire(&self, kind: RequestClass) -> Result<RequestPermit, ConnectionError> {
        let (counter, limit) = match kind {
            RequestClass::Data => (&self.0.data, self.0.limits.data_requests),
            RequestClass::Control => (&self.0.control, self.0.limits.control_requests),
        };
        counter
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                if used < limit {
                    Some(used + 1)
                } else {
                    None
                }
            })
            .map_err(|_| ConnectionError::SlowDown)?;
        Ok(RequestPermit {
            counters: Arc::clone(&self.0),
            kind,
        })
    }
}
impl Drop for RequestPermit {
    fn drop(&mut self) {
        let counter = match self.kind {
            RequestClass::Data => &self.counters.data,
            RequestClass::Control => &self.counters.control,
        };
        counter.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn data_pressure_does_not_consume_control_and_real_permit_drop_recovers(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let slots = RequestSlots::new(RequestLimits::new(1, 1, 2)?);
        let data = slots.acquire(RequestClass::Data)?;
        assert!(matches!(
            slots.acquire(RequestClass::Data),
            Err(ConnectionError::SlowDown)
        ));
        let control = slots.acquire(RequestClass::Control)?;
        assert!(matches!(
            slots.acquire(RequestClass::Control),
            Err(ConnectionError::SlowDown)
        ));
        drop(data);
        drop(slots.acquire(RequestClass::Data)?);
        drop(control);
        drop(slots.acquire(RequestClass::Control)?);
        Ok(())
    }
}
