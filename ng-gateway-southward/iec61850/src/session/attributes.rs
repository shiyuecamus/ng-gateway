//! Only independent GetVariableAccessAttributes requests can share a window.
//! Drain every ticket before following a named type, verifying a control, or
//! inspecting an RCB. The session owner remains the only reader and writer.
use super::{
    error, object, receive_verified, report_object, verify_exchange, Bytes, CancellationToken,
    DriverError, DriverResult, Instant, Limits, Link, MmsReference, ObjectName, ReportMember,
    Request, RootReference, Shape, Ticket,
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    allocation::{mutable::Mutable, Buffer},
};
use std::{collections::HashMap, ops::Range, sync::Arc};

/// A known report base can serve multiple selections. Distinguish those
/// semantic paths without reissuing an identical lookup within this attempt.
pub(super) enum Names<'a> {
    Roots(&'a [RootReference]),
    Members {
        group: &'a [ReportMember],
        known: &'a HashMap<MmsReference, Arc<Shape>>,
    },
}

impl Names<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Roots(items) => items.len(),
            Self::Members { group, .. } => group.len(),
        }
    }

    fn request(&self, index: usize) -> Option<ObjectName<'_>> {
        match self {
            Self::Roots(items) => Some(object(&items[index])),
            Self::Members { group, known } => {
                let reference = &group[index].variable;
                if known.contains_key(reference)
                    || group[..index]
                        .iter()
                        .any(|prior| &prior.variable == reference)
                {
                    return None;
                }
                Some(report_object(reference))
            }
        }
    }
}

enum Slot {
    Vacant,
    Waiting(Ticket),
    Received(Range<usize>),
}

pub(super) struct TypeWindow {
    slots: Buffer<Slot>,
    payload: Mutable,
    pdu: usize,
    single: Option<Bytes>,
    requested: usize,
}

impl TypeWindow {
    /// Bound simultaneous response storage before transmitting any request.
    /// A single response can retain the original transport slice directly.
    pub fn new(budget: &ByteBudget, width: usize, pdu: usize) -> DriverResult<Self> {
        if width == 0 || pdu == 0 {
            return Err(error("invalid MMS verification window"));
        }
        let bytes = if width == 1 {
            0
        } else {
            width.checked_mul(pdu).ok_or(DriverError::DataAdmission)?
        };
        Ok(Self {
            slots: Buffer::try_new(budget, width, |_| Slot::Vacant)
                .map_err(|_| DriverError::DataAdmission)?,
            payload: Mutable::with_capacity(budget, bytes)
                .map_err(|_| DriverError::DataAdmission)?,
            pdu,
            single: None,
            requested: 0,
        })
    }

    pub fn width(&self) -> usize {
        self.slots.len()
    }

    /// Each reply occupies its issued ordinal, including reordered server replies.
    fn record(&mut self, ticket: Ticket, raw: Bytes) -> DriverResult<Option<()>> {
        if raw.is_empty() || raw.len() > self.pdu {
            return Err(error("invalid MMS attribute response length"));
        }
        let entries = &mut self.slots[..self.requested];
        let slot = entries
            .iter_mut()
            .find(|entry| matches!(entry, Slot::Waiting(key) if *key == ticket))
            .ok_or_else(|| error("foreign or repeated MMS attribute response"))?;
        let begin = self.payload.len();
        self.payload
            .extend(&raw)
            .map_err(|_| DriverError::DataAdmission)?;
        *slot = Slot::Received(begin..self.payload.len());
        Ok(entries
            .iter()
            .all(|row| matches!(row, Slot::Received(_)))
            .then_some(()))
    }

    pub fn response(&self, index: usize) -> DriverResult<&[u8]> {
        if index == 0 {
            if let Some(frame) = &self.single {
                return Ok(frame);
            }
        }
        if let Some(Slot::Received(range)) = self.slots[..self.requested].get(index) {
            return Ok(&self.payload[range.clone()]);
        }
        Err(error("missing verified MMS attribute reply"))
    }

    pub async fn fetch(
        &mut self,
        link: &mut Link,
        names: Names<'_>,
        deadline: Instant,
        cancel: &CancellationToken,
        limits: &Limits,
    ) -> DriverResult<()> {
        if link.outstanding_count()? != 0 {
            return Err(error("another request is active during MMS verification"));
        }
        self.payload.clear();
        self.single = None;
        self.requested = 0;
        if names.len() > self.width() {
            return Err(error("MMS attribute window exhausted"));
        }
        for index in 0..names.len() {
            let Some(name) = names.request(index) else {
                continue;
            };
            let request = Request::GetVariableAccessAttributes(name);
            if names.len() == 1 {
                self.single =
                    Some(verify_exchange(link, &request, deadline, cancel, limits).await?);
                return Ok(());
            }
            let ticket = link.submit(&request, deadline, cancel).await?;
            self.slots[self.requested] = Slot::Waiting(ticket);
            self.requested += 1;
        }
        if self.requested == 0 {
            return Ok(());
        }
        receive_verified(link, deadline, cancel, limits, |ticket, bytes| {
            self.record(ticket, bytes)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;

    #[test]
    fn attribute_window_keeps_identity_across_reordering_and_retires_under_pressure(
    ) -> Result<(), Box<dyn Error>> {
        let budget = ByteBudget::try_new(4096)?;
        let before = budget.used_bytes();
        let first = Ticket {
            association: 4,
            invoke_id: 9,
        };
        let second = Ticket {
            association: 4,
            invoke_id: 10,
        };
        let mut window = TypeWindow::new(&budget, 2, 8)?;
        window.slots[0] = Slot::Waiting(first);
        window.slots[1] = Slot::Waiting(second);
        window.requested = 2;
        let reserved = budget.used_bytes();
        assert!(reserved >= before + 16);
        let bytes = Bytes::from_static(b"ordered");
        assert!(window
            .record(
                Ticket {
                    association: 5,
                    ..first
                },
                bytes.clone()
            )
            .is_err());
        assert!(window
            .record(first, Bytes::from_static(b"123456789"))
            .is_err());
        assert_eq!(window.record(second, bytes.clone())?, None);
        assert!(window.response(0).is_err());
        assert!(window.record(second, bytes).is_err());
        assert_eq!(window.record(first, Bytes::from_static(b"1"))?, Some(()));
        assert_eq!(window.response(0)?, b"1");
        assert_eq!(window.response(1)?, b"ordered");
        assert_eq!(budget.used_bytes(), reserved);
        drop(window);
        assert_eq!(budget.used_bytes(), before);
        assert!(matches!(
            TypeWindow::new(&budget, 4, 1024),
            Err(DriverError::DataAdmission)
        ));
        assert_eq!(budget.used_bytes(), before);
        Ok(())
    }
}
