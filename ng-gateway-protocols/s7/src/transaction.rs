//! One bounded association's native request identity, deadline, send and reply facts.

use crate::{
    error::Error,
    pdu::{Kind, Pdu},
    scalar::ReturnCode,
    variable::{read_items, response},
};
use bytes::{Bytes, BytesMut};
use std::{
    collections::{BTreeSet, HashMap},
    time::Instant,
};

/// Exact read footprint extracted from the actual admitted request bytes.
#[derive(Debug, Clone, Copy)]
struct ReadFootprint {
    bytes: usize,
    bit: bool,
    indexed: bool,
}

/// Native facts of one request; gateway response channels and permits stay in the adapter.
#[derive(Debug)]
struct Request {
    function: u8,
    count: usize,
    reads: Vec<ReadFootprint>,
    deadline: Instant,
    sent: bool,
    /// An actual failed transport attempt is distinct from an unattempted job.
    send_failed: bool,
}

impl Request {
    /// Only implemented ReadVar/WriteVar jobs are admitted, not undeclared service facades.
    fn decode(raw: &[u8], deadline: Instant) -> Result<Self, Error> {
        let pdu = Pdu::try_from(raw)?;
        let parameters = pdu.parameters();
        if pdu.kind() != Kind::Job
            || pdu.redundancy() != 0
            || parameters.len() < 2
            || !matches!(parameters[0], 4 | 5)
        {
            return Err(Error::Value("request service"));
        }
        let count = usize::from(parameters[1]);
        if count == 0 || parameters.len() != 2 + count * 12 {
            return Err(Error::Value("request item layout"));
        }
        let mut reads = Vec::with_capacity(count);
        for specification in parameters[2..].as_chunks::<12>().0.iter() {
            if specification[..3] != [0x12, 10, 0x10] {
                return Err(Error::Value("S7ANY syntax"));
            }
            let count = usize::from(u16::from_be_bytes([specification[4], specification[5]]));
            if count == 0 {
                return Err(Error::Value("S7ANY count"));
            }
            let (bytes, bit, indexed) = match specification[3] {
                1 if count == 1 => (1, true, false),
                2 => (count, false, false),
                0x1c | 0x1d => (count * 2, false, true),
                _ => return Err(Error::Value("S7ANY access type")),
            };
            reads.push(ReadFootprint {
                bytes,
                bit,
                indexed,
            });
        }
        if parameters[0] == 4 && !pdu.data().is_empty() {
            return Err(Error::Value("read request data"));
        }
        Ok(Self {
            function: parameters[0],
            count,
            reads,
            deadline,
            sent: false,
            send_failed: false,
        })
    }

    /// Application acceptance cannot be inferred from a transport write completion.
    fn validate_response(&self, raw: &[u8]) -> Result<(), Error> {
        let pdu = match response(raw, self.function, self.count) {
            Err(Error::Rejected { .. }) => return Ok(()),
            other => other?,
        };
        if self.function == 5 {
            if pdu.data().len() != self.count {
                return Err(Error::Value("write response cardinality"));
            }
            return Ok(());
        }
        let items = read_items(pdu.data(), self.count)?;
        for (item, expected) in items.iter().zip(&self.reads) {
            if item.return_code != ReturnCode::Success {
                continue;
            }
            if item.data.len() != expected.bytes {
                return Err(Error::Value("read response footprint"));
            }
            let valid_transport = if expected.bit {
                item.transport_size == 3 && item.length == 1 && item.data[0] <= 1
            } else if expected.indexed {
                item.transport_size == 9
            } else {
                matches!(item.transport_size, 4 | 9)
            };
            if !valid_transport {
                return Err(Error::Value("read response transport unit"));
            }
        }
        Ok(())
    }
}

/// One association's bounded correlation owner. References are never reused on this
/// association, so even a very late or duplicated original response cannot own a new job.
/// Exhaustion requires a new association; unsent control work is never replayed.
#[derive(Debug)]
pub struct Transactions {
    maximum_inflight: usize,
    maximum_pdu: usize,
    next_reference: u32,
    pending: HashMap<u16, Request>,
    deadlines: BTreeSet<(Instant, u16)>,
}

