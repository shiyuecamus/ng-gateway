//! One logical original read owns every continuation, limit and caller-supplied time.

use crate::{
    address::Address, control::Version, di::Di, error::Error, frame::Frame, request::Request,
};
use bytes::{Bytes, BytesMut};
use std::{mem, time::Instant};

/// Complete logical-response budgets, independent of transport fragmentation.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Initial response plus subsequent response frames, at most 256.
    pub frames: usize,
    /// Exact single-allocation value reservation, bounded by frames times 200.
    pub bytes: usize,
}

/// A logical read retains only requested value bytes, without repeated DI or SEQ octets.
pub struct Read {
    version: Version,
    address: Address,
    di: Di,
    limits: Limits,
    deadline: Instant,
    request: Request,
    frames: usize,
    data: BytesMut,
    sent: bool,
    finished: bool,
}
impl Read {
    /// Validate the entire operation before issuing its initial read request.
    pub fn new(
        version: Version,
        address: Address,
        di: Di,
        limits: Limits,
        deadline: Instant,
        now: Instant,
    ) -> Result<Self, Error> {
        if limits.frames == 0
            || limits.frames > 256
            || limits.bytes == 0
            || limits.bytes > limits.frames * 200
        {
            return Err(Error::Field {
                field: "logical read limits",
                value: limits.frames as u64,
            });
        }
        if now >= deadline {
            return Err(Error::Deadline);
        }
        let request = Request::read(version, address, di)?;
        Ok(Self {
            version,
            address,
            di,
            limits,
            deadline,
            request,
            frames: 0,
            data: BytesMut::with_capacity(limits.bytes),
            sent: false,
            finished: false,
        })
    }
    /// The exact current native request, including the next sequence when required.
    pub fn request(&self) -> &Request {
        &self.request
    }
    /// Only the actual complete transport flush supplies this fact.
    pub fn sent(&mut self, now: Instant) -> Result<(), Error> {
        self.check(now)?;
        if self.sent {
            return Err(Error::Unsupported {
                service: "duplicate send fact",
            });
        }
        self.sent = true;
        Ok(())
    }
    /// Admit one response and produce a terminal value only at the final original frame.
    pub fn accept(&mut self, frame: &Frame, now: Instant) -> Result<Option<Bytes>, Error> {
        self.check(now)?;
        let result = self.accept_inner(frame);
        if result.is_err() {
            self.finished = true;
        }
        result
    }
    fn accept_inner(&mut self, frame: &Frame) -> Result<Option<Bytes>, Error> {
        if !self.sent {
            return Err(Error::Unsupported {
                service: "response before complete send",
            });
        }
        let chunk = self.request.response(frame)?;
        if self.frames >= self.limits.frames {
            return Err(Error::Capacity {
                resource: "logical response frames",
                limit: self.limits.frames,
            });
        }
        let length = self
            .data
            .len()
            .checked_add(chunk.len())
            .filter(|length| *length <= self.limits.bytes)
            .ok_or(Error::Capacity {
                resource: "logical response bytes",
                limit: self.limits.bytes,
            })?;
        if frame.control.has_more() {
            if chunk.is_empty() {
                return Err(Error::Unsupported {
                    service: "continuation without progress",
                });
            }
            if self.frames + 1 >= self.limits.frames {
                return Err(Error::Capacity {
                    resource: "logical response frames",
                    limit: self.limits.frames,
                });
            }
        }
        self.data.reserve(length - self.data.len());
        self.data.extend_from_slice(chunk);
        self.frames += 1;
        if frame.control.has_more() {
            let sequence = u8::try_from(self.frames).map_err(|_| Error::Capacity {
                resource: "nonwrapping continuation sequences",
                limit: 255,
            })?;
            self.request = Request::next(self.version, self.address, self.di, sequence)?;
            self.sent = false;
            Ok(None)
        } else {
            self.finished = true;
            Ok(Some(mem::take(&mut self.data).freeze()))
        }
    }
    fn check(&mut self, now: Instant) -> Result<(), Error> {
        if self.finished {
            return Err(Error::Unsupported {
                service: "retired logical read",
            });
        }
        if now >= self.deadline {
            self.finished = true;
            return Err(Error::Deadline);
        }
        Ok(())
    }
}
