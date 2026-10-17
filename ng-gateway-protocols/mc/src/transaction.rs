//! One original MC transaction per association, with caller-owned time and send facts.

use crate::{
    error::Error,
    frame::{Expectation, Format, Response, Route},
    planner::{ReadFrame, WriteFrame},
};
use bytes::{Bytes, BytesMut};
use std::time::Instant;

/// A completely qualified service request before any transport authority is granted.
#[derive(Debug, Clone)]
pub struct Prepared {
    expected: Expectation,
    bytes: Bytes,
}

impl Prepared {
    /// Qualify and encode a complete native observation with its exact original footprint.
    pub fn read(
        frame: &ReadFrame,
        format: Format,
        route: Route,
        timer: u16,
        maximum_accesses: usize,
        maximum_bytes: usize,
    ) -> Result<Self, Error> {
        let serial = (format == Format::FourE).then_some(0);
        let (expected, bytes) = match frame {
            ReadFrame::Batch(batch) => {
                let expected = batch.expectation(format, route, serial, false)?;
                (
                    expected,
                    batch.encode(expected, timer, None, maximum_bytes)?,
                )
            }
            ReadFrame::Random(read) => (
                Expectation {
                    format,
                    route,
                    serial,
                    legacy_command: None,
                    payload_bytes: read.payload_bytes(),
                },
                read.encode(
                    format,
                    route,
                    serial,
                    timer,
                    maximum_accesses,
                    maximum_bytes,
                )?,
            ),
        };
        expected.validate(maximum_bytes)?;
        Ok(Self { expected, bytes })
    }

    /// Qualify every original write byte before physical dispatch authority is requested.
    pub fn write(
        frame: &WriteFrame,
        format: Format,
        route: Route,
        timer: u16,
        maximum_accesses: usize,
        maximum_bytes: usize,
    ) -> Result<Self, Error> {
        let serial = (format == Format::FourE).then_some(0);
        let (expected, bytes) = match frame {
            WriteFrame::Batch { batch, data } => {
                let expected = batch.expectation(format, route, serial, true)?;
                (
                    expected,
                    batch.encode(expected, timer, Some(data), maximum_bytes)?,
                )
            }
            WriteFrame::Random(write) => (
                Expectation {
                    format,
                    route,
                    serial,
                    legacy_command: None,
                    payload_bytes: 0,
                },
                write.encode(
                    format,
                    route,
                    serial,
                    timer,
                    maximum_accesses,
                    maximum_bytes,
                )?,
            ),
            WriteFrame::BitRandom(write) => (
                Expectation {
                    format,
                    route,
                    serial,
                    legacy_command: None,
                    payload_bytes: 0,
                },
                write.encode(
                    format,
                    route,
                    serial,
                    timer,
                    maximum_accesses,
                    maximum_bytes,
                )?,
            ),
        };
        expected.validate(maximum_bytes)?;
        Ok(Self { expected, bytes })
    }

    /// Count actual retained outbound bytes for admission before queueing.
    pub fn bytes(&self) -> &Bytes {
        &self.bytes
    }
}

/// Exactly one issued original request; queue admission does not set the sent fact.
#[derive(Debug)]
pub struct Bound {
    /// Actual native bytes, including the association-owned 4E serial when present.
    pub bytes: Bytes,
    /// Original response boundary and correlation facts.
    pub expected: Expectation,
}

/// Original active transaction facts contain no adapter identifier or transport handle.
#[derive(Debug, Clone, Copy)]
struct Pending {
    expected: Expectation,
    deadline: Instant,
    sent: bool,
}

/// In-order owner for 1E/3E and a bounded original serial owner for 4E.
///
/// A timeout or malformed response poisons the association. Reconnecting creates a fresh
/// owner; an uncertain side effect is never replayed and a 4E serial is never reused here.
#[derive(Debug)]
pub struct Association {
    format: Format,
    maximum_bytes: usize,
    next_serial: u32,
    pending: Option<Pending>,
    poisoned: bool,
}