impl Transactions {
    /// Explicit window and byte bound are fixed for this exact negotiated association.
    pub fn new(maximum_inflight: usize, maximum_pdu: usize) -> Result<Self, Error> {
        if maximum_inflight == 0
            || maximum_inflight > usize::from(u16::MAX)
            || !(240..=usize::from(u16::MAX)).contains(&maximum_pdu)
        {
            return Err(Error::Value("transaction limits"));
        }
        Ok(Self {
            maximum_inflight,
            maximum_pdu,
            next_reference: 1,
            pending: HashMap::with_capacity(maximum_inflight),
            deadlines: BTreeSet::new(),
        })
    }

    /// Admit original bytes and a nonextendible deadline, then assign this association's
    /// unique reference. All failure paths prove zero transport bytes for this job.
    pub fn prepare(
        &mut self,
        raw: Bytes,
        now: Instant,
        deadline: Instant,
    ) -> Result<(u16, Bytes), Error> {
        if now >= deadline {
            return Err(Error::Deadline {
                operation: "request admission",
            });
        }
        if raw.len() > self.maximum_pdu {
            return Err(Error::Capacity {
                resource: "request PDU",
                limit: self.maximum_pdu,
            });
        }
        if self.pending.len() >= self.maximum_inflight {
            return Err(Error::Capacity {
                resource: "request window",
                limit: self.maximum_inflight,
            });
        }
        let reference = u16::try_from(self.next_reference).map_err(|_| Error::Capacity {
            resource: "association references",
            limit: usize::from(u16::MAX),
        })?;
        let request = Request::decode(&raw, deadline)?;
        let mut bytes = raw
            .try_into_mut()
            .unwrap_or_else(|raw| BytesMut::from(raw.as_ref()));
        bytes[4..6].copy_from_slice(&reference.to_be_bytes());
        self.next_reference += 1;
        self.deadlines.insert((deadline, reference));
        self.pending.insert(reference, request);
        Ok((reference, bytes.freeze()))
    }

    /// Only a complete actual transport send records this fact.
    pub fn sent(&mut self, reference: u16) -> Result<(), Error> {
        let request = self
            .pending
            .get_mut(&reference)
            .ok_or(Error::Value("unknown send reference"))?;
        request.sent = true;
        Ok(())
    }

    /// Preserve the actual transport failure without discarding an independently
    /// received qualified application reply on the original association.
    pub fn send_failed(&mut self, reference: u16) -> Result<(), Error> {
        let request = self
            .pending
            .get_mut(&reference)
            .ok_or(Error::Value("unknown failed send reference"))?;
        request.send_failed = true;
        Ok(())
    }

    /// Qualify original application ownership even if its transport receipt is
    /// still queued. The adapter may retain at most one such reply per window slot.
    pub fn qualify(&self, raw: &[u8], received_at: Instant) -> Result<Option<u16>, Error> {
        let reference = Pdu::try_from(raw)?.reference();
        let Some(request) = self.pending.get(&reference) else {
            return Ok(None);
        };
        if received_at >= request.deadline {
            return Ok(None);
        }
        request.validate_response(raw)?;
        Ok(Some(reference))
    }

    /// Qualify this response's service, native layout and original ownership before
    /// releasing its identity. Unknown/expired identities cannot complete another job.
    pub fn receive(&mut self, raw: &[u8], now: Instant) -> Result<Option<u16>, Error> {
        let Some(reference) = self.qualify(raw, now)? else {
            return Ok(None);
        };
        let request = self
            .pending
            .get(&reference)
            .ok_or(Error::Value("qualified request disappeared"))?;
        if !request.sent && !request.send_failed {
            return Err(Error::Value("reply before complete transport send"));
        }
        self.remove(reference);
        Ok(Some(reference))
    }

    /// Exact earliest deadline; completed jobs remove their timer metadata immediately.
    pub fn deadline(&self) -> Option<Instant> {
        self.deadlines.first().map(|(deadline, _)| *deadline)
    }

    /// A drained exhausted association must roll over before admitting another job.
    pub fn exhausted(&self) -> bool {
        self.next_reference > u32::from(u16::MAX) && self.pending.is_empty()
    }

    /// Expire only original deadlines; output size is bounded by the association window.
    pub fn expire(&mut self, now: Instant) -> Vec<u16> {
        let mut expired = Vec::new();
        while let Some((deadline, reference)) = self.deadlines.first().copied() {
            if deadline > now {
                break;
            }
            self.remove(reference);
            expired.push(reference);
        }
        expired
    }

    /// Remove native facts when the exact association or its writer is discarded.
    pub fn remove(&mut self, reference: u16) {
        if let Some(request) = self.pending.remove(&reference) {
            self.deadlines.remove(&(request.deadline, reference));
        }
    }
}
