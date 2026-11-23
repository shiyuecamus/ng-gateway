//! Original single-request ownership, caller time and exact response correlation.

use crate::{
    error::Error,
    frame::{Control, Frame},
    identity::{Address, Di, MeterType, Profile},
    record::{Record, Schema},
};
use bytes::Bytes;
use std::time::{Duration, Instant};

/// Completely validated native observation before transport creation or authority.
#[derive(Debug, Clone, Copy)]
pub struct Read {
    schema: Schema,
    address: Address,
}
impl Read {
    /// Qualify the original record and exact addressed meter before issuing a native request.
    pub fn new(
        profile: Profile,
        meter_type: MeterType,
        address: Address,
        di: Di,
    ) -> Result<Self, Error> {
        if !address.is_unicast(profile.into()) {
            return Err(Error::Unsupported {
                feature: "nonunicast addressed read",
            });
        }
        Ok(Self {
            schema: Schema::select(profile, meter_type, di)?,
            address,
        })
    }
    /// Original field schema owned by this request.
    pub fn schema(self) -> Schema {
        self.schema
    }
}

/// Exactly one pending original communication.
#[derive(Debug, Clone, Copy)]
struct Pending {
    read: Read,
    serial: u8,
    deadline: Instant,
    sent: bool,
}

/// Original bus protocol owner; actual I/O and all clock reads belong to the adapter.
#[derive(Debug)]
pub struct Bus {
    next_serial: u8,
    pending: Option<Pending>,
    not_before: Instant,
    idle: Duration,
    poisoned: bool,
}
impl Bus {
    /// Establish one bounded quiet-window contract using caller-provided time.
    pub fn new(now: Instant, idle: Duration) -> Result<Self, Error> {
        if idle < Duration::from_millis(30) || idle > Duration::from_secs(1) {
            return Err(Error::Field {
                field: "bus idle milliseconds",
                value: idle.as_millis() as u64,
            });
        }
        Ok(Self {
            next_serial: 0,
            pending: None,
            not_before: now,
            idle,
            poisoned: false,
        })
    }
    /// The adapter must await this original quiet boundary without renewing the operation deadline.
    pub fn ready_at(&self) -> Instant {
        self.not_before
    }
    /// Begin one actual communication only after its exclusive lease and quiet window.
    pub fn begin(&mut self, read: Read, deadline: Instant, now: Instant) -> Result<Bytes, Error> {
        if self.poisoned || self.pending.is_some() {
            return Err(Error::Unsupported {
                feature: "unavailable original bus owner",
            });
        }
        if now >= deadline {
            return Err(Error::Deadline);
        }
        if now < self.not_before {
            return Err(Error::Unsupported {
                feature: "original bus quiet window",
            });
        }
        self.next_serial = self.next_serial.wrapping_add(1);
        let serial = self.next_serial;
        let di = read.schema.profile().identifier_bytes(read.schema.di());
        let data = Bytes::from(vec![di[0], di[1], serial]);
        let wire = Frame {
            meter_type: read.schema.meter_type(),
            address: read.address,
            control: Control(1),
            data,
        }
        .encode()?;
        self.pending = Some(Pending {
            read,
            serial,
            deadline,
            sent: false,
        });
        Ok(wire)
    }
    /// Only a complete actual original transport flush supplies a sent fact.
    pub fn sent(&mut self, now: Instant) -> Result<(), Error> {
        self.check(now)?;
        let pending = self.pending.as_mut().ok_or(Error::Unsupported {
            feature: "send without original request",
        })?;
        pending.sent = true;
        Ok(())
    }
    /// Admit exactly the original address/type/function/SER/DI and complete native record.
    pub fn complete(&mut self, frame: &Frame, now: Instant) -> Result<Record, Error> {
        self.check(now)?;
        let pending = self.pending.ok_or(Error::Unsupported {
            feature: "response without original request",
        })?;
        let result = self.response(pending, frame);
        match &result {
            Ok(_) | Err(Error::Rejected { .. }) => {
                self.pending = None;
                self.not_before = now.checked_add(self.idle).ok_or(Error::Capacity {
                    resource: "caller monotonic time",
                    limit: 0,
                })?;
            }
            Err(_) => self.fail(),
        }
        result
    }
    /// Permanently retire malformed, expired, cancelled or failed original transport ownership.
    pub fn fail(&mut self) {
        self.poisoned = true;
        self.pending = None;
    }
    fn check(&mut self, now: Instant) -> Result<(), Error> {
        if self.poisoned || self.pending.is_none() {
            return Err(Error::Unsupported {
                feature: "no active original communication",
            });
        }
        if self.pending.is_some_and(|pending| now >= pending.deadline) {
            self.fail();
            return Err(Error::Deadline);
        }
        Ok(())
    }
    fn response(&self, pending: Pending, frame: &Frame) -> Result<Record, Error> {
        let schema = pending.read.schema;
        if !pending.sent {
            return Err(Error::Unsupported {
                feature: "response before complete original send",
            });
        }
        if !frame.control.is_response()
            || frame.control.function(schema.version()) != 1
            || frame.meter_type != schema.meter_type()
            || frame.address != pending.read.address
        {
            return Err(Error::Field {
                field: "original response identity/function",
                value: u64::from(frame.control.0),
            });
        }
        if frame.control.encrypted(schema.version()) {
            return Err(Error::Unsupported {
                feature: "encrypted native response",
            });
        }
        if schema.profile() == Profile::Standard2004 && frame.data.len() > 0x64 {
            return Err(Error::Capacity {
                resource: "CJ/T188-2004 read data bytes",
                limit: 0x64,
            });
        }
        if frame.control.is_error() {
            if frame.data.len() != 3 {
                return Err(Error::Field {
                    field: "original exception SER/ST shape",
                    value: frame.data.len() as u64,
                });
            }
            if frame.data[0] != pending.serial {
                return Err(Error::Field {
                    field: "original exception SER",
                    value: u64::from(frame.data[0]),
                });
            }
            return Err(Error::Rejected {
                status: u16::from_le_bytes([frame.data[1], frame.data[2]]),
            });
        }
        if frame.data.len() < 3 {
            return Err(Error::Truncated {
                field: "original DI/SER",
                needed: 3,
                available: frame.data.len(),
            });
        }
        let di = [frame.data[0], frame.data[1]];
        if di != schema.profile().identifier_bytes(schema.di()) || frame.data[2] != pending.serial {
            return Err(Error::Field {
                field: "original response DI/SER",
                value: u64::from(u16::from_be_bytes(di)),
            });
        }
        schema.decode(frame.data.slice(3..))
    }
}