impl Association {
    /// Fix the admitted family and frame budget before opening a transport.
    pub fn new(format: Format, maximum_bytes: usize) -> Result<Self, Error> {
        if !(32..=usize::from(u16::MAX)).contains(&maximum_bytes) {
            return Err(Error::Capacity {
                resource: "association frame bytes",
                limit: maximum_bytes,
            });
        }
        Ok(Self {
            format,
            maximum_bytes,
            next_serial: 0,
            pending: None,
            poisoned: false,
        })
    }

    /// Issue one qualified request against its original caller deadline.
    pub fn begin(
        &mut self,
        request: Prepared,
        deadline: Instant,
        now: Instant,
    ) -> Result<Bound, Error> {
        if self.poisoned || self.pending.is_some() {
            return Err(Error::Unsupported {
                feature: "unavailable MC association",
            });
        }
        if now >= deadline {
            return Err(Error::Deadline {
                operation: "unsent transaction",
            });
        }
        let mut expected = request.expected;
        if expected.format != self.format {
            return Err(Error::Unsupported {
                feature: "request belongs to another MC family",
            });
        }
        let bytes = if self.format == Format::FourE {
            let serial = u16::try_from(self.next_serial).map_err(|_| Error::Capacity {
                resource: "nonreusable association serials",
                limit: usize::from(u16::MAX) + 1,
            })?;
            self.next_serial += 1;
            expected.serial = Some(serial);
            let mut bytes = match request.bytes.try_into_mut() {
                Ok(bytes) => bytes,
                Err(bytes) => BytesMut::from(bytes.as_ref()),
            };
            bytes[2..4].copy_from_slice(&serial.to_le_bytes());
            bytes.freeze()
        } else {
            request.bytes
        };
        expected.validate(self.maximum_bytes)?;
        self.pending = Some(Pending {
            expected,
            deadline,
            sent: false,
        });
        Ok(Bound { bytes, expected })
    }

    /// Record actual complete transport send and flush, never queue acceptance.
    pub fn sent(&mut self, now: Instant) -> Result<(), Error> {
        self.check_deadline(now)?;
        let pending = self.pending.as_mut().ok_or(Error::Unsupported {
            feature: "send without an issued transaction",
        })?;
        pending.sent = true;
        Ok(())
    }

    /// Admit one complete response only after actual send and exact original qualification.
    pub fn complete<'a>(&mut self, input: &'a [u8], now: Instant) -> Result<Response<'a>, Error> {
        self.check_deadline(now)?;
        let pending = self.pending.ok_or(Error::Unsupported {
            feature: "response without an issued transaction",
        })?;
        if !pending.sent {
            self.fail();
            return Err(Error::Unsupported {
                feature: "response before actual complete send",
            });
        }
        match Response::decode(input, pending.expected, self.maximum_bytes) {
            Ok(response) => {
                self.pending = None;
                Ok(response)
            }
            Err(error) => {
                self.fail();
                Err(error)
            }
        }
    }

    /// A failed transport or cancellation retires this association without replay.
    pub fn fail(&mut self) {
        self.poisoned = true;
        self.pending = None;
    }

    /// Retire a drained 4E association after the last usable original serial completes.
    pub fn exhausted(&self) -> bool {
        self.format == Format::FourE && self.next_serial > u32::from(u16::MAX)
    }

    /// Original caller time is authoritative even on a quiet transport.
    fn check_deadline(&mut self, now: Instant) -> Result<(), Error> {
        if self.poisoned || self.pending.is_none() {
            return Err(Error::Unsupported {
                feature: "no active MC transaction",
            });
        }
        if self.pending.is_some_and(|pending| now >= pending.deadline) {
            self.fail();
            return Err(Error::Deadline {
                operation: "original transaction",
            });
        }
        Ok(())
    }
}
